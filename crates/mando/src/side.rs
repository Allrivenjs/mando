//! `mando side`: barra lateral angosta con las sesiones en uso.
//!
//! Vive a la izquierda del chat, en la misma pestaña: mando la abre junto a
//! cada sesión (`[terminal] sidebar`, `mando dock`). Hay una por pestaña y
//! todas muestran lo mismo, así que al saltar de sesión la lista sigue en su
//! lugar; cada una marca la sesión de su propia pestaña.
//!
//! Es una vista: lee el estado que mantiene el vigilante y solo consulta el
//! sistema ella misma si nadie lo hizo en los últimos segundos.

use crate::app::{Activities, AgentMemory, App, Memory, Opened, Row, UNSTARTED, project_name};
use crate::cmd::{matches_query, status_label};
use crate::nudge;
use crate::theme::Theme;
use crate::tui::{
    ACTIVITY_SHARED_MS, LIMITS_STALE_MS, MEM_SHARED_MS, SLOW_TICK, agent_lines, agent_summaries,
    running_text, spawn_reindex, spawn_reindex_if_unseen,
};
use anyhow::Result;
use mando_core::activity::ToolKind;
use mando_core::adapter::{STATUS_IDLE, STATUS_WAITING};
use mando_core::host::{OpenRequest, Placement, TermColors, WindowRef};
use mando_core::index::IndexStats;
use mando_core::limits::Limits;
use mando_core::mem::TreeMem;
use mando_core::nudge::Nudge;
use mando_core::proc;
use mando_core::store::LiveRow;
use mando_core::task::TaskState;
use mando_core::util::{fmt_mem, home, now_ms, rel_short, truncate};
use ratatui::crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::SetTitle;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// Nombre del subcomando, para armar el comando que abre la barra.
pub const SUBCOMMAND: &str = "side";

const TICK: Duration = Duration::from_secs(2);
/// Una lectura del sistema hecha por otra vista hace menos de esto se reusa.
const SHARED_MS: i64 = 3_000;
/// "Recientes": con actividad en la última semana.
const RECENT_MS: i64 = 7 * 24 * 3600 * 1000;
/// Tope de sesiones cerradas que se agregan al buscar o al ver recientes.
const MAX_EXTRA: usize = 40;
const STATUS_TTL: Duration = Duration::from_secs(6);
/// Al abrirse junto a una sesión recién lanzada, el estado compartido aún no
/// la incluye: durante este rato la barra consulta el sistema ella misma.
const WARMUP: Duration = Duration::from_secs(20);
/// Una sesión recién creada no está en el índice: se relee, sin insistir.
const REINDEX_EVERY: Duration = Duration::from_secs(30);
/// Cada cuánto se mira si un agente que no dice qué sesión corre tiene una
/// conversación nueva en disco. Mirar es barato: solo lista archivos.
const UNSEEN_EVERY: Duration = Duration::from_secs(10);
pub(crate) const NEW_TITLE: &str = "sesión nueva";
/// Cuánto debe llevar quieto el ancho de la barra para darlo por decidido:
/// al arrastrar el borde llegan muchos cambios seguidos.
const RESIZE_SETTLE: Duration = Duration::from_millis(700);
/// Un cambio de ancho que llega este tiempo después de que la propia barra
/// pidió uno es ese, no de la persona.
const OWN_RESIZE_QUIET: Duration = Duration::from_secs(3);
/// Al nacer, la terminal todavía está acomodando la barra a su ancho.
const RESIZE_WARMUP: Duration = Duration::from_secs(5);
/// Con menos líneas que estas para la lista, los cupos no se muestran.
const MIN_LIST_HEIGHT: u16 = 18;

/// Las teclas de la barra: las lista su ayuda y, en la ventana única, la
/// de todos los atajos.
pub(crate) const KEYS: &[(&str, &str)] = &[
    ("↑ ↓  j k", "moverse"),
    ("enter", "ir o reanudar"),
    ("n", "sesión nueva"),
    ("r", "restaurar"),
    ("c  C", "continua · quitarlo"),
    ("x", "cerrar la sesión"),
    ("/", "buscar"),
    ("t", "en uso / recientes"),
    ("f", "panel completo"),
    ("R", "releer sesiones"),
    ("esc  ←", "volver al chat"),
];
/// Lo que solo vale con la barra en su propia ventana de la terminal.
const HELP_ALONE: &[(&str, &str)] = &[
    ("q", "cerrar la barra"),
    ("", ""),
    ("", "● abierta  ◐ por restaurar"),
    ("", "▌ la de esta pestaña"),
    ("", ""),
    ("", "ctrl+shift+[ y ] pasan"),
    ("", "de la barra al chat"),
];
/// Lo que se dice en la barra de la ventana única cuando una tecla no hace
/// nada ahí: casi siempre se quería escribir en el chat.
const NOT_HERE: &str = "esc: al chat · ?: teclas";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// Abiertas, por restaurar y fijadas.
    InUse,
    /// Además, las que tuvieron actividad en la última semana.
    Recent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Search,
    ConfirmRestore,
    /// Cuándo escribir «continua» en la sesión elegida.
    Nudge,
    Help,
    /// En la ventana única, antes de cerrarla.
    ConfirmQuit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Group {
        name: String,
        live: usize,
        pending: usize,
    },
    /// Índice en las filas.
    Session(usize),
}

fn in_use(row: &Row) -> bool {
    row.live.is_some() || row.pending || row.pinned
}

/// Orden dentro de un grupo: abiertas, por restaurar, el resto. Las abiertas
/// se ordenan por cuándo empezaron, no por actividad, para que la lista no
/// baile mientras trabajan.
fn order_key(row: &Row) -> (u8, std::cmp::Reverse<i64>) {
    match (&row.live, row.pending) {
        (Some(_), _) => (0, std::cmp::Reverse(row.meta.started_at)),
        (None, true) => (1, std::cmp::Reverse(row.meta.last_active)),
        (None, false) => (2, std::cmp::Reverse(row.meta.last_active)),
    }
}

/// Pone cada sesión que hace una tarea justo debajo de la que la encargó, si
/// están las dos en el grupo.
fn nest(rows: &[Row], members: &[usize]) -> Vec<usize> {
    let parent_of = |i: usize| {
        let parent = rows[i].task.as_ref()?.parent.as_ref()?;
        members.iter().copied().find(|&j| j != i && rows[j].meta.tag() == *parent)
    };
    let children = |of: usize| members.iter().copied().filter(move |&i| parent_of(i) == Some(of));
    let mut out = Vec::with_capacity(members.len());
    for &i in members.iter().filter(|&&i| parent_of(i).is_none()) {
        out.push(i);
        out.extend(children(i));
    }
    // Una tarea no encarga otras, pero si se reanudó a mano y lo hizo, que
    // nadie desaparezca de la lista.
    let left: Vec<usize> = members.iter().copied().filter(|i| !out.contains(i)).collect();
    out.extend(left);
    out
}

/// Qué sesiones entran en la barra y en qué orden. `rows` viene con la más
/// reciente primero; `current` es la sesión de esta pestaña, que entra
/// siempre. Los grupos van por nombre: la lista es la misma en todas las
/// pestañas y al saltar de una a otra solo se mueve la marca.
fn build_items(
    rows: &[Row],
    current: Option<usize>,
    view: View,
    terms: &[String],
    now: i64,
) -> Vec<Item> {
    let shown = |i: &usize| !rows[*i].hidden || Some(*i) == current;
    let mut picked: Vec<usize> = if terms.is_empty() {
        (0..rows.len()).filter(shown).filter(|&i| in_use(&rows[i]) || Some(i) == current).collect()
    } else {
        (0..rows.len())
            .filter(shown)
            .filter(|&i| matches_query(&rows[i], terms))
            .take(MAX_EXTRA)
            .collect()
    };
    if terms.is_empty() && view == View::Recent {
        let extra: Vec<usize> = (0..rows.len())
            .filter(shown)
            .filter(|i| !picked.contains(i) && now - rows[*i].meta.last_active <= RECENT_MS)
            .take(MAX_EXTRA)
            .collect();
        picked.extend(extra);
    }
    picked.sort_by(|&a, &b| {
        let key = |i: usize| (rows[i].group.as_str(), order_key(&rows[i]));
        key(a).cmp(&key(b))
    });

    let mut items = Vec::with_capacity(picked.len() + 4);
    let mut start = 0;
    while start < picked.len() {
        let group = &rows[picked[start]].group;
        let end = picked[start..]
            .iter()
            .position(|&i| &rows[i].group != group)
            .map_or(picked.len(), |n| start + n);
        let members = &nest(rows, &picked[start..end]);
        items.push(Item::Group {
            name: group.clone(),
            live: members.iter().filter(|&&i| rows[i].live.is_some()).count(),
            pending: members.iter().filter(|&&i| rows[i].pending).count(),
        });
        items.extend(members.iter().map(|&i| Item::Session(i)));
        start = end;
    }
    items
}

/// Lo que la barra de la ventana única relee cada tanto. Lo lee otro hilo:
/// mirar procesos, cupos y transcripciones no puede frenar lo que se teclea
/// en el chat de al lado.
struct Reading {
    rows: Vec<Row>,
    mem: Memory,
    unindexed: bool,
    guessed: Vec<String>,
    activity: Activities,
    nudges: Vec<Nudge>,
    /// Qué pasó con los «continúa» que vencieron: la frase y si falló.
    notes: Vec<(String, bool)>,
    /// Lo que cambia despacio, cuando toca: cupos y colores de la terminal.
    slow: Option<(Vec<Limits>, Option<TermColors>)>,
}

/// El hilo que relee, visto desde la barra.
struct Reader {
    readings: Receiver<Result<Reading, String>>,
    /// Le dice qué chat se muestra ahora, y de paso que relea ya.
    partner: Sender<Option<WindowRef>>,
}

/// Una lectura completa. La ventana única mira por sí misma: es la que sabe
/// qué corre en sus paneles, y la que escribe los «continúa» que les tocan.
fn read_all(app: &App, partner: Option<WindowRef>, limits: &[Limits]) -> Result<Reading> {
    let live = app.sync_live()?;
    let notes = nudge::run_due(app, &live, Some(limits), now_ms())
        .iter()
        .map(|outcome| (outcome.message(), !outcome.sent))
        .collect();
    let mut rows = app.rows(&live)?;
    let mem = app.memory(&live, MEM_SHARED_MS)?;
    let mut unindexed = false;
    if let Some(partner) = partner
        && let Some(l) = live.iter().find(|l| l.window == Some(partner))
        && !rows.iter().any(|r| r.meta.agent == l.agent && r.meta.id == l.id)
        && let Some(group) = app.resolver.resolve(&l.cwd)
    {
        rows.push(Row::unindexed(l, group, now_ms()));
        unindexed = true;
    }
    unindexed |= rows.iter().any(Row::task_unindexed);
    let activity = app.activity(&rows, ACTIVITY_SHARED_MS)?;
    let nudges = nudge::pending(app).unwrap_or_default();
    let guessed = app.guessed_agents();
    Ok(Reading { rows, mem, unindexed, guessed, activity, nudges, notes, slow: None })
}

/// Lanza el hilo que relee: una vez ya, y después cada [`TICK`] o cuando la
/// barra avisa de que algo cambió.
fn spawn_reader() -> Reader {
    let (tx, readings) = mpsc::channel();
    let (partner, pokes) = mpsc::channel::<Option<WindowRef>>();
    let _ = std::thread::Builder::new().name("mando-barra".into()).spawn(move || {
        let mut app = match App::load_embedded() {
            Ok(app) => app,
            Err(e) => {
                let _ = tx.send(Err(format!("{e:#}")));
                return;
            }
        };
        let (mut shown, mut limits, mut slow_at) = (None, Vec::new(), None::<Instant>);
        loop {
            let slow = slow_at.is_none_or(|at| at.elapsed() >= SLOW_TICK).then(|| {
                slow_at = Some(Instant::now());
                // Por si cambió a qué grupo va alguna carpeta.
                let _ = app.reload_groups();
                limits = app.limits();
                (limits.clone(), app.host.colors())
            });
            let reading = read_all(&app, shown, &limits)
                .map(|reading| Reading { slow, ..reading })
                .map_err(|e| format!("{e:#}"));
            if tx.send(reading).is_err() {
                return;
            }
            match pokes.recv_timeout(TICK) {
                Ok(next) => {
                    shown = next;
                    while let Ok(next) = pokes.try_recv() {
                        shown = next;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    Reader { readings, partner }
}

/// Lo que la barra le pide a la ventana que la aloja.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    /// Volver al chat.
    Chat,
    /// Mostrar el panel completo.
    Panel,
    /// Mostrar todos los atajos.
    Keys,
    /// Preguntar en qué carpeta abrir una sesión nueva.
    New,
    /// Cerrar la sesión bajo el cursor.
    Close,
}

pub(crate) struct Side {
    app: App,
    /// Dentro de la ventana única: el chat está al lado, en la misma
    /// pantalla, y es ella quien reparte teclas y dibuja.
    hosted: bool,
    /// Pedidos para esa ventana, que los recoge tras cada tecla.
    wants: Vec<Want>,
    /// En la ventana única, si el teclado está en la barra y no en el chat.
    focused: bool,
    /// Los paneles de esa ventana, y de ellos los que son una sesión de la
    /// lista, en su orden: de ahí sale el número de cada una.
    here: Vec<WindowRef>,
    open_order: Vec<WindowRef>,
    /// Cómo se llama la tecla que abre los atajos de esa ventana.
    leader: String,
    /// En la ventana única, quien relee por ella.
    reader: Option<Reader>,
    /// Ventana del chat al que acompaña esta barra.
    partner: Option<WindowRef>,
    /// Proceso raíz de esa ventana: cuando termina, la barra se cierra.
    partner_pid: Option<u32>,
    rows: Vec<Row>,
    items: Vec<Item>,
    list: ListState,
    view: View,
    mode: Mode,
    search: String,
    status: Option<(String, bool, Instant)>,
    last_tick: Instant,
    /// Dónde quedó dibujado cada elemento, para el ratón: (fila, alto, índice).
    hits: Vec<(u16, u16, usize)>,
    title: String,
    index: Option<Receiver<Result<IndexStats, String>>>,
    last_reindex: Option<Instant>,
    /// La última vez que se miró si había una conversación nueva en disco.
    last_look: Option<Instant>,
    /// La sesión de esta pestaña aún no está en el índice.
    unindexed: bool,
    /// Agentes abiertos que no dicen qué sesión corren: una conversación
    /// suya recién creada solo aparece cuando el índice la lee.
    guessed: Vec<String>,
    born: Instant,
    /// Ya se vio viva la sesión de esta pestaña.
    seen_partner: bool,
    theme: Theme,
    mem: Memory,
    /// Qué está usando cada sesión abierta.
    activity: Activities,
    limits: Vec<Limits>,
    /// El aviso de que hay una versión nueva de mando, si la hay.
    update: Option<String>,
    /// Los «continúa» que faltan por escribir, para marcar su sesión.
    nudges: Vec<Nudge>,
    /// Mientras se pregunta cuándo: para qué sesión (`agente:id`) y lo escrito.
    nudge_for: String,
    nudge_input: String,
    last_slow: Instant,
    /// La ventana de esta barra en la terminal.
    own: Option<WindowRef>,
    width: WidthSync,
}

/// El ancho de la barra, que comparten todas: si la persona arrastra el
/// borde de una, las demás toman ese ancho.
#[derive(Debug, Default)]
struct WidthSync {
    /// Columnas de la barra ahora.
    cols: u16,
    /// Cuánto sumaban la barra y su ventana la última vez que se miró. Si la
    /// suma no cambia, lo que se movió fue el borde entre las dos.
    pair: Option<u16>,
    /// Llegó un cambio de ancho que aún no se dio por decidido.
    moved: Option<Instant>,
    /// Cuándo pidió la propia barra su último cambio de ancho.
    own_resize: Option<Instant>,
    /// El último cambio pedido: a qué ancho y desde cuál. No se repite, para
    /// no insistir si la terminal no lo puede dar.
    asked: Option<(u16, u16)>,
}

/// Qué ancho pasa a ser el de todas tras un cambio ya asentado, si lo hizo
/// la persona: la barra y su ventana siguen sumando lo mismo (se movió el
/// borde entre ellas) y el ancho no es el que ya se compartía. Si la suma
/// cambió, lo que cambió fue el tamaño de la ventana entera.
fn chosen_width(pair_before: Option<u16>, mine: u16, theirs: u16, shared: u16) -> Option<u16> {
    (pair_before == Some(mine + theirs) && mine != shared).then_some(mine)
}

/// Si la barra debe pedir el ancho compartido: no lo tiene y no lo pidió ya
/// desde este mismo ancho.
fn should_follow(shared: u16, cols: u16, asked: Option<(u16, u16)>) -> bool {
    shared != cols && asked != Some((shared, cols))
}

impl Side {
    fn new(app: App, partner: Option<WindowRef>) -> Result<Side> {
        let windows = partner.and_then(|_| app.host.list().ok()).unwrap_or_default();
        let partner_window = partner.and_then(|p| windows.iter().find(|w| w.window == p));
        let partner_pid = partner_window.map(|w| w.pid).filter(|pid| *pid > 0);
        let own = app.host.own_window();
        let own_window = own.and_then(|o| windows.iter().find(|w| w.window == o));
        let width = WidthSync {
            cols: ratatui::crossterm::terminal::size().map_or(0, |(cols, _)| cols),
            pair: own_window
                .zip(partner_window)
                .map(|(mine, theirs)| mine.columns + theirs.columns),
            ..Default::default()
        };
        let update = crate::update::notice(&app.store);
        let mut side = Side {
            app,
            hosted: false,
            wants: Vec::new(),
            focused: true,
            here: Vec::new(),
            open_order: Vec::new(),
            leader: String::new(),
            reader: None,
            partner,
            partner_pid,
            rows: Vec::new(),
            items: Vec::new(),
            list: ListState::default(),
            view: View::InUse,
            mode: Mode::Normal,
            search: String::new(),
            status: None,
            last_tick: Instant::now(),
            hits: Vec::new(),
            title: String::new(),
            index: None,
            last_reindex: None,
            last_look: None,
            unindexed: false,
            guessed: Vec::new(),
            born: Instant::now(),
            seen_partner: false,
            theme: Theme::new(None),
            mem: Memory::default(),
            activity: Activities::default(),
            limits: Vec::new(),
            update,
            nudges: Vec::new(),
            nudge_for: String::new(),
            nudge_input: String::new(),
            last_slow: Instant::now(),
            own,
            width,
        };
        side.refresh_slow();
        side.refresh()?;
        side.select_current();
        Ok(side)
    }

    /// La barra de la ventana única: sin ventana propia ni chat fijo.
    pub(crate) fn hosted(app: App) -> Result<Side> {
        let mut side = Side::new(app, None)?;
        side.hosted = true;
        side.reader = Some(spawn_reader());
        Ok(side)
    }

    /// El chat que la ventana única muestra ahora: es el que se marca.
    pub(crate) fn set_partner(&mut self, partner: Option<WindowRef>) {
        if self.partner != partner {
            self.partner = partner;
            if self.mode == Mode::Normal && self.search.is_empty() {
                self.select_current();
            }
            self.touch();
        }
    }

    /// Si el teclado está en la barra: solo entonces se marca el cursor.
    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// Cómo se llama la tecla de los atajos, para decirla al pie.
    pub(crate) fn set_leader(&mut self, label: String) {
        self.leader = label;
    }

    /// Los paneles que la ventana única tiene abiertos.
    pub(crate) fn set_panes(&mut self, panes: Vec<WindowRef>) {
        if self.here != panes {
            self.here = panes;
            self.reorder();
        }
    }

    /// Las sesiones abiertas en la ventana única, en el orden de la lista.
    pub(crate) fn order(&self) -> &[WindowRef] {
        &self.open_order
    }

    /// El orden no depende de lo que se busque ni de si se ven las
    /// recientes: el número de una sesión no cambia por mirar otra cosa.
    fn reorder(&mut self) {
        let base = build_items(&self.rows, self.current(), View::InUse, &[], now_ms());
        self.open_order = base
            .iter()
            .filter_map(|item| match item {
                Item::Session(i) => self.rows[*i].live.as_ref().and_then(|live| live.window),
                Item::Group { .. } => None,
            })
            .filter(|window| self.here.contains(window))
            .collect();
    }

    /// El número de esa sesión entre las abiertas aquí, si es de un dígito.
    fn number_of(&self, row: &Row) -> Option<usize> {
        let window = row.live.as_ref()?.window?;
        let at = self.open_order.iter().position(|open| *open == window)?;
        (at < 9).then_some(at + 1)
    }

    /// Pone a la vista lo que leyó el otro hilo.
    fn apply(&mut self, reading: Reading) {
        let keep = self.selected_row().map(|r| r.meta.tag());
        for (text, failed) in reading.notes {
            match failed {
                true => self.fail(text),
                false => self.say(text),
            }
        }
        if let Some((limits, colors)) = reading.slow {
            self.limits = limits;
            self.theme = Theme::new(colors);
        }
        self.mem = reading.mem;
        self.unindexed = reading.unindexed;
        self.guessed = reading.guessed;
        self.activity = reading.activity;
        self.nudges = reading.nudges;
        self.rows = reading.rows;
        self.rebuild(keep);
    }

    pub(crate) fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub(crate) fn app(&self) -> &App {
        &self.app
    }

    pub(crate) fn theme(&self) -> &Theme {
        &self.theme
    }

    /// La sesión que corre en esa ventana o, si aún no se la ve, la de esa
    /// etiqueta.
    pub(crate) fn row_of(&self, window: WindowRef, tag: Option<&str>) -> Option<&Row> {
        let here = |r: &&Row| r.live.as_ref().is_some_and(|l| l.window == Some(window));
        self.rows
            .iter()
            .find(here)
            .or_else(|| self.rows.iter().find(|r| Some(r.meta.tag().as_str()) == tag))
    }

    /// La sesión bajo el cursor.
    pub(crate) fn selected(&self) -> Option<&Row> {
        self.selected_row()
    }

    /// Todas las sesiones que conoce la barra, se vean o no.
    pub(crate) fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Se está escribiendo en la barra (una búsqueda, una hora).
    pub(crate) fn typing(&self) -> bool {
        matches!(self.mode, Mode::Search | Mode::Nudge)
    }

    /// Pregunta cuándo escribir «continua» en esa sesión, sin pasar por la
    /// lista.
    pub(crate) fn ask_nudge_for(&mut self, tag: &str) {
        self.nudge_for = tag.to_string();
        self.nudge_input.clear();
        self.mode = Mode::Nudge;
    }

    /// Lo periódico: releer sesiones, cupos y el índice. Devuelve si pudo
    /// cambiar algo a la vista.
    pub(crate) fn tick(&mut self) -> bool {
        let mut changed = self.index.is_some();
        let fresh: Vec<_> = match &self.reader {
            Some(reader) => reader.readings.try_iter().collect(),
            None => Vec::new(),
        };
        for reading in fresh {
            match reading {
                Ok(reading) => self.apply(reading),
                Err(e) => self.fail(e),
            }
            changed = true;
        }
        // El aviso de abajo se quita solo: hay que redibujar cuando vence.
        if self.last_tick.elapsed() >= TICK {
            self.last_tick = Instant::now();
            changed = true;
        }
        self.poll_index();
        changed
    }

    /// Pide releer ya: algo acaba de cambiar.
    pub(crate) fn touch(&mut self) {
        if let Some(reader) = &self.reader {
            let _ = reader.partner.send(self.partner);
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), false, Instant::now()));
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), true, Instant::now()));
    }

    /// Fila de la sesión que corre en la ventana acompañada.
    fn current(&self) -> Option<usize> {
        let partner = self.partner?;
        self.rows.iter().position(|r| r.live.as_ref().is_some_and(|l| l.window == Some(partner)))
    }

    fn selected_row(&self) -> Option<&Row> {
        match self.items.get(self.list.selected()?)? {
            Item::Session(i) => self.rows.get(*i),
            Item::Group { .. } => None,
        }
    }

    fn select_tag(&mut self, tag: &str) -> bool {
        let at = self
            .items
            .iter()
            .position(|item| matches!(item, Item::Session(i) if self.rows[*i].meta.tag() == tag));
        if at.is_some() {
            self.list.select(at);
        }
        at.is_some()
    }

    /// Cursor sobre la sesión de esta pestaña, o sobre la primera.
    fn select_current(&mut self) {
        let tag = self.current().map(|i| self.rows[i].meta.tag());
        if !tag.is_some_and(|t| self.select_tag(&t)) {
            self.list.select(self.items.iter().position(|i| matches!(i, Item::Session(_))));
        }
    }

    fn refresh(&mut self) -> Result<()> {
        let keep = self.selected_row().map(|r| r.meta.tag());
        let mut live = self.app.live_shared(SHARED_MS)?;
        if let Some(partner) = self.partner {
            let has_partner = |live: &[LiveRow]| live.iter().any(|l| l.window == Some(partner));
            if !self.seen_partner && !has_partner(&live) && self.born.elapsed() < WARMUP {
                live = self.app.sync_live()?;
            }
            self.seen_partner |= has_partner(&live);
        }
        let mut rows = self.app.rows(&live)?;
        self.mem = self.app.memory(&live, MEM_SHARED_MS)?;
        self.guessed = self.app.guessed_agents();
        self.unindexed = false;
        if let Some(partner) = self.partner
            && let Some(l) = live.iter().find(|l| l.window == Some(partner))
            && !rows.iter().any(|r| r.meta.agent == l.agent && r.meta.id == l.id)
            && let Some(group) = self.app.resolver.resolve(&l.cwd)
        {
            rows.push(Row::unindexed(l, group, now_ms()));
            self.unindexed = true;
        }
        self.unindexed |= rows.iter().any(Row::task_unindexed);
        self.activity = self.app.activity(&rows, ACTIVITY_SHARED_MS)?;
        // Si no se pueden leer, la lista se dibuja igual, sin esa marca.
        self.nudges = nudge::pending(&self.app).unwrap_or_default();
        self.rows = rows;
        self.rebuild(keep);
        Ok(())
    }

    /// Lo que cambia despacio: cupos de los agentes y colores de la terminal.
    fn refresh_slow(&mut self) {
        self.last_slow = Instant::now();
        self.limits = self.app.limits();
        self.update = crate::update::notice(&self.app.store);
        self.theme = Theme::new(self.app.host.colors());
    }

    fn rebuild(&mut self, keep: Option<String>) {
        let terms: Vec<String> = self.search.split_whitespace().map(String::from).collect();
        self.items = build_items(&self.rows, self.current(), self.view, &terms, now_ms());
        if !keep.is_some_and(|tag| self.select_tag(&tag)) {
            self.select_current();
        }
        self.reorder();
    }

    fn move_selection(&mut self, delta: isize) {
        let sessions: Vec<usize> =
            (0..self.items.len()).filter(|&i| matches!(self.items[i], Item::Session(_))).collect();
        if sessions.is_empty() {
            return;
        }
        let at = self.list.selected().and_then(|s| sessions.iter().position(|&i| i == s));
        let next = match at {
            Some(at) => at.saturating_add_signed(delta).min(sessions.len() - 1),
            None => 0,
        };
        self.list.select(Some(sessions[next]));
    }

    fn open_selected(&mut self) {
        let Some(row) = self.selected_row().cloned() else { return };
        match self.app.open(&row) {
            // El foco ya se fue a esa sesión: no hay nada que decir aquí.
            Ok(Opened::Focused | Opened::Moved) => {}
            Ok(Opened::Resumed) => self.say(format!("reanudada: {}", row.meta.title)),
            // Vive en otra terminal: desde la barra se va allá. Traerla a
            // esta ventana se hace desde el panel, que explica lo que implica.
            Ok(Opened::Elsewhere) => {
                if let Err(e) = self.app.go(&row) {
                    self.fail(format!("{e:#}"));
                }
            }
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// Devuelve el foco al chat de esta pestaña.
    fn back_to_chat(&mut self) {
        if self.hosted {
            return self.wants.push(Want::Chat);
        }
        if let Some(partner) = self.partner
            && let Err(e) = self.app.host.focus(partner)
        {
            self.fail(format!("{e:#}"));
        }
    }

    /// Sesión nueva en la carpeta y con el agente de la sesión bajo el
    /// cursor, igual que en el panel completo. En la ventana única hay sitio
    /// para preguntar en qué carpeta, y lo hace ella.
    fn new_session(&mut self) {
        if self.hosted {
            return self.wants.push(Want::New);
        }
        let base = self.selected_row().or_else(|| self.current().and_then(|i| self.rows.get(i)));
        let (cwd, agent) = match base {
            Some(row) => {
                let agent = self.app.folder_agent(&row.meta.cwd);
                (row.meta.cwd.clone(), agent.unwrap_or_else(|| row.meta.agent.clone()))
            }
            None => (home(), self.app.agent_for(&home())),
        };
        match self.app.new_session(&cwd, &agent) {
            Ok(()) => self.say(format!("nueva de {agent} en {}", project_name(&cwd))),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// Pregunta cuándo escribir «continua» en la sesión elegida.
    fn ask_nudge(&mut self) {
        let Some(row) = self.selected_row() else { return };
        match row.live.as_ref().map(|l| l.window.is_some()) {
            Some(true) => {
                self.nudge_for = row.meta.tag();
                self.nudge_input.clear();
                self.mode = Mode::Nudge;
            }
            Some(false) => self.fail("abierta en otra terminal: no se le puede escribir"),
            None => self.fail("no está abierta"),
        }
    }

    /// Programa el «continúa» con lo escrito: una hora, un plazo o, vacío,
    /// cuando vuelva el cupo del agente.
    fn apply_nudge(&mut self) {
        let Some(row) = self.rows.iter().find(|r| r.meta.tag() == self.nudge_for).cloned() else {
            self.mode = Mode::Normal;
            return self.fail("esa sesión ya no está");
        };
        let now = now_ms();
        let scheduled = nudge::when_from(&self.nudge_input, &self.limits, &row.meta.agent, now)
            .and_then(|when| nudge::schedule(&self.app, &row, when, None, now));
        match scheduled {
            Ok(n) => {
                self.mode = Mode::Normal;
                let at = n.short(nudge::limits_of(&self.limits, &n.agent), now);
                match crate::cmd::watcher_note(&self.app, now) {
                    None => self.say(format!("↪ {at} «{}»", n.text)),
                    Some(crate::cmd::OLD_WATCHER) => {
                        self.fail(format!("↪ {at}; el vigilante es de una versión anterior"));
                    }
                    Some(_) => self.fail(format!("↪ {at}, pero el vigilante no corre")),
                }
                self.nudges = nudge::pending(&self.app).unwrap_or_default();
            }
            // Se queda preguntando, con lo escrito a la vista.
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// Quita el «continúa» pendiente de la sesión elegida.
    fn cancel_nudge(&mut self) {
        let Some(row) = self.selected_row().cloned() else { return };
        match self.app.store.cancel_nudge(&row.meta.agent, &row.meta.id, now_ms()) {
            Ok(true) => self.say("continua quitado"),
            Ok(false) => self.say("no tenía continua"),
            Err(e) => self.fail(format!("{e:#}")),
        }
        self.nudges = nudge::pending(&self.app).unwrap_or_default();
    }

    fn pending(&self) -> Vec<Row> {
        self.rows.iter().filter(|r| r.pending).cloned().collect()
    }

    fn restore(&mut self) {
        let pending = self.pending();
        let failures: Vec<String> = pending
            .iter()
            .filter_map(|row| {
                self.app.open_quietly(row).err().map(|e| format!("{}: {e:#}", row.meta.title))
            })
            .collect();
        match failures.first() {
            None => self.say(format!("{} restauradas", pending.len())),
            Some(first) => self.fail(format!("{} fallaron · {first}", failures.len())),
        }
    }

    /// El panel completo, en una pestaña aparte. Con todo en la ventana de
    /// mando hay uno solo: se va a ese.
    fn open_panel(&mut self) {
        if self.hosted {
            return self.wants.push(Want::Panel);
        }
        if self.app.in_app() {
            if let Err(e) = self.app.show_home() {
                self.fail(format!("{e:#}"));
            }
            return;
        }
        let exe = match crate::app::own_exe() {
            Ok(exe) => exe.to_string_lossy().into_owned(),
            Err(e) => return self.fail(format!("{e:#}")),
        };
        let req = OpenRequest {
            cwd: home(),
            argv: vec![exe],
            title: crate::app::app_title(),
            group: None,
            tag: None,
            placement: Placement::Tab,
            keep_focus: false,
            env: Vec::new(),
        };
        if let Err(e) = self.app.host.open(&req) {
            self.fail(format!("{e:#}"));
        }
    }

    fn start_reindex(&mut self) {
        if self.index.is_none() {
            self.index = Some(spawn_reindex());
            self.last_reindex = Some(Instant::now());
        }
    }

    fn poll_index(&mut self) {
        if self.last_reindex.is_none_or(|t| t.elapsed() >= REINDEX_EVERY) {
            if self.unindexed {
                self.start_reindex();
            } else if self.index.is_none()
                && !self.guessed.is_empty()
                && self.last_look.is_none_or(|t| t.elapsed() >= UNSEEN_EVERY)
            {
                // Nadie dice qué sesión corren: se mira si hay una nueva en
                // disco, y solo entonces se relee.
                self.index = Some(spawn_reindex_if_unseen(self.guessed.clone()));
                self.last_look = Some(Instant::now());
            }
        }
        let Some(rx) = &self.index else { return };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.index = None,
            Ok(result) => {
                self.index = None;
                // Releer cuesta: la siguiente vez no llega antes de un rato.
                self.last_reindex = Some(Instant::now());
                match result {
                    Ok(_) => {
                        if let Err(e) = self.refresh() {
                            self.fail(format!("{e:#}"));
                        }
                    }
                    Err(e) => self.fail(e),
                }
            }
        }
    }

    // ---- entrada -------------------------------------------------------------

    /// Devuelve `true` para cerrar la barra.
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            // En la ventana única se quería interrumpir al agente, no cerrar.
            if self.hosted {
                self.say(NOT_HERE);
                return false;
            }
            return true;
        }
        match self.mode {
            Mode::Help => self.mode = Mode::Normal,
            Mode::ConfirmQuit => {
                self.mode = Mode::Normal;
                if matches!(key.code, KeyCode::Char('s' | 'S' | 'y')) {
                    return true;
                }
            }
            Mode::ConfirmRestore => {
                self.mode = Mode::Normal;
                if matches!(key.code, KeyCode::Char('s' | 'S' | 'y')) {
                    self.restore();
                    // Cada sesión reabierta se lleva el foco: vuelve a esta.
                    self.back_to_chat();
                }
            }
            Mode::Nudge => match key.code {
                KeyCode::Enter => self.apply_nudge(),
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Backspace => {
                    self.nudge_input.pop();
                }
                KeyCode::Char(c) => self.nudge_input.push(c),
                _ => {}
            },
            Mode::Search => match key.code {
                KeyCode::Esc => {
                    self.search.clear();
                    self.mode = Mode::Normal;
                    self.rebuild(None);
                }
                KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    self.open_selected();
                    // La búsqueda ya cumplió: la barra vuelve a lo que está en uso.
                    self.search.clear();
                    self.rebuild(None);
                }
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down => self.move_selection(1),
                KeyCode::Backspace => {
                    self.search.pop();
                    self.rebuild(None);
                }
                KeyCode::Char(c) => {
                    self.search.push(c);
                    self.rebuild(None);
                }
                _ => {}
            },
            Mode::Normal => match key.code {
                // La ventana única pregunta antes: una letra escrita en el
                // lado equivocado no se lleva todo de la vista.
                KeyCode::Char('q') if self.hosted => self.mode = Mode::ConfirmQuit,
                KeyCode::Char('x') if self.hosted => self.wants.push(Want::Close),
                KeyCode::Char('q' | 'x') if !self.hosted => return true,
                KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
                KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN),
                KeyCode::End | KeyCode::Char('G') => self.move_selection(isize::MAX),
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.open_selected(),
                KeyCode::Char('n') => self.new_session(),
                KeyCode::Char('c') => self.ask_nudge(),
                KeyCode::Char('C') => self.cancel_nudge(),
                KeyCode::Char('r') => match self.pending().len() {
                    0 => self.say("nada por restaurar"),
                    _ => self.mode = Mode::ConfirmRestore,
                },
                KeyCode::Char('t') => {
                    self.view = match self.view {
                        View::InUse => View::Recent,
                        View::Recent => View::InUse,
                    };
                    let keep = self.selected_row().map(|r| r.meta.tag());
                    self.rebuild(keep);
                }
                KeyCode::Char('/') => {
                    self.search.clear();
                    self.mode = Mode::Search;
                }
                KeyCode::Char('f') => self.open_panel(),
                KeyCode::Char('R') => {
                    self.start_reindex();
                    self.say("releyendo…");
                }
                KeyCode::Char('?') if self.hosted => self.wants.push(Want::Keys),
                KeyCode::Char('?') => self.mode = Mode::Help,
                // Con una búsqueda a la vista, la quita; si no, vuelve al chat.
                KeyCode::Esc if !self.search.is_empty() => {
                    self.search.clear();
                    self.rebuild(None);
                }
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => self.back_to_chat(),
                KeyCode::Char(_) if self.hosted => self.say(NOT_HERE),
                _ => {}
            },
        }
        false
    }

    pub(crate) fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.move_selection(-1),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .hits
                    .iter()
                    .find(|(y, height, _)| (*y..*y + *height).contains(&mouse.row))
                    .map(|(_, _, index)| *index);
                if let Some(index) = hit
                    && matches!(self.items.get(index), Some(Item::Session(_)))
                {
                    self.mode = Mode::Normal;
                    self.list.select(Some(index));
                    self.open_selected();
                }
            }
            _ => {}
        }
    }

    /// Al salir de la barra, el cursor vuelve a la sesión de esta pestaña.
    pub(crate) fn on_blur(&mut self) {
        if self.mode != Mode::Search {
            self.mode = Mode::Normal;
        }
        if self.search.is_empty() {
            self.select_current();
        }
    }

    /// La terminal le cambió el ancho a la barra.
    fn on_resize(&mut self, cols: u16) {
        if cols == self.width.cols {
            return;
        }
        self.width.cols = cols;
        let own = self.width.own_resize.is_some_and(|at| at.elapsed() < OWN_RESIZE_QUIET);
        if !own && self.born.elapsed() >= RESIZE_WARMUP {
            self.width.moved = Some(Instant::now());
        }
    }

    /// Cuando el ancho dejó de moverse: si lo cambió la persona arrastrando
    /// el borde, pasa a ser el de todas las barras.
    fn settle_width(&mut self) {
        if !self.width.moved.is_some_and(|at| at.elapsed() >= RESIZE_SETTLE) {
            return;
        }
        self.width.moved = None;
        let (Some(own), Some(partner)) = (self.own, self.partner) else { return };
        let Ok(windows) = self.app.host.list() else { return };
        let columns =
            |window: WindowRef| windows.iter().find(|w| w.window == window).map(|w| w.columns);
        let (Some(mine), Some(theirs)) = (columns(own), columns(partner)) else { return };
        let chosen = chosen_width(self.width.pair, mine, theirs, self.app.side_width());
        self.width.pair = Some(mine + theirs);
        if let Some(columns) = chosen
            && let Ok(true) = self.app.set_side_width(columns)
        {
            self.say(format!("ancho {columns}: lo toman todas las barras"));
        }
    }

    /// Toma el ancho que comparten las barras, si esta tiene otro.
    fn follow_width(&mut self) {
        let (Some(own), Some(_)) = (self.own, self.partner) else { return };
        // Mientras la persona lo mueve, o recién nacida, no se toca.
        if self.width.moved.is_some() || self.born.elapsed() < RESIZE_WARMUP {
            return;
        }
        let shared = self.app.side_width();
        if !should_follow(shared, self.width.cols, self.width.asked) {
            return;
        }
        self.width.asked = Some((shared, self.width.cols));
        self.width.own_resize = Some(Instant::now());
        // Si la terminal no puede darlo, la barra queda como está.
        let _ = self.app.host.resize_side(own, shared);
    }

    fn partner_gone(&self) -> bool {
        self.partner_pid.is_some_and(|pid| !proc::alive(pid))
    }

    fn event_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            self.sync_title();
            terminal.draw(|frame| self.draw(frame))?;

            let mut timeout = TICK.saturating_sub(self.last_tick.elapsed());
            if let Some(moved) = self.width.moved {
                // Para decidir el ancho en cuanto se quede quieto.
                timeout = timeout.min(RESIZE_SETTLE.saturating_sub(moved.elapsed()));
            }
            if event::poll(timeout)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if self.on_key(key) {
                            return Ok(());
                        }
                    }
                    Event::Mouse(mouse) => self.on_mouse(mouse),
                    Event::FocusLost => self.on_blur(),
                    Event::Resize(cols, _) => self.on_resize(cols),
                    _ => {}
                }
            }
            self.settle_width();
            if self.last_tick.elapsed() >= TICK {
                self.last_tick = Instant::now();
                if self.partner_gone() {
                    return Ok(());
                }
                self.follow_width();
                if let Err(e) = self.refresh() {
                    self.fail(format!("{e:#}"));
                }
                if self.last_slow.elapsed() >= SLOW_TICK {
                    self.refresh_slow();
                }
            }
            self.poll_index();
        }
    }

    /// El título de la ventana es el de la sesión: así la pestaña no pasa a
    /// llamarse "mando" cuando el foco está en la barra.
    fn sync_title(&mut self) {
        let title = match self.current().map(|i| &self.rows[i]) {
            Some(row) => format!("{} · {}", row.project(), row.meta.title),
            None => "mando".to_string(),
        };
        if title != self.title {
            let _ = execute!(std::io::stdout(), SetTitle(&title));
            self.title = title;
        }
    }

    // ---- dibujo --------------------------------------------------------------

    /// El bloque de abajo: por agente, cuánto ocupa y cuánto le queda de
    /// sus cupos.
    fn agent_lines(&self, width: usize) -> Vec<Line<'static>> {
        let t = &self.theme;
        let now = now_ms();
        // Margen, nombre corto, porcentaje y cuenta atrás; el resto es barra.
        let bar = width.saturating_sub(1 + 4 + 5 + 9 + 1).clamp(4, 16);
        let summaries = agent_summaries(&self.mem, &self.rows, &self.limits);
        if summaries.is_empty() {
            return Vec::new();
        }
        // Una regla encima, para separarlo de la lista.
        let mut lines =
            vec![Line::styled(format!(" {}", "─".repeat(width.saturating_sub(2))), t.faint())];
        for summary in &summaries {
            let mem = summary.mem.as_ref().map(|m| fmt_mem(m.bytes())).unwrap_or_default();
            let gap = width.saturating_sub(2 + summary.agent.chars().count() + mem.chars().count());
            lines.push(Line::from(vec![
                Span::styled(format!(" {}", summary.agent), t.strong()),
                Span::raw(" ".repeat(gap)),
                Span::styled(mem, t.muted()),
            ]));
            let Some(limits) = summary.limits else { continue };
            for window in &limits.windows {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(t.limit(&window.short_label(), window, now, 3, bar));
                lines.push(Line::from(spans));
            }
            if now - limits.at > LIMITS_STALE_MS {
                lines.push(Line::styled(
                    format!(" leído hace {}", rel_short(limits.at, now)),
                    t.muted(),
                ));
            }
        }
        lines
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.draw_in(frame, frame.area());
    }

    /// Dibuja la barra en `area`, que va de arriba abajo de la pantalla.
    pub(crate) fn draw_in(&mut self, frame: &mut Frame, area: Rect) {
        let mut agents = self.agent_lines(usize::from(area.width));
        // Si no cabe sin comerse la lista, no se muestra.
        if area.height < agents.len() as u16 + MIN_LIST_HEIGHT {
            agents.clear();
        }
        let [head, _, body, status, strip, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(agents.len() as u16),
            Constraint::Length(2),
        ])
        .areas(area);
        let width = usize::from(body.width);
        self.draw_head(frame, head);

        self.hits.clear();
        let t = &self.theme;
        if self.mode == Mode::Help {
            let lines: Vec<Line> = KEYS
                .iter()
                .chain(HELP_ALONE)
                .map(|(key, what)| match key.is_empty() {
                    // Sin tecla es una nota: va de corrido, atenuada.
                    true => Line::styled(format!(" {what}"), t.muted()),
                    false => Line::from(vec![
                        Span::styled(format!(" {key:<9}"), t.accent()),
                        Span::raw(*what),
                    ]),
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), body);
        } else if self.items.is_empty() {
            let text = if self.search.is_empty() { " nada abierto" } else { " sin resultados" };
            frame.render_widget(Line::styled(text, t.muted()), body);
        } else {
            self.draw_list(frame, body);
        }

        let t = &self.theme;
        let line = match (&self.mode, &self.status) {
            (Mode::ConfirmRestore, _) => Line::from(vec![
                Span::styled(format!(" ¿reabrir {}? ", self.pending().len()), t.strong()),
                Span::styled("s", t.accent()),
                Span::styled(" sí", t.muted()),
            ]),
            (Mode::ConfirmQuit, _) => Line::from(vec![
                Span::styled(" ¿salir de mando? ", t.strong()),
                Span::styled("s", t.accent()),
                Span::styled(" sí", t.muted()),
            ]),
            (_, Some((text, error, at))) if at.elapsed() < STATUS_TTL => {
                let style = if *error { t.error() } else { t.muted() };
                Line::styled(format!(" {}", truncate(text, width.saturating_sub(1))), style)
            }
            // Lo que se va escribiendo: cuándo.
            (Mode::Nudge, _) => Line::from(vec![
                Span::styled(format!(" «{}» ", self.app.cfg.nudge.text), t.strong()),
                Span::raw(format!("{}▏", self.nudge_input)),
            ]),
            _ => Line::default(),
        };
        frame.render_widget(line, status);
        frame.render_widget(Paragraph::new(agents), strip);

        let key = |key: &str, what: &str| {
            [
                Span::styled(format!(" {key}"), t.accent()),
                Span::styled(format!(" {what} "), t.muted()),
            ]
        };
        let hints: [Vec<Span>; 2] = match self.mode {
            Mode::Search => [[key("↵", "ir"), key("esc", "limpiar")].concat(), Vec::new()],
            Mode::Nudge => {
                // Qué pasa con la entrada vacía: a qué hora vuelve el cupo.
                let agent = self.nudge_for.split(':').next().unwrap_or_default();
                let empty = match nudge::quota_clock(&self.limits, agent, now_ms()) {
                    Some(at) => format!(" 03:30 · +2h · vacío: cupo {at}"),
                    None => " 03:30 · +2h (sin lectura de cupo)".to_string(),
                };
                [
                    [key("↵", "programar"), key("esc", "cancelar")].concat(),
                    vec![Span::styled(truncate(&empty, width), t.muted())],
                ]
            }
            // Con el teclado en el chat, lo que sirve desde allá.
            _ if self.hosted && !self.focused => [
                key(&self.leader, "atajos").to_vec(),
                [key("alt+↑↓", "o"), key("alt+1…9", "cambiar")].concat(),
            ],
            _ => [
                [key("↵", "ir"), key("n", "nueva"), key("r", "restaurar")].concat(),
                [key("/", "buscar"), key("c", "continua"), key("?", "ayuda")].concat(),
            ],
        };
        // Una versión nueva se anuncia en el segundo renglón: las teclas que
        // había ahí siguen en la ayuda.
        let hints = match (&self.update, self.mode) {
            (Some(note), Mode::Normal) => {
                let [first, _] = hints;
                [
                    first,
                    vec![Span::styled(
                        format!(" ↑ {}", truncate(note, width.saturating_sub(3))),
                        t.accent(),
                    )],
                ]
            }
            _ => hints,
        };
        frame.render_widget(Paragraph::new(hints.map(Line::from).to_vec()), foot);
    }

    /// Arriba: qué se está viendo y cuánta memoria ocupan los agentes.
    fn draw_head(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let width = usize::from(area.width);
        let label = match (self.mode, self.search.is_empty(), self.view) {
            (Mode::Search, _, _) => format!("/{}▏", self.search),
            (_, false, _) => format!("«{}»", self.search),
            (_, true, View::InUse) => "en uso".into(),
            (_, true, View::Recent) => "recientes".into(),
        };
        let used: u64 = self.mem.by_agent(&self.rows).iter().map(AgentMemory::bytes).sum();
        let total = if used > 0 { format!("mem {} ", fmt_mem(used)) } else { String::new() };
        let label = truncate(&label, width.saturating_sub(9 + total.chars().count()));
        let gap = width.saturating_sub(8 + label.chars().count() + total.chars().count());
        frame.render_widget(
            Line::from(vec![
                Span::styled(" mando", t.title()),
                Span::styled(format!("  {label}"), t.muted()),
                Span::raw(" ".repeat(gap)),
                Span::styled(total, t.muted()),
            ]),
            area,
        );
    }

    fn draw_list(&mut self, frame: &mut Frame, area: Rect) {
        let width = usize::from(area.width);
        let now = now_ms();
        let current = self.current();
        let look = Look {
            theme: &self.theme,
            default_agent: &self.app.cfg.default_agent,
            width,
            now,
            activity: &self.activity,
            nudges: &self.nudges,
            limits: &self.limits,
        };
        let mut heights = Vec::with_capacity(self.items.len());
        let entries: Vec<ListItem> = self
            .items
            .iter()
            .enumerate()
            .map(|(at, item)| {
                let lines = match item {
                    Item::Group { name, live, pending } => {
                        look.group(name, *live, *pending, at > 0)
                    }
                    Item::Session(i) => {
                        let row = &self.rows[*i];
                        let number = self.number_of(row);
                        look.session(row, Some(*i) == current, self.mem.of(row), number)
                    }
                };
                heights.push(lines.len() as u16);
                ListItem::new(lines)
            })
            .collect();
        // El cursor solo se marca si el teclado está en la barra.
        let cursor = if self.focused { self.theme.selected() } else { Style::new() };
        let list = List::new(entries).highlight_style(cursor);
        frame.render_stateful_widget(list, area, &mut self.list);

        let mut y = area.y;
        for (index, height) in heights.iter().enumerate().skip(self.list.offset()) {
            if y >= area.bottom() {
                break;
            }
            self.hits.push((y, *height, index));
            y += height;
        }
    }
}

/// Con qué se dibuja una fila de la lista.
struct Look<'a> {
    theme: &'a Theme,
    default_agent: &'a str,
    width: usize,
    now: i64,
    activity: &'a Activities,
    /// Los «continúa» pendientes y los cupos con que se calcula su hora.
    nudges: &'a [Nudge],
    limits: &'a [Limits],
}

/// Desde qué ancho cabe, junto a un subagente, lo que está usando.
const AGENT_TOOL_MIN_WIDTH: usize = 40;

impl Look<'_> {
    /// Encabezado de grupo: nombre a la izquierda, conteos a la derecha.
    /// Entre grupos va una línea en blanco.
    fn group(&self, name: &str, live: usize, pending: usize, spaced: bool) -> Vec<Line<'static>> {
        let t = self.theme;
        let mut counts = Vec::new();
        if live > 0 {
            counts.push(Span::styled(format!("●{live}"), t.status("idle")));
        }
        if pending > 0 {
            let space = if counts.is_empty() { "" } else { " " };
            counts.push(Span::styled(format!("{space}◐{pending}"), t.pending()));
        }
        let counts_width: usize = counts.iter().map(|s| s.content.chars().count()).sum();
        let name = truncate(name, self.width.saturating_sub(counts_width + 3).max(1));
        let gap = self.width.saturating_sub(name.chars().count() + counts_width + 2);
        let mut header =
            vec![Span::styled(format!(" {name}"), t.strong()), Span::raw(" ".repeat(gap))];
        header.extend(counts);
        if spaced { vec![Line::default(), Line::from(header)] } else { vec![Line::from(header)] }
    }

    /// Una sesión en dos líneas: marca y título; debajo, proyecto, estado (o
    /// lo que el agente está usando) y, si está abierta, la memoria que
    /// ocupa. Después, un renglón por subagente que tenga trabajando. Con
    /// `number`, el de la sesión en la ventana única va al final del título.
    fn session(
        &self,
        row: &Row,
        current: bool,
        mem: Option<&TreeMem>,
        number: Option<usize>,
    ) -> Vec<Line<'static>> {
        let t = self.theme;
        let (mark, mark_style) = match (&row.live, row.pending, row.pinned) {
            (Some(live), _, _) => ("●", t.status(&live.status)),
            (None, true, _) => ("◐", t.pending()),
            (None, false, true) => ("★", t.pinned()),
            (None, false, false) => ("·", t.muted()),
        };
        let bar = if current { Span::styled("▌", t.accent()) } else { Span::raw(" ") };
        let title_style = match (current, row.live.is_some() || row.pending) {
            (true, _) => t.strong(),
            (false, true) => Style::new(),
            (false, false) => t.muted(),
        };
        let room = self.width.saturating_sub(4);

        // El agente solo se nombra cuando no es el de siempre.
        let mut place = row.project();
        if row.meta.agent != self.default_agent {
            place.push_str(&format!(" · {}", row.meta.agent));
        }
        let (state, state_style) = match &row.live {
            Some(live) => {
                let running = self.activity.running(row);
                let word = status_label(&live.status);
                let state = match running_text(running, self.now) {
                    // Si espera una respuesta, eso va primero: la herramienta
                    // dice para qué (salvo que sea la propia pregunta).
                    Some(tool) if live.status == STATUS_WAITING => {
                        match running.iter().all(|call| call.kind == ToolKind::Ask) {
                            true => word.to_string(),
                            false => format!("{word}: {}", tool.trim_start_matches("▸ ")),
                        }
                    }
                    Some(tool) => tool,
                    None => word.to_string(),
                };
                (state, t.status(&live.status))
            }
            None => (rel_short(row.meta.last_active, self.now), t.muted()),
        };
        // Con un «continúa» programado, su hora va delante del estado.
        let state = match self
            .nudges
            .iter()
            .find(|n| n.agent == row.meta.agent && n.session == row.meta.id)
        {
            Some(n) => {
                let limits = nudge::limits_of(self.limits, &n.agent);
                format!("↪ {} · {state}", n.short(limits, self.now))
            }
            None => state,
        };
        // De una tarea del equipo, su número y cómo va, con las palabras de
        // `mando equipo`.
        let state = match (&row.task, &row.live) {
            (Some(task), Some(live)) if task.state == TaskState::Running => {
                let state = match live.status.as_str() {
                    _ if row.meta.id.starts_with(UNSTARTED) => "sin empezar".to_string(),
                    STATUS_IDLE => "quieta".to_string(),
                    STATUS_WAITING => state.replacen(status_label(STATUS_WAITING), "te espera", 1),
                    _ => state,
                };
                format!("nº {} · {state}", task.id)
            }
            (Some(task), _) => format!("nº {} {} · {state}", task.id, task.state.label()),
            (None, _) => state,
        };
        let state_width = state.chars().count();
        // A la derecha la memoria, si deja sitio para algo del lugar.
        let mem = mem
            .map(|m| fmt_mem(m.bytes))
            .filter(|m| room >= state_width + m.chars().count() + 8)
            .unwrap_or_default();
        let mem_width = if mem.is_empty() { 0 } else { mem.chars().count() + 1 };
        // El lugar cede sitio antes que el estado; en una barra muy angosta
        // queda solo el estado.
        let place_room = room.saturating_sub(mem_width + state_width + 3);
        let (place, state) = match place_room {
            0 => (String::new(), truncate(&state, room)),
            _ => (format!("{} · ", truncate(&place, place_room)), state),
        };
        let used = place.chars().count() + state.chars().count();
        let gap = room.saturating_sub(used + mem.chars().count());
        let title_room = room.saturating_sub(if number.is_some() { 2 } else { 0 });
        let title = truncate(&row.meta.title, title_room);
        let mut first = vec![bar, Span::styled(mark, mark_style), Span::raw(" ")];
        if let Some(number) = number {
            let pad = room.saturating_sub(title.chars().count() + 1);
            first.push(Span::styled(title, title_style));
            first.push(Span::raw(" ".repeat(pad)));
            first.push(Span::styled(number.to_string(), t.muted()));
        } else {
            first.push(Span::styled(title, title_style));
        }
        let mut lines = vec![
            Line::from(first),
            Line::from(vec![
                Span::styled(format!("   {place}"), t.muted()),
                Span::styled(state, state_style),
                Span::raw(" ".repeat(gap)),
                Span::styled(mem, t.muted()),
            ]),
        ];
        // Con un margen a la derecha, como el resto de la fila.
        let agents_width = self.width.saturating_sub(1);
        let tool_room = match self.width {
            w if w >= AGENT_TOOL_MIN_WIDTH => w / 3,
            _ => 0,
        };
        lines.extend(agent_lines(
            t,
            self.activity.agents(row),
            3,
            agents_width,
            tool_room,
            self.now,
        ));
        lines
    }
}

/// `mando side`: corre hasta que se cierra la ventana a la que acompaña.
pub fn run(window: Option<u64>) -> Result<()> {
    let app = App::load()?;
    // kitty le dice a cada ventana a qué proceso suyo pertenece.
    let host_pid = std::env::var("KITTY_PID").ok().and_then(|v| v.parse::<u32>().ok());
    let partner =
        window.zip(host_pid).map(|(window_id, host_pid)| WindowRef { host_pid, window_id });
    let mut side = Side::new(app, partner)?;

    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture, EnableFocusChange);
    let result = side.event_loop(&mut terminal);
    let _ = execute!(std::io::stdout(), DisableFocusChange, DisableMouseCapture);
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use mando_core::activity::{Activity, SubAgent, ToolCall};
    use mando_core::model::SessionMeta;
    use std::path::PathBuf;

    fn row(id: &str, group: &str, last_active: i64) -> Row {
        Row {
            meta: SessionMeta {
                agent: "claude".into(),
                id: id.into(),
                cwd: PathBuf::from(format!("/p/{group}/proj")),
                title: format!("título {id}"),
                started_at: last_active,
                last_active,
                ..Default::default()
            },
            group: group.into(),
            pinned: false,
            hidden: false,
            live: None,
            pending: false,
            task: None,
        }
    }

    fn open(mut r: Row, window: u64) -> Row {
        r.live = Some(LiveRow {
            agent: r.meta.agent.clone(),
            id: r.meta.id.clone(),
            pid: 1,
            cwd: r.meta.cwd.clone(),
            status: "idle".into(),
            window: Some(WindowRef { host_pid: 9, window_id: window }),
            last_seen: 0,
        });
        r
    }

    fn pending(mut r: Row) -> Row {
        r.pending = true;
        r
    }

    /// Lista legible: `grupo(vivas,pendientes)` y los ids de sus sesiones.
    fn shape(rows: &[Row], items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Item::Group { name, live, pending } => format!("{name}({live},{pending})"),
                Item::Session(i) => rows[*i].meta.id.clone(),
            })
            .collect()
    }

    const DAY: i64 = 24 * 3600 * 1000;

    #[test]
    fn in_use_view_lists_groups_by_name_in_every_tab() {
        let now = 100 * DAY;
        let rows = vec![
            open(row("a1", "andes", now), 1),
            pending(row("a2", "andes", now - DAY)),
            row("a3", "andes", now - DAY),
            open(row("p1", "personal", now - 5), 2),
            open(row("p0", "personal", now - 10), 3),
            pending(row("g1", "giunti", now - DAY)),
        ];
        let expected = ["andes(1,1)", "a1", "a2", "giunti(0,1)", "g1", "personal(2,0)", "p1", "p0"];
        // La lista es la misma en la pestaña de p0 que en cualquier otra.
        for current in [Some(4), Some(0), None] {
            let items = build_items(&rows, current, View::InUse, &[], now);
            assert_eq!(shape(&rows, &items), expected);
        }
        // La sesión de la pestaña entra aunque no esté "en uso".
        let items = build_items(&rows, Some(2), View::InUse, &[], now);
        assert_eq!(shape(&rows, &items)[..4], ["andes(1,1)", "a1", "a2", "a3"]);
    }

    #[test]
    fn a_task_goes_under_the_session_that_asked_for_it() {
        let by = |id: i64, parent: &str| {
            let parent = Some(parent.to_string());
            Some(crate::app::RowTask { id, state: TaskState::Running, parent })
        };
        let mut rows: Vec<Row> = [("jefe", 50), ("otra", 40), ("hija", 90), ("suelta", 80)]
            .iter()
            .enumerate()
            .map(|(at, (id, started))| {
                let mut r = open(row(id, "g", 1), at as u64);
                r.meta.started_at = *started;
                r
            })
            .collect();
        rows[2].task = by(12, &rows[0].meta.tag());
        // Quien la encargó no está a la vista: queda en su sitio.
        rows[3].task = by(13, "claude:cerrada");
        let items = build_items(&rows, None, View::InUse, &[], 100);
        let order: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                Item::Session(i) => Some(rows[*i].meta.id.as_str()),
                Item::Group { .. } => None,
            })
            .collect();
        assert_eq!(order, ["suelta", "jefe", "hija", "otra"]);
        let theme = Theme::new(None);
        let lines = look(&theme, 60, 100).session(&rows[2], false, None, None);
        assert!(text(&lines[1]).contains("nº 12 · quieta"), "{}", text(&lines[1]));
    }

    #[test]
    fn recent_view_adds_last_week_and_search_looks_everywhere() {
        let now = 100 * DAY;
        let mut hidden = row("oculta", "andes", now - DAY);
        hidden.hidden = true;
        let rows = vec![
            open(row("a1", "andes", now), 1),
            row("ayer", "andes", now - DAY),
            hidden,
            row("vieja", "andes", now - 30 * DAY),
        ];
        let in_use = build_items(&rows, None, View::InUse, &[], now);
        assert_eq!(shape(&rows, &in_use), ["andes(1,0)", "a1"]);
        let recent = build_items(&rows, None, View::Recent, &[], now);
        assert_eq!(shape(&rows, &recent), ["andes(1,0)", "a1", "ayer"]);
        let found = build_items(&rows, None, View::InUse, &["vieja".into()], now);
        assert_eq!(shape(&rows, &found), ["andes(0,0)", "vieja"]);
        // Las ocultas no aparecen ni buscándolas.
        let found = build_items(&rows, None, View::InUse, &["oculta".into()], now);
        assert!(found.is_empty());
    }

    #[test]
    fn open_sessions_keep_their_place_while_they_work() {
        let now = 100 * DAY;
        let mut first = open(row("primera", "andes", now - 50), 1);
        first.meta.started_at = now - DAY;
        let mut second = open(row("segunda", "andes", now - 900), 2);
        second.meta.started_at = now - 2 * DAY;
        let rows = vec![first, second];
        let before = shape(&rows, &build_items(&rows, None, View::InUse, &[], now));
        // La más vieja recibe actividad: el orden no cambia.
        let mut rows = rows;
        rows[1].meta.last_active = now;
        let after = shape(&rows, &build_items(&rows, None, View::InUse, &[], now));
        assert_eq!(before, after);
        assert_eq!(before, ["andes(2,0)", "primera", "segunda"]);
    }

    fn look(theme: &Theme, width: usize, now: i64) -> Look<'_> {
        static NOTHING: std::sync::LazyLock<Activities> =
            std::sync::LazyLock::new(Activities::default);
        Look {
            theme,
            default_agent: "claude",
            width,
            now,
            activity: &NOTHING,
            nudges: &[],
            limits: &[],
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn detail_names_the_agent_only_when_it_is_not_the_usual_one() {
        let theme = Theme::new(None);
        let detail = |row: &Row| {
            text(&look(&theme, 60, 3_600_000).session(row, false, None, None)[1]).trim().to_string()
        };
        let mut r = row("x", "andes", 0);
        assert_eq!(detail(&r), "proj · 1h");
        r.meta.agent = "codex".into();
        assert_eq!(detail(&r), "proj · codex · 1h");
        assert_eq!(detail(&open(r, 1)), "proj · codex · esperándote");
    }

    #[test]
    fn c_schedules_the_text_for_the_chosen_session_and_big_c_removes_it() {
        use crate::app::tests::{app_with, host_window, window};
        use mando_core::host::Gathered;
        use mando_core::nudge::When;
        let windows = vec![host_window(9, 1, false, false), host_window(8, 1, false, false)];
        let (app, _) = app_with(Placement::Tab, windows, Some(window(9)), Gathered::Here);
        let mut side = Side::new(app, Some(window(8))).unwrap();
        side.rows = vec![open(row("x", "andes", now_ms()), 8), row("y", "andes", now_ms() - 1)];
        side.rebuild(None);
        assert!(side.select_tag("claude:x"));
        let press = |side: &mut Side, code: KeyCode| side.on_key(KeyEvent::from(code));
        let draw = |side: &mut Side| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(34, 30)).unwrap();
            terminal.draw(|frame| side.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..30u16)
                .map(|y| {
                    (0..34u16).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        // La tecla se anuncia abajo, y al pulsarla pregunta cuándo.
        assert!(draw(&mut side).iter().any(|l| l.contains("c continua")));
        press(&mut side, KeyCode::Char('c'));
        assert_eq!(side.mode, Mode::Nudge);
        let lines = draw(&mut side);
        assert!(lines.iter().any(|l| l.contains("«continua» ▏")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("↵ programar")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("sin lectura de cupo")), "{lines:#?}");

        // Vacío y sin lectura de cupo: lo dice y sigue preguntando.
        press(&mut side, KeyCode::Enter);
        assert_eq!(side.mode, Mode::Nudge);
        assert!(
            side.status.as_ref().is_some_and(|(text, error, _)| *error && text.contains("cupo"))
        );

        for c in "+2h".chars() {
            press(&mut side, KeyCode::Char(c));
        }
        press(&mut side, KeyCode::Enter);
        assert_eq!(side.mode, Mode::Normal);
        assert_eq!(side.nudges.len(), 1);
        assert_eq!(side.nudges[0].session, "x");
        assert!(matches!(side.nudges[0].when, When::At(at) if at > now_ms() + 7_000_000));
        // Sin vigilante en la prueba, avisa de eso junto con la hora.
        let said = side.status.as_ref().map(|(text, _, _)| text.clone()).unwrap_or_default();
        assert!(said.starts_with("↪ ") && said.contains("vigilante"), "{said}");
        side.status = None;
        assert!(draw(&mut side).iter().any(|l| l.contains("↪ ")));

        press(&mut side, KeyCode::Char('C'));
        assert!(side.nudges.is_empty());
        // En una sesión cerrada (se ve entre las recientes) no hay dónde escribir.
        press(&mut side, KeyCode::Char('t'));
        assert!(side.select_tag("claude:y"));
        press(&mut side, KeyCode::Char('c'));
        assert_eq!(side.mode, Mode::Normal);
        assert!(
            side.status.as_ref().is_some_and(|(text, error, _)| *error && text.contains("abierta"))
        );
    }

    #[test]
    fn a_scheduled_text_shows_its_time_before_the_state() {
        use mando_core::nudge::{State, When, clock};
        let theme = Theme::new(None);
        let now = now_ms();
        let at = now + 2 * 3_600_000;
        let r = open(row("x", "andes", 0), 1);
        let nudges = [Nudge {
            id: 1,
            agent: "claude".into(),
            session: "x".into(),
            title: String::new(),
            text: "continua".into(),
            when: When::At(at),
            window: None,
            created_at: now,
            state: State::Pending,
            done_at: None,
            note: None,
        }];
        let marked = Look { nudges: &nudges, ..look(&theme, 44, now) };
        let line = text(&marked.session(&r, false, None, None)[1]);
        let marker = format!("proj · ↪ {} · esperándote", clock(at, now));
        assert!(line.trim_end().ends_with(&marker), "{line:?}");
        assert!(line.chars().count() <= 44, "{line:?}");
        // Otra sesión no lleva la marca.
        let other = open(row("y", "andes", 0), 2);
        assert!(!text(&marked.session(&other, false, None, None)[1]).contains('↪'));
        // Angosta, la hora se queda y el lugar cede.
        let narrow = Look { nudges: &nudges, ..look(&theme, 24, now) };
        let line = text(&narrow.session(&r, false, None, None)[1]);
        assert!(line.contains(&format!("↪ {}", clock(at, now))), "{line:?}");
        assert!(line.chars().count() <= 24, "{line:?}");
    }

    #[test]
    fn memory_sits_at_the_right_and_the_place_gives_way_before_the_status() {
        let theme = Theme::new(None);
        let mut r = open(row("x", "andes", 0), 1);
        r.meta.cwd = PathBuf::from("/p/un-proyecto-de-nombre-muy-largo");
        let mem = TreeMem { bytes: 391 * 1024 * 1024, procs: 7, top: Vec::new() };
        let line = text(&look(&theme, 30, 0).session(&r, false, Some(&mem), None)[1]);
        // Un margen a la derecha y el estado entero.
        assert_eq!(line.chars().count(), 29, "{line:?}");
        assert!(line.ends_with(" · esperándote 391M"), "{line:?}");
        // Sin sitio para el lugar, la memoria no se muestra y queda el estado.
        let narrow = text(&look(&theme, 18, 0).session(&r, false, Some(&mem), None)[1]);
        assert_eq!(narrow.trim(), "esperándote");
    }

    #[test]
    fn dragging_the_border_sets_the_width_for_every_side_panel() {
        // La barra pasó de 30 a 42 y el chat de 170 a 158: se movió el borde.
        assert_eq!(chosen_width(Some(200), 42, 158, 30), Some(42));
        // Cambió el tamaño de la ventana entera: no es una elección.
        assert_eq!(chosen_width(Some(200), 34, 190, 30), None);
        // Ya tenía el ancho compartido (lo tomó de otra barra).
        assert_eq!(chosen_width(Some(200), 42, 158, 42), None);
        // Sin saber cuánto sumaban antes, no se decide nada.
        assert_eq!(chosen_width(None, 42, 158, 30), None);

        // Las demás lo piden una vez; si la terminal no lo da, no insisten.
        assert!(should_follow(42, 30, None));
        assert!(!should_follow(42, 42, None));
        assert!(!should_follow(42, 30, Some((42, 30))));
        // Si después cambia su ancho por otra razón, vuelven a pedirlo.
        assert!(should_follow(42, 34, Some((42, 30))));
    }

    #[test]
    fn a_side_panel_takes_the_shared_width_and_shares_the_one_it_is_given() {
        use crate::app::tests::{app_with, host_window, taken, window};
        use mando_core::host::Gathered;
        let pair = |mine: u16, theirs: u16| {
            let mut side = host_window(9, 1, false, false);
            side.columns = mine;
            let mut chat = host_window(8, 1, false, false);
            chat.columns = theirs;
            vec![side, chat]
        };
        let (app, calls) = app_with(Placement::Tab, pair(30, 170), Some(window(9)), Gathered::Here);
        let mut side = Side::new(app, Some(window(8))).unwrap();
        side.born = Instant::now() - RESIZE_WARMUP;
        side.width.cols = 30;
        assert_eq!(side.width.pair, Some(200));

        // Otra barra anotó 42: esta lo pide, una sola vez.
        side.app.set_side_width(42).unwrap();
        side.follow_width();
        side.follow_width();
        assert_eq!(taken(&calls), ["resize 9 42"]);
        // El cambio que llega enseguida es el que pidió ella: no lo anota.
        side.on_resize(42);
        assert!(side.width.moved.is_none());

        // Más tarde la persona arrastra su borde hasta 50.
        side.width.own_resize = None;
        let (moved, _) = app_with(Placement::Tab, pair(50, 150), Some(window(9)), Gathered::Here);
        side.app.host = moved.host;
        side.on_resize(50);
        assert!(side.width.moved.is_some());
        // Mientras se mueve no se decide nada.
        side.settle_width();
        assert_eq!(side.app.side_width(), 42);
        side.width.moved = Some(Instant::now() - RESIZE_SETTLE);
        side.settle_width();
        assert_eq!(side.app.side_width(), 50);

        // Si cambia el tamaño de la ventana entera, no se anota nada…
        let (bigger, calls) =
            app_with(Placement::Tab, pair(56, 180), Some(window(9)), Gathered::Here);
        side.app.host = bigger.host;
        side.on_resize(56);
        side.width.moved = Some(Instant::now() - RESIZE_SETTLE);
        side.settle_width();
        assert_eq!(side.app.side_width(), 50);
        // …y la barra vuelve al ancho compartido.
        side.follow_width();
        assert_eq!(taken(&calls), ["resize 9 50"]);
    }

    fn with_activity(row: &Row, activity: Activity) -> Activities {
        let mut all = Activities::default();
        all.sessions.insert(row.meta.tag(), activity);
        all
    }

    #[test]
    fn a_session_open_in_the_window_shows_its_number_after_the_title() {
        let theme = Theme::new(None);
        let mut r = open(row("x", "andes", 0), 1);
        r.meta.title = "Un título bastante más largo que la barra".into();
        let line = |r: &Row, number| text(&look(&theme, 30, 0).session(r, false, None, number)[0]);
        // Sin número, el título ocupa todo el renglón.
        assert_eq!(line(&r, None).chars().count(), 29, "{:?}", line(&r, None));
        // Con número, cede dos columnas y el número queda en la última.
        let numbered = line(&r, Some(3));
        assert_eq!(numbered.chars().count(), 29, "{numbered:?}");
        assert!(numbered.ends_with("… 3"), "{numbered:?}");
        // Un título corto no arrima el número: sigue en su columna.
        r.meta.title = "Corto".into();
        let short = line(&r, Some(3));
        assert_eq!(short.chars().count(), 29, "{short:?}");
        assert!(short.ends_with("  3"), "{short:?}");
    }

    #[test]
    fn an_open_session_says_what_it_is_using_and_lists_its_subagents() {
        let theme = Theme::new(None);
        let mut r = open(row("x", "andes", 0), 1);
        r.meta.cwd = PathBuf::from("/p/hub");
        let status = |r: &mut Row, status: &str| {
            if let Some(live) = r.live.as_mut() {
                live.status = status.into();
            }
        };
        let deploy = ToolCall::shell("npx vercel deploy --prod", 0);
        let activity = with_activity(
            &r,
            Activity {
                running: vec![deploy.clone()],
                recent: Vec::new(),
                agents: vec![SubAgent {
                    id: "a".into(),
                    role: "coder".into(),
                    title: "Arregla el login".into(),
                    depth: 1,
                    last_active: 0,
                    running: vec![ToolCall::shell("cargo test", 0)],
                }],
            },
        );
        let lines = |r: &Row, width: usize| -> Vec<String> {
            let look = Look { activity: &activity, ..look(&theme, width, 0) };
            look.session(r, false, None, None)
                .iter()
                .map(|l| text(l).trim_end().to_string())
                .collect()
        };
        // Trabajando: en vez de la palabra, lo que corre.
        status(&mut r, "busy");
        assert_eq!(
            lines(&r, 34),
            [" ● título x", "   hub · ▸ vercel deploy", "   ↳ coder · Arregla el login"]
        );
        // Con sitio, también lo que usa el subagente.
        // (una columna de margen a la derecha, como el resto de la fila)
        assert_eq!(lines(&r, 48)[2], "   ↳ coder · Arregla el login      ▸ cargo test");
        // Pidiendo respuesta: eso primero, y para qué.
        status(&mut r, "waiting");
        assert_eq!(lines(&r, 44)[1], "   hub · pide respuesta: vercel deploy");
        // Esperándote: lo que quedó sin respuesta ya no corre; los
        // subagentes de fondo sí se siguen viendo.
        status(&mut r, "idle");
        assert_eq!(lines(&r, 34)[1], "   hub · esperándote");
        assert_eq!(lines(&r, 34).len(), 3);
        // Nada se sale del ancho.
        status(&mut r, "busy");
        for width in [12usize, 18, 24, 30, 44, 60] {
            let look = Look { activity: &activity, ..look(&theme, width, 0) };
            for line in look.session(&r, true, None, None) {
                let len = text(&line).chars().count();
                assert!(len <= width, "{len} > {width}: {:?}", text(&line));
            }
        }
    }

    #[test]
    fn lines_fit_the_width_they_are_given() {
        let theme = Theme::new(None);
        let mut r = open(row("x", "andes", 0), 1);
        r.meta.title = "Un título bastante más largo que la barra lateral".into();
        r.meta.cwd = PathBuf::from("/p/un-proyecto-de-nombre-muy-largo");
        let mem = TreeMem { bytes: 3 * 1024 * 1024 * 1024, procs: 40, top: Vec::new() };
        for width in [12usize, 16, 24, 30, 44] {
            let look = look(&theme, width, 0);
            for line in look.session(&r, true, Some(&mem), None).iter().chain(&look.group(
                "un-grupo-de-nombre-largo",
                12,
                3,
                false,
            )) {
                let len = text(line).chars().count();
                assert!(len <= width, "{len} > {width}: {:?}", text(line));
            }
        }
    }
}
