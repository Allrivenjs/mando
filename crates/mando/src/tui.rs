//! Interfaz interactiva: grupos a la izquierda, sesiones y detalle a la
//! derecha. Se refresca sola cada pocos segundos.

use crate::app::{
    Activities, AgentMemory, App, Memory, Opened, Row, agent_label, call_label, db_path,
    running_label,
};
use crate::cmd::{ago, matches_query, status_label, watcher_note};
use crate::dash::{self, Dash, Metric, Scale};
use crate::nudge;
use crate::theme::Theme;
use crate::usage::{self, By, Filter, Period, UsageLine};
use anyhow::Result;
use mando_core::activity::{SubAgent, ToolCall, main_call};
use mando_core::host::Control;
use mando_core::index::{self, IndexStats};
use mando_core::limits::Limits;
use mando_core::mem::{self, SystemMem};
use mando_core::nudge::{Nudge, When, parse_when, quota_to_wait};
use mando_core::shell;
use mando_core::store::{LiveRow, Store};
use mando_core::util::{
    fmt_cost_marked, fmt_mem, fmt_tokens, home, local_day, now_ms, rel_short, rel_time, tildify,
    truncate,
};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Cell, Clear, HighlightSpacing, List, ListItem, ListState, Paragraph, Row as TableRow, Table,
    TableState, Wrap,
};
use ratatui::{DefaultTerminal, Frame};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// Teclas que usa la interfaz; un atajo propio no puede pisarlas.
pub const RESERVED_KEYS: &str = "qjkhlgGnrR/ampxHud?btcC";

const ALL: &str = "todos";
const TICK: Duration = Duration::from_secs(2);
/// Espera tras mover la selección antes de pedir la pantalla de la sesión.
const PEEK_DELAY: Duration = Duration::from_millis(200);
const STATUS_TTL: Duration = Duration::from_secs(8);
/// Cada cuánto se releen los cupos y los colores de la terminal: cambian
/// despacio.
pub(crate) const SLOW_TICK: Duration = Duration::from_secs(15);
/// Una medición de memoria hecha por otra vista hace menos de esto se reusa.
pub(crate) const MEM_SHARED_MS: i64 = 8_000;
/// Qué usa cada agente se lee del final de su transcrito: las vistas
/// comparten la lectura si es de hace este tiempo o menos.
pub(crate) const ACTIVITY_SHARED_MS: i64 = 1_500;
/// Ancho mínimo de la columna del título para que quepa, además, lo que el
/// agente usa ahora.
const TOOL_TITLE_MIN: usize = 24;
/// Lo más que ocupa en la fila lo que el agente usa ahora.
const TOOL_MAX: usize = 28;
/// Subagentes que se listan bajo una sesión; si hay más, se cuentan.
pub(crate) const SUBAGENTS_SHOWN: usize = 4;
/// Desde cuándo se dice cuánto lleva una herramienta: antes es ruido.
const ELAPSED_FROM_MS: i64 = 60_000;
/// Una lectura de cupos más vieja que esto lo dice: puede faltarle uso.
pub(crate) const LIMITS_STALE_MS: i64 = 10 * 60 * 1000;
const GROUPS_WIDTH: u16 = 32;
/// El mismo panel cuando la terminal es angosta: va sin el total.
const GROUPS_NARROW: u16 = 24;
/// Separación entre columnas de las tablas.
const COLUMN_GAP: u16 = 2;
/// Ancho de las etiquetas del detalle (`carpeta`, `memoria`…).
const LABEL_WIDTH: usize = 10;

const HELP: &[(&str, &str)] = &[
    ("↑ ↓  j k", "moverse por las sesiones"),
    ("← →  h l  tab", "cambiar de grupo"),
    ("enter", "enfocar la sesión si está abierta; si no, reanudarla"),
    ("n", "sesión nueva en el proyecto seleccionado"),
    ("r", "restaurar lo que estaba abierto en el último apagado"),
    ("c  C", "programar que se escriba «continua» en la sesión · quitarlo"),
    ("/", "buscar (esc limpia)"),
    ("a", "filtrar por agente"),
    ("m", "mover el proyecto a otro grupo"),
    ("p", "fijar arriba"),
    ("x  H", "ocultar la sesión · ver las ocultas"),
    ("u", "uso de tokens (b desglose, t período)"),
    ("d", "tablero de consumo (t día/semana/mes, m qué se mide)"),
    ("R", "releer las sesiones del disco"),
    ("q", "salir"),
];

enum Mode {
    Normal,
    Search,
    Usage,
    /// El tablero de consumo.
    Dash,
    Help,
    /// Nombre de grupo para la carpeta.
    MoveGroup {
        cwd: PathBuf,
        input: String,
    },
    ConfirmRestore {
        count: usize,
    },
    /// Cuándo escribir «continua» en la sesión elegida.
    Nudge {
        /// `agente:id` de la sesión.
        tag: String,
        input: String,
    },
    /// La sesión elegida está abierta en otra terminal: ir allá o traerla.
    Elsewhere {
        /// `agente:id` de la sesión.
        tag: String,
        /// Está en medio de algo: traerla lo corta.
        busy: bool,
    },
}

struct GroupEntry {
    name: String,
    total: usize,
    live: usize,
    pending: usize,
    last: i64,
}

impl GroupEntry {
    fn new(name: &str) -> Self {
        GroupEntry { name: name.to_string(), total: 0, live: 0, pending: 0, last: 0 }
    }

    fn count(&mut self, row: &Row) {
        self.total += 1;
        self.live += usize::from(row.live.is_some());
        self.pending += usize::from(row.pending);
        self.last = self.last.max(row.meta.last_active);
    }
}

struct Status {
    text: String,
    error: bool,
    at: Instant,
}

/// Pantalla de la sesión seleccionada, o por qué no se puede ver.
struct Peek {
    tag: String,
    text: Result<String, String>,
}

struct Tui {
    app: App,
    rows: Vec<Row>,
    groups: Vec<GroupEntry>,
    group_name: String,
    visible: Vec<usize>,
    table: TableState,
    search: String,
    agent_filter: Option<String>,
    show_hidden: bool,
    mode: Mode,
    status: Option<Status>,
    peek: Option<Peek>,
    peek_due: Option<Instant>,
    control: Control,
    indexing: Option<Receiver<Result<IndexStats, String>>>,
    usage_by: By,
    usage_period: Period,
    usage_lines: Vec<UsageLine>,
    usage_total: Option<UsageLine>,
    dash_scale: Scale,
    dash_metric: Metric,
    dash: Option<Dash>,
    last_tick: Instant,
    theme: Theme,
    mem: Memory,
    /// Qué está usando cada sesión abierta.
    activity: Activities,
    system: Option<SystemMem>,
    limits: Vec<Limits>,
    /// Los «continúa» que faltan por escribir.
    nudges: Vec<Nudge>,
    last_slow: Instant,
}

pub fn run(app: App) -> Result<()> {
    let mut tui = Tui::new(app)?;
    // Esta ventana es el panel: las sesiones que se abran con todo en la
    // ventana de mando vienen a ella.
    tui.app.host.mark_home(true);
    let mut terminal = ratatui::init();
    let result = tui.event_loop(&mut terminal, &|| false);
    ratatui::restore();
    tui.app.host.mark_home(false);
    result
}

/// El panel dentro de la ventana única, sobre la pantalla que ella ya tiene.
/// Vuelve al salir del panel (`q`) o cuando `leave` dice que ya hay algo que
/// mostrar fuera: una sesión que se acaba de abrir.
pub fn run_in(app: App, terminal: &mut DefaultTerminal, leave: &dyn Fn() -> bool) -> Result<()> {
    Tui::new(app)?.event_loop(terminal, leave)
}

/// Relee los agentes en otro hilo para no congelar la interfaz.
pub(crate) fn spawn_reindex() -> Receiver<Result<IndexStats, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = Store::open(&db_path())
            .and_then(|store| index::reindex(&store, &mando_adapters::all()))
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(result);
    });
    rx
}

/// Como [`spawn_reindex`], pero solo si alguno de `agents` tiene en disco una
/// conversación que el índice no muestra todavía. Si no hay nada, no avisa.
pub(crate) fn spawn_reindex_if_unseen(agents: Vec<String>) -> Receiver<Result<IndexStats, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let adapters = mando_adapters::all();
        let result = Store::open(&db_path()).and_then(|store| {
            match index::has_unseen(&store, &adapters, &agents) {
                true => index::reindex(&store, &adapters).map(Some),
                false => Ok(None),
            }
        });
        match result {
            Ok(Some(stats)) => drop(tx.send(Ok(stats))),
            Ok(None) => {}
            Err(e) => drop(tx.send(Err(format!("{e:#}")))),
        }
    });
    rx
}

/// Columnas de la tabla de sesiones que caben en el ancho disponible. Se
/// quitan primero las que menos ayudan a encontrar una sesión.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Columns {
    agent: bool,
    group: bool,
    /// Tokens y costo, que van juntos.
    cost: bool,
    /// Ancho de la columna del proyecto; 0 si no se muestra.
    project: u16,
}

impl Columns {
    const TITLE_MIN: u16 = 16;

    fn fit(width: u16, group: bool) -> Columns {
        let mut columns = Columns { agent: true, group, cost: true, project: 20 };
        let steps: [fn(&mut Columns); 5] = [
            |c| c.cost = false,
            |c| c.group = false,
            |c| c.project = 12,
            |c| c.agent = false,
            |c| c.project = 0,
        ];
        for step in steps {
            if columns.needed() <= width {
                break;
            }
            step(&mut columns);
        }
        columns
    }

    /// Anchos de las columnas fijas a la izquierda del título.
    fn before(&self) -> Vec<u16> {
        let mut widths = vec![1];
        widths.extend(self.agent.then_some(8));
        widths.extend(self.group.then_some(12));
        widths.extend((self.project > 0).then_some(self.project));
        widths
    }

    /// Anchos de las columnas a la derecha del título: hace, mem y, si
    /// caben, tokens y costo.
    fn after(&self) -> Vec<u16> {
        let mut widths = vec![5, 5];
        if self.cost {
            widths.extend([7, 8]);
        }
        widths
    }

    /// Lo que ocupan las columnas fijas con sus separaciones y la marca de
    /// la fila bajo el cursor.
    fn fixed(&self) -> u16 {
        let (before, after) = (self.before(), self.after());
        let gaps = COLUMN_GAP * (before.len() + after.len()) as u16;
        1 + before.iter().chain(&after).sum::<u16>() + gaps
    }

    fn needed(&self) -> u16 {
        self.fixed() + Self::TITLE_MIN
    }
}

/// Un «continúa» todavía sin programar para esa sesión, para poder decir
/// cuándo se escribiría.
fn nudge_draft(row: &Row) -> Nudge {
    Nudge {
        id: 0,
        agent: row.meta.agent.clone(),
        session: row.meta.id.clone(),
        title: String::new(),
        text: String::new(),
        when: When::At(0),
        window: None,
        created_at: 0,
        state: mando_core::nudge::State::Pending,
        done_at: None,
        note: None,
    }
}

/// Lo que hay en marcha, listo para una fila: `▸ vercel deploy 3m`. El
/// tiempo aparece cuando ya lleva un rato.
pub(crate) fn running_text(running: &[ToolCall], now: i64) -> Option<String> {
    let mut text = format!("▸ {}", running_label(running)?);
    let since = main_call(running).map_or(0, |call| call.since);
    if since > 0 && now - since >= ELAPSED_FROM_MS {
        text.push_str(&format!(" {}", rel_short(since, now)));
    }
    Some(text)
}

/// Un texto a la izquierda y otro pegado a la derecha, en `width` columnas.
/// El de la derecha se muestra entero mientras quepa en `right_max`; el de
/// la izquierda se corta para dejarle sitio.
pub(crate) fn split_line(
    lead: Vec<Span<'static>>,
    left: (String, Style),
    right: Option<(String, Style)>,
    width: usize,
    right_max: usize,
) -> Line<'static> {
    let lead_width: usize = lead.iter().map(|s| s.content.chars().count()).sum();
    let room = width.saturating_sub(lead_width);
    let right = right
        .filter(|_| right_max > 0)
        .map(|(text, style)| (truncate(&text, right_max.min(room)), style))
        .filter(|(text, _)| !text.is_empty());
    let right_width = right.as_ref().map_or(0, |(text, _)| text.chars().count());
    // Entre uno y otro, al menos dos columnas.
    let left_room = match right_width {
        0 => room,
        w => room.saturating_sub(w + 2),
    };
    let left_text = truncate(&left.0, left_room);
    let gap = room.saturating_sub(left_text.chars().count() + right_width);
    let mut spans = lead;
    spans.push(Span::styled(left_text, left.1));
    if let Some((text, style)) = right {
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// Los renglones que van bajo una sesión, uno por subagente en marcha, con
/// lo que usa cada uno a la derecha. Si hay muchos, el último los cuenta.
pub(crate) fn agent_lines(
    theme: &Theme,
    agents: &[SubAgent],
    indent: usize,
    width: usize,
    right_max: usize,
    now: i64,
) -> Vec<Line<'static>> {
    let shown = match agents.len() {
        n if n > SUBAGENTS_SHOWN => SUBAGENTS_SHOWN - 1,
        n => n,
    };
    let lead = |depth: u32| {
        // Los que lanzó otro subagente van un paso más adentro.
        let extra = depth.saturating_sub(1).min(2) as usize;
        vec![Span::styled(format!("{}↳ ", " ".repeat(indent + extra)), theme.muted())]
    };
    let mut lines: Vec<Line<'static>> = agents
        .iter()
        .take(shown)
        .map(|agent| {
            let tool = running_text(&agent.running, now).map(|t| (t, theme.status("busy")));
            split_line(
                lead(agent.depth),
                (agent_label(agent), Style::new()),
                tool,
                width,
                right_max,
            )
        })
        .collect();
    if agents.len() > shown {
        let more = count(agents.len() - shown, "subagente más", "subagentes más");
        lines.push(split_line(lead(1), (more, theme.muted()), None, width, 0));
    }
    lines
}

/// `1 abierta`, `3 abiertas`.
pub(crate) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Teclas y lo que hacen, para la línea de ayuda de abajo.
pub(crate) fn hints(theme: &Theme, pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(" ")];
    for (key, what) in pairs {
        spans.push(Span::styled((*key).to_string(), theme.accent()));
        spans.push(Span::styled(format!(" {what}   "), theme.muted()));
    }
    spans
}

/// Lo mismo, quitando atajos hasta que quepan en `width`. Los últimos
/// `keep_last` (ayuda, salir) se quedan: se van primero los que están
/// justo antes.
pub(crate) fn hints_fit(
    theme: &Theme,
    pairs: &[(&str, &str)],
    keep_last: usize,
    width: usize,
) -> Vec<Span<'static>> {
    // Cada atajo ocupa tecla, espacio y texto; entre dos van tres espacios.
    let needed = |pairs: &[(&str, &str)]| -> usize {
        let text: usize =
            pairs.iter().map(|(k, w)| k.chars().count() + 1 + w.chars().count()).sum();
        1 + text + 3 * pairs.len().saturating_sub(1)
    };
    let mut pairs = pairs.to_vec();
    while needed(&pairs) > width && pairs.len() > keep_last {
        pairs.remove(pairs.len() - keep_last - 1);
    }
    hints(theme, &pairs)
}

/// Lo que se sabe de un agente para la franja de abajo: cuánto ocupa y
/// cuánto le queda de sus cupos.
pub(crate) struct AgentSummary<'a> {
    pub agent: String,
    pub mem: Option<AgentMemory>,
    pub limits: Option<&'a Limits>,
}

/// Un resumen por agente que ocupe memoria o tenga cupos leídos, por nombre.
pub(crate) fn agent_summaries<'a>(
    memory: &Memory,
    rows: &[Row],
    limits: &'a [Limits],
) -> Vec<AgentSummary<'a>> {
    let mut out: Vec<AgentSummary> = memory
        .by_agent(rows)
        .into_iter()
        .map(|mem| AgentSummary { agent: mem.agent.clone(), mem: Some(mem), limits: None })
        .collect();
    for reading in limits {
        match out.iter_mut().find(|summary| summary.agent == reading.agent) {
            Some(summary) => summary.limits = Some(reading),
            None => out.push(AgentSummary {
                agent: reading.agent.clone(),
                mem: None,
                limits: Some(reading),
            }),
        }
    }
    out.sort_by(|a, b| a.agent.cmp(&b.agent));
    out
}

/// Un agente en una línea: memoria y cupos, en columnas que coinciden de un
/// agente a otro.
fn agent_line(theme: &Theme, summary: &AgentSummary, now: i64, width: usize) -> Line<'static> {
    const NAME: usize = 10;
    const GAP: usize = 3;
    // Lo que ocupa una ventana además de su barra: nombre, porcentaje y
    // cuenta atrás en su forma más larga (`semana`, ` 100%`, ` ↻ 6d 23h`).
    const AROUND_BAR: usize = 7 + 5 + 9;
    /// La barra más corta que todavía se lee.
    const BAR_MIN: usize = 6;
    // Con sitio, la memoria se desglosa; si no, solo el total.
    let detailed = width >= 132;
    let mem_width: usize = if detailed { 38 } else { 8 };

    let mut spans = vec![Span::styled(format!(" {:<9}", summary.agent), theme.strong())];
    let mut mem_used = 0;
    if let Some(mem) = &summary.mem {
        let total = format!("{:>5}", fmt_mem(mem.bytes()));
        let mut detail = String::new();
        if detailed {
            if mem.sessions > 0 {
                detail.push_str(&format!("  {}", count(mem.sessions, "sesión", "sesiones")));
            }
            if mem.background_bytes > 0 {
                let joiner = if mem.sessions > 0 { " ·" } else { " " };
                detail.push_str(&format!("{joiner} {} de fondo", fmt_mem(mem.background_bytes)));
            }
        }
        mem_used = total.chars().count() + detail.chars().count();
        spans.push(Span::styled(total, theme.strong()));
        spans.push(Span::styled(detail, theme.muted()));
    }
    spans.push(Span::raw(" ".repeat(mem_width.saturating_sub(mem_used))));

    if let Some(limits) = summary.limits {
        let windows = limits.windows.len().max(1);
        let fixed = NAME + mem_width + windows * (AROUND_BAR + GAP);
        // Si no caben barras de un ancho legible, quedan el nombre corto,
        // el porcentaje con su color y la cuenta atrás.
        let roomy = width >= fixed + windows * BAR_MIN;
        let bar = if roomy { ((width - fixed) / windows).min(20) } else { 0 };
        let mut used_total = NAME + mem_width;
        for window in &limits.windows {
            let (part, slot) = match roomy {
                true => (theme.limit(&window.label(), window, now, 6, bar), AROUND_BAR + bar + GAP),
                false => (
                    theme.limit(&window.short_label(), window, now, 3, 0),
                    AROUND_BAR - 4 + GAP - 1,
                ),
            };
            let used: usize = part.iter().map(|s| s.content.chars().count()).sum();
            spans.extend(part);
            spans.push(Span::raw(" ".repeat(slot.saturating_sub(used))));
            used_total += slot.max(used);
        }
        let stale = format!("leído hace {}", rel_short(limits.at, now));
        if now - limits.at > LIMITS_STALE_MS && used_total + stale.chars().count() <= width {
            spans.push(Span::styled(stale, theme.muted()));
        }
    }
    Line::from(spans)
}

impl Tui {
    fn new(app: App) -> Result<Tui> {
        let control = app.host.control();
        let mut tui = Tui {
            app,
            rows: Vec::new(),
            groups: Vec::new(),
            group_name: ALL.to_string(),
            visible: Vec::new(),
            table: TableState::default(),
            search: String::new(),
            agent_filter: None,
            show_hidden: false,
            mode: Mode::Normal,
            status: None,
            peek: None,
            peek_due: Some(Instant::now()),
            control,
            indexing: Some(spawn_reindex()),
            usage_by: By::Group,
            usage_period: Period::Week,
            usage_lines: Vec::new(),
            usage_total: None,
            dash_scale: Scale::Day,
            dash_metric: Metric::Tokens,
            dash: None,
            last_tick: Instant::now(),
            theme: Theme::new(None),
            mem: Memory::default(),
            activity: Activities::default(),
            system: None,
            limits: Vec::new(),
            nudges: Vec::new(),
            last_slow: Instant::now(),
        };
        tui.refresh_slow();
        tui.refresh()?;
        Ok(tui)
    }

    /// Un panel sobre esa aplicación, sin leer nada del sistema: las
    /// pruebas le ponen las filas y lo dibujan.
    #[cfg(test)]
    fn for_test(app: App) -> Tui {
        Tui {
            app,
            rows: Vec::new(),
            groups: Vec::new(),
            group_name: ALL.to_string(),
            visible: Vec::new(),
            table: TableState::default(),
            search: String::new(),
            agent_filter: None,
            show_hidden: false,
            mode: Mode::Normal,
            status: None,
            peek: None,
            peek_due: None,
            control: Control::Full,
            indexing: None,
            usage_by: By::Group,
            usage_period: Period::Week,
            usage_lines: Vec::new(),
            usage_total: None,
            dash_scale: Scale::Day,
            dash_metric: Metric::Tokens,
            dash: None,
            last_tick: Instant::now(),
            theme: Theme::new(None),
            mem: Memory::default(),
            activity: Activities::default(),
            system: None,
            limits: Vec::new(),
            nudges: Vec::new(),
            last_slow: Instant::now(),
        }
    }

    // ---- datos ---------------------------------------------------------------

    fn say(&mut self, text: impl Into<String>) {
        self.status = Some(Status { text: text.into(), error: false, at: Instant::now() });
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.status = Some(Status { text: text.into(), error: true, at: Instant::now() });
    }

    fn selected(&self) -> Option<&Row> {
        self.table.selected().and_then(|i| self.visible.get(i)).map(|&i| &self.rows[i])
    }

    fn selected_tag(&self) -> Option<String> {
        self.selected().map(|r| r.meta.tag())
    }

    fn refresh(&mut self) -> Result<()> {
        // La selección se toma antes de reemplazar las filas: el orden puede
        // cambiar y el cursor debe seguir a la sesión, no a la posición.
        let keep = self.selected_tag();
        let live = self.app.sync_live()?;
        self.rows = self.app.rows(&live)?;
        self.mem = self.app.memory(&live, MEM_SHARED_MS)?;
        self.activity = self.app.activity(&self.rows, ACTIVITY_SHARED_MS)?;
        self.system = mem::system();
        self.rebuild(keep);
        self.run_nudges(&live);
        self.reload_view()
    }

    /// Escribe los «continúa» que ya vencieron y relee los que faltan.
    fn run_nudges(&mut self, live: &[LiveRow]) {
        for outcome in nudge::run_due(&self.app, live, Some(&self.limits), now_ms()) {
            match outcome.sent {
                true => self.say(outcome.message()),
                false => self.fail(outcome.message()),
            }
        }
        self.load_nudges();
    }

    fn load_nudges(&mut self) {
        match nudge::pending(&self.app) {
            Ok(nudges) => self.nudges = nudges,
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// El «continúa» pendiente de una sesión, si tiene.
    fn nudge_of(&self, row: &Row) -> Option<&Nudge> {
        self.nudges.iter().find(|n| n.agent == row.meta.agent && n.session == row.meta.id)
    }

    /// El cupo que la sesión tendría que esperar, si su agente dejó lectura.
    fn quota_for(&self, agent: &str) -> Option<When> {
        quota_to_wait(nudge::limits_of(&self.limits, agent), now_ms())
    }

    /// Pregunta cuándo escribir «continua» en la sesión elegida.
    fn ask_nudge(&mut self) {
        let Some(row) = self.selected() else { return };
        match row.live.as_ref().map(|l| l.window.is_some()) {
            Some(true) => self.mode = Mode::Nudge { tag: row.meta.tag(), input: String::new() },
            Some(false) => self.fail("está abierta en otra terminal: mando no le puede escribir"),
            None => self.fail("esa sesión no está abierta: ábrela y prográmalo después"),
        }
    }

    /// Programa el «continúa» con lo que se escribió: una hora, un plazo o,
    /// vacío, cuando vuelva el cupo del agente.
    fn apply_nudge(&mut self, tag: String, input: String) {
        let Some(row) = self.rows.iter().find(|r| r.meta.tag() == tag).cloned() else {
            return self.fail("esa sesión ya no está en la lista");
        };
        let now = now_ms();
        let when = match input.trim() {
            "" => self.quota_for(&row.meta.agent).ok_or_else(|| {
                anyhow::anyhow!(
                    "no hay un cupo de {} por esperar: escribe una hora (03:30) o un plazo (+2h)",
                    row.meta.agent
                )
            }),
            text => parse_when(text, chrono::Local::now()).map(When::At),
        };
        let scheduled = when.and_then(|when| nudge::schedule(&self.app, &row, when, None, now));
        match scheduled {
            Ok(n) => {
                let limits = nudge::limits_of(&self.limits, &n.agent);
                let mut text = format!("«{}» se escribirá {}", n.text, n.describe(limits, now));
                if let Some(note) = watcher_note(&self.app, now) {
                    text.push_str(&format!(". Ojo: {note}"));
                }
                self.say(text);
                self.load_nudges();
            }
            Err(e) => {
                self.fail(format!("{e:#}"));
                // Se queda preguntando, con lo escrito a la vista.
                self.mode = Mode::Nudge { tag, input };
            }
        }
    }

    /// Quita el «continúa» pendiente de la sesión elegida.
    fn cancel_nudge(&mut self) {
        let Some(row) = self.selected().cloned() else { return };
        match self.app.store.cancel_nudge(&row.meta.agent, &row.meta.id, now_ms()) {
            Ok(true) => self.say(format!("quitado el «continua» de {}", row.project())),
            Ok(false) => self.say("esa sesión no tiene un «continua» programado"),
            Err(e) => self.fail(format!("{e:#}")),
        }
        self.load_nudges();
    }

    /// Vuelve a sumar lo que muestra la vista de consumo que esté abierta.
    fn reload_view(&mut self) -> Result<()> {
        match self.mode {
            Mode::Usage => self.load_usage(),
            Mode::Dash => self.load_dash(),
            _ => Ok(()),
        }
    }

    /// Lo que cambia despacio: cupos de los agentes y colores de la terminal.
    fn refresh_slow(&mut self) {
        self.last_slow = Instant::now();
        self.limits = self.app.limits();
        self.theme = Theme::new(self.app.host.colors());
    }

    /// Recalcula con las mismas filas (cambió un filtro o el grupo).
    fn refilter(&mut self) {
        let keep = self.selected_tag();
        self.rebuild(keep);
    }

    /// Recalcula grupos y lista visible. `keep` es la sesión que debe quedar
    /// seleccionada si sigue a la vista.
    fn rebuild(&mut self, keep: Option<String>) {
        let previous = self.table.selected().unwrap_or(0);

        let mut groups: Vec<GroupEntry> = Vec::new();
        let mut all = GroupEntry::new(ALL);
        for row in self.rows.iter().filter(|r| self.show_hidden || !r.hidden) {
            let index = match groups.iter().position(|g| g.name == row.group) {
                Some(index) => index,
                None => {
                    groups.push(GroupEntry::new(&row.group));
                    groups.len() - 1
                }
            };
            groups[index].count(row);
            all.count(row);
        }
        groups.sort_by_key(|g| std::cmp::Reverse(g.last));
        groups.insert(0, all);
        if !groups.iter().any(|g| g.name == self.group_name) {
            self.group_name = ALL.to_string();
        }
        self.groups = groups;

        let terms: Vec<String> = self.search.split_whitespace().map(String::from).collect();
        self.visible = (0..self.rows.len())
            .filter(|&i| {
                let r = &self.rows[i];
                (self.show_hidden || !r.hidden)
                    && (self.group_name == ALL || r.group == self.group_name)
                    && self.agent_filter.as_ref().is_none_or(|a| &r.meta.agent == a)
                    && matches_query(r, &terms)
            })
            .collect();

        let position = keep
            .and_then(|tag| self.visible.iter().position(|&i| self.rows[i].meta.tag() == tag))
            .unwrap_or(previous.min(self.visible.len().saturating_sub(1)));
        self.table.select((!self.visible.is_empty()).then_some(position));
    }

    fn load_usage(&mut self) -> Result<()> {
        let rows = self.app.store.usage_rows(self.usage_period.since().as_deref())?;
        let filter = Filter {
            group: (self.group_name != ALL).then_some(self.group_name.as_str()),
            agent: self.agent_filter.as_deref(),
        };
        let (lines, total) = usage::aggregate(&rows, &self.app.resolver, self.usage_by, filter);
        self.usage_lines = lines;
        self.usage_total = Some(total);
        Ok(())
    }

    fn load_dash(&mut self) -> Result<()> {
        let today = chrono::Local::now().date_naive();
        let rows = self.app.store.usage_rows(Some(&self.dash_scale.since(today)))?;
        let filter = Filter {
            group: (self.group_name != ALL).then_some(self.group_name.as_str()),
            agent: self.agent_filter.as_deref(),
        };
        self.dash = Some(dash::build(
            &rows,
            &self.app.resolver,
            filter,
            self.dash_scale,
            self.dash_metric,
            today,
        ));
        Ok(())
    }

    fn selection_changed(&mut self) {
        self.peek = None;
        self.peek_due = Some(Instant::now() + PEEK_DELAY);
    }

    fn load_peek(&mut self) {
        self.peek_due = None;
        let Some(row) = self.selected() else {
            self.peek = None;
            return;
        };
        let tag = row.meta.tag();
        let text = match row.live.as_ref().map(|l| l.window) {
            None => {
                self.peek = None;
                return;
            }
            Some(None) => Err("abierta en otra terminal: no se puede ver su pantalla".to_string()),
            Some(Some(window)) => {
                self.app.host.read_text(window, false).map_err(|e| format!("{e:#}"))
            }
        };
        self.peek = Some(Peek { tag, text });
    }

    fn poll_index(&mut self) {
        let Some(rx) = &self.indexing else { return };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.indexing = None;
                self.fail("el índice se interrumpió");
            }
            Ok(result) => {
                self.indexing = None;
                match result {
                    Ok(stats) if stats.errors.is_empty() => {
                        if stats.parsed + stats.removed > 0 {
                            self.say(format!(
                                "índice al día: {}",
                                count(stats.parsed, "sesión leída", "sesiones leídas")
                            ));
                        }
                    }
                    Ok(stats) => self.fail(format!("índice con avisos: {}", stats.errors[0])),
                    Err(e) => self.fail(format!("índice: {e}")),
                }
                if let Err(e) = self.refresh() {
                    self.fail(format!("{e:#}"));
                }
            }
        }
    }

    // ---- acciones ------------------------------------------------------------

    fn move_selection(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() - 1;
        let current = self.table.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, last as isize) as usize;
        if Some(next) != self.table.selected() {
            self.table.select(Some(next));
            self.selection_changed();
        }
    }

    fn move_group(&mut self, delta: isize) {
        let count = self.groups.len() as isize;
        if count == 0 {
            return;
        }
        let current =
            self.groups.iter().position(|g| g.name == self.group_name).unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(count) as usize;
        self.group_name = self.groups[next].name.clone();
        self.table.select(Some(0));
        self.refilter();
        self.selection_changed();
        if let Err(e) = self.reload_view() {
            self.fail(format!("{e:#}"));
        }
    }

    fn open_selected(&mut self) {
        let Some(row) = self.selected().cloned() else { return };
        match self.app.open(&row) {
            Ok(Opened::Focused) => self.say(format!("enfocada: {}", row.meta.title)),
            Ok(Opened::Resumed) => self.say(format!("reanudada: {}", row.meta.title)),
            Ok(Opened::Moved) => self.say(format!("traída a esta ventana: {}", row.meta.title)),
            // No se puede mover sin cerrarla: la persona decide.
            Ok(Opened::Elsewhere) => {
                let busy = row
                    .live
                    .as_ref()
                    .is_some_and(|l| matches!(l.status.as_str(), "busy" | "shell"));
                self.mode = Mode::Elsewhere { tag: row.meta.tag(), busy };
            }
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// Respuesta a "está abierta en otra terminal": `bring` la cierra allá
    /// y la reanuda aquí; si no, se va a donde está.
    fn resolve_elsewhere(&mut self, tag: &str, bring: bool) {
        let Some(row) = self.rows.iter().find(|r| r.meta.tag() == tag).cloned() else {
            return self.fail("esa sesión ya no está en la lista");
        };
        let result = if bring { self.app.bring(&row) } else { self.app.go(&row) };
        match result {
            Ok(()) if bring => self.say(format!("traída a esta ventana: {}", row.meta.title)),
            Ok(()) => self.say(format!("enfocada: {}", row.meta.title)),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    fn new_in_selected(&mut self) {
        let Some(row) = self.selected().cloned() else { return };
        match self.app.new_session(&row.meta.cwd, &row.meta.agent) {
            Ok(()) => self.say(format!("sesión nueva de {} en {}", row.meta.agent, row.project())),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    fn pending_in_view(&self) -> Vec<Row> {
        self.rows
            .iter()
            .filter(|r| r.pending && (self.group_name == ALL || r.group == self.group_name))
            .cloned()
            .collect()
    }

    fn restore(&mut self) {
        let pending = self.pending_in_view();
        let mut failures = Vec::new();
        for row in &pending {
            if let Err(e) = self.app.open_quietly(row) {
                failures.push(format!("{}: {e:#}", row.meta.title));
            }
        }
        match failures.first() {
            None => self.say(count(pending.len(), "sesión restaurada", "sesiones restauradas")),
            Some(first) => {
                self.fail(format!("{} de {} fallaron · {first}", failures.len(), pending.len()))
            }
        }
    }

    fn toggle_mark(&mut self, hide: bool) {
        let Some(row) = self.selected().cloned() else { return };
        let result = if hide {
            self.app.store.set_hidden(&row.meta.agent, &row.meta.id, !row.hidden)
        } else {
            self.app.store.set_pinned(&row.meta.agent, &row.meta.id, !row.pinned)
        };
        match result.and_then(|()| self.refresh()) {
            Ok(()) => self.say(match (hide, row.hidden, row.pinned) {
                (true, false, _) => "oculta (H para ver las ocultas)",
                (true, true, _) => "visible otra vez",
                (false, _, false) => "fijada arriba",
                (false, _, true) => "ya no está fijada",
            }),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    fn cycle_agent(&mut self) {
        let agents: Vec<String> = self.app.adapters.iter().map(|a| a.id().to_string()).collect();
        self.agent_filter = match &self.agent_filter {
            None => agents.first().cloned(),
            Some(current) => {
                agents.iter().position(|a| a == current).and_then(|i| agents.get(i + 1)).cloned()
            }
        };
        self.refilter();
        self.selection_changed();
    }

    fn apply_group(&mut self, cwd: PathBuf, name: &str) {
        let name = name.trim();
        let result = self
            .app
            .store
            .set_group_override(&cwd, (!name.is_empty()).then_some(name))
            .and_then(|()| self.app.reload_groups())
            .and_then(|()| self.refresh());
        match result {
            Ok(()) if name.is_empty() => {
                self.say(format!("{}: vuelve a su grupo por regla", tildify(&cwd)))
            }
            Ok(()) => self.say(format!("{} → {name}", tildify(&cwd))),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    /// Atajo definido en la configuración.
    fn run_action(&mut self, key: char) {
        if RESERVED_KEYS.contains(key) {
            return;
        }
        let Some(action) = self.app.cfg.actions.iter().find(|a| a.key == key).cloned() else {
            return;
        };
        let Some(row) = self.selected().cloned() else { return };
        let command = action
            .run
            .replace("{cwd}", &shell::line_quote(&row.meta.cwd.to_string_lossy()))
            .replace("{id}", &shell::line_quote(&row.meta.id))
            .replace("{agent}", &shell::line_quote(&row.meta.agent))
            .replace("{group}", &shell::line_quote(&row.group))
            .replace("{title}", &shell::line_quote(&row.meta.title));
        let argv = shell::line_command(&command);
        let Some((program, args)) = argv.split_first() else { return };
        // Sin terminal: la salida del comando rompería el dibujo.
        let spawned = Command::new(program)
            .args(args)
            .current_dir(if row.meta.cwd.is_dir() { row.meta.cwd.clone() } else { home() })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(_) => self.say(format!("{}: {}", action.name, row.project())),
            Err(e) => self.fail(format!("{}: {e}", action.name)),
        }
    }

    // ---- teclado -------------------------------------------------------------

    /// Devuelve `true` para salir.
    fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Help => {}
            Mode::Search => self.on_search_key(key),
            Mode::MoveGroup { cwd, mut input } => match key.code {
                KeyCode::Enter => self.apply_group(cwd, &input),
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    input.pop();
                    self.mode = Mode::MoveGroup { cwd, input };
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    self.mode = Mode::MoveGroup { cwd, input };
                }
                _ => self.mode = Mode::MoveGroup { cwd, input },
            },
            Mode::Nudge { tag, mut input } => match key.code {
                KeyCode::Enter => self.apply_nudge(tag, input),
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    input.pop();
                    self.mode = Mode::Nudge { tag, input };
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    self.mode = Mode::Nudge { tag, input };
                }
                _ => self.mode = Mode::Nudge { tag, input },
            },
            Mode::ConfirmRestore { .. } => {
                if matches!(key.code, KeyCode::Char('s' | 'S' | 'y' | 'Y') | KeyCode::Enter) {
                    self.restore();
                }
            }
            Mode::Elsewhere { tag, .. } => match key.code {
                KeyCode::Enter => self.resolve_elsewhere(&tag, false),
                KeyCode::Char('t' | 'T') => self.resolve_elsewhere(&tag, true),
                // Cualquier otra tecla la deja donde está.
                _ => {}
            },
            Mode::Usage => {
                self.mode = Mode::Usage;
                match key.code {
                    KeyCode::Char('b') => self.usage_by = self.usage_by.next(),
                    KeyCode::Char('t') => self.usage_period = self.usage_period.next(),
                    KeyCode::Char('u') | KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Char('d') => self.mode = Mode::Dash,
                    KeyCode::Char('q') => return true,
                    KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.move_group(1),
                    KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => self.move_group(-1),
                    KeyCode::Char('a') => self.cycle_agent(),
                    _ => {}
                }
                if let Err(e) = self.reload_view() {
                    self.fail(format!("{e:#}"));
                }
            }
            Mode::Dash => {
                self.mode = Mode::Dash;
                match key.code {
                    KeyCode::Char('t') => self.dash_scale = self.dash_scale.next(),
                    KeyCode::Char('m') => self.dash_metric = self.dash_metric.next(),
                    KeyCode::Char('d') | KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Char('u') => self.mode = Mode::Usage,
                    KeyCode::Char('q') => return true,
                    KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.move_group(1),
                    KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => self.move_group(-1),
                    KeyCode::Char('a') => self.cycle_agent(),
                    _ => {}
                }
                if let Err(e) = self.reload_view() {
                    self.fail(format!("{e:#}"));
                }
            }
            Mode::Normal => return self.on_normal_key(key),
        }
        false
    }

    fn on_search_key(&mut self, key: KeyEvent) {
        self.mode = Mode::Search;
        match key.code {
            KeyCode::Enter => self.mode = Mode::Normal,
            KeyCode::Esc => {
                self.search.clear();
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                self.search.pop();
            }
            KeyCode::Down => return self.move_selection(1),
            KeyCode::Up => return self.move_selection(-1),
            KeyCode::Char(c) => self.search.push(c),
            _ => return,
        }
        self.table.select(Some(0));
        self.refilter();
        self.selection_changed();
    }

    fn on_normal_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc => {
                if !self.search.is_empty() || self.agent_filter.is_some() {
                    self.search.clear();
                    self.agent_filter = None;
                    self.refilter();
                    self.selection_changed();
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(isize::MAX / 2),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.move_group(1),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => self.move_group(-1),
            KeyCode::Enter => self.open_selected(),
            KeyCode::Char('n') => self.new_in_selected(),
            KeyCode::Char('r') => match self.pending_in_view().len() {
                0 => self.say("nada pendiente de restaurar aquí"),
                count => self.mode = Mode::ConfirmRestore { count },
            },
            KeyCode::Char('R') => {
                if self.indexing.is_none() {
                    self.indexing = Some(spawn_reindex());
                }
            }
            KeyCode::Char('/') => self.mode = Mode::Search,
            KeyCode::Char('a') => self.cycle_agent(),
            KeyCode::Char('m') => {
                if let Some(row) = self.selected() {
                    self.mode = Mode::MoveGroup { cwd: row.meta.cwd.clone(), input: String::new() };
                }
            }
            KeyCode::Char('c') => self.ask_nudge(),
            KeyCode::Char('C') => self.cancel_nudge(),
            KeyCode::Char('p') => self.toggle_mark(false),
            KeyCode::Char('x') => self.toggle_mark(true),
            KeyCode::Char('H') => {
                self.show_hidden = !self.show_hidden;
                self.refilter();
                self.selection_changed();
            }
            KeyCode::Char('u') => {
                self.mode = Mode::Usage;
                if let Err(e) = self.load_usage() {
                    self.fail(format!("{e:#}"));
                }
            }
            KeyCode::Char('d') => {
                self.mode = Mode::Dash;
                if let Err(e) = self.load_dash() {
                    self.fail(format!("{e:#}"));
                }
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char(c) => self.run_action(c),
            _ => {}
        }
        false
    }

    // ---- bucle ---------------------------------------------------------------

    fn event_loop(
        &mut self,
        terminal: &mut DefaultTerminal,
        leave: &dyn Fn() -> bool,
    ) -> Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;

            let until_tick = TICK.saturating_sub(self.last_tick.elapsed());
            let until_peek = self.peek_due.map(|due| due.saturating_duration_since(Instant::now()));
            let timeout = until_peek.map_or(until_tick, |p| p.min(until_tick));
            if event::poll(timeout)?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && (self.on_key(key) || leave())
            {
                return Ok(());
            }

            if self.last_tick.elapsed() >= TICK {
                self.last_tick = Instant::now();
                self.control = self.app.host.control();
                if let Err(e) = self.refresh() {
                    self.fail(format!("{e:#}"));
                }
                self.peek_due = Some(Instant::now());
                if self.last_slow.elapsed() >= SLOW_TICK {
                    self.refresh_slow();
                }
            }
            if self.peek_due.is_some_and(|due| due <= Instant::now()) {
                self.load_peek();
            }
            self.poll_index();
        }
    }

    // ---- dibujo --------------------------------------------------------------

    fn draw(&mut self, frame: &mut Frame) {
        let now = now_ms();
        let width = usize::from(frame.area().width);
        let agents: Vec<Line> = agent_summaries(&self.mem, &self.rows, &self.limits)
            .iter()
            .map(|summary| agent_line(&self.theme, summary, now, width))
            .collect();
        let [header, main, strip, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(agents.len() as u16),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let groups_width = if main.width >= 110 { GROUPS_WIDTH } else { GROUPS_NARROW };
        let [left, right] =
            Layout::horizontal([Constraint::Length(groups_width), Constraint::Min(0)]).areas(main);
        self.draw_header(frame, header);
        self.draw_groups(frame, left);
        if matches!(self.mode, Mode::Usage) {
            self.draw_usage(frame, right);
        } else if let (Mode::Dash, Some(dash)) = (&self.mode, &self.dash) {
            let group = (self.group_name != ALL).then(|| format!(" · {}", self.group_name));
            let agent = self.agent_filter.as_ref().map(|a| format!(" · solo {a}"));
            let scope = format!("{}{}", group.unwrap_or_default(), agent.unwrap_or_default());
            dash::draw(frame, right, &self.theme, dash, &scope);
        } else {
            let [list, detail] =
                Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .areas(right);
            self.draw_sessions(frame, list);
            self.draw_detail(frame, detail);
        }
        // Abajo: cuánto ocupa cada agente y cuánto le queda de sus cupos.
        frame.render_widget(Paragraph::new(agents), strip);
        self.draw_footer(frame, footer);
        if matches!(self.mode, Mode::Help) {
            self.draw_help(frame);
        }
    }

    /// Arriba: qué hay abierto y cuánta memoria ocupan los agentes.
    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let (live, pending, total) =
            self.groups.first().map_or((0, 0, 0), |all| (all.live, all.pending, all.total));
        let mut left = vec![
            Span::styled(format!(" {}", crate::app::app_title()), t.title()),
            Span::styled("   ●", t.status("idle")),
            Span::raw(format!(" {}", count(live, "abierta", "abiertas"))),
        ];
        if pending > 0 {
            left.push(Span::styled("   ◐", t.pending()));
            left.push(Span::raw(format!(" {pending} por restaurar")));
        }
        left.push(Span::styled(format!("   {}", count(total, "sesión", "sesiones")), t.muted()));

        let used: u64 = self.mem.by_agent(&self.rows).iter().map(AgentMemory::bytes).sum();
        let width_of =
            |spans: &[Span]| -> usize { spans.iter().map(|s| s.content.chars().count()).sum() };
        // Lo que ocupan los agentes, con su parte de la máquina si hay sitio.
        let room = usize::from(area.width).saturating_sub(width_of(&left) + 2);
        let mut right = Vec::new();
        if used > 0 {
            let share = self.system.filter(|s| s.total > 0).map(|system| {
                format!(
                    " · {:.0}% de {}",
                    used as f64 * 100.0 / system.total as f64,
                    fmt_mem(system.total)
                )
            });
            let long = vec![
                Span::styled("memoria de los agentes ", t.muted()),
                Span::styled(fmt_mem(used), t.strong()),
                Span::styled(share.unwrap_or_default(), t.muted()),
                Span::raw(" "),
            ];
            let short = vec![
                Span::styled("mem ", t.muted()),
                Span::styled(fmt_mem(used), t.strong()),
                Span::raw(" "),
            ];
            right =
                [long, short].into_iter().find(|spans| width_of(spans) <= room).unwrap_or_default();
        }
        let [left_area, right_area] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(width_of(&right) as u16)])
                .areas(area);
        frame.render_widget(Line::from(left), left_area);
        frame.render_widget(Line::from(right), right_area);
    }

    fn draw_groups(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let block = t.pane("Grupos");
        // Cursor, nombre, y a la derecha `●n ◐n` y, si hay sitio, el total.
        let show_total = area.width >= GROUPS_WIDTH;
        let name_width =
            usize::from(block.inner(area).width).saturating_sub(if show_total { 13 } else { 9 });
        let selected = self.groups.iter().position(|g| g.name == self.group_name);
        let items: Vec<ListItem> = self
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let (cursor, name_style) = match Some(i) == selected {
                    true => (Span::styled("▌", t.accent()), t.strong()),
                    false => (Span::raw(" "), Style::new()),
                };
                let name = format!("{:<name_width$} ", truncate(&g.name, name_width));
                let live = match g.live {
                    0 => Span::raw("    "),
                    n => Span::styled(format!("●{n:<3}"), t.status("idle")),
                };
                let pending = match g.pending {
                    0 => Span::raw("   "),
                    n => Span::styled(format!("◐{n:<2}"), t.pending()),
                };
                let total = if show_total { format!("{:>4}", g.total) } else { String::new() };
                ListItem::new(Line::from(vec![
                    cursor,
                    Span::styled(name, name_style),
                    live,
                    pending,
                    Span::styled(total, t.muted()),
                ]))
            })
            .collect();
        let mut state = ListState::default();
        state.select(selected);
        let list = List::new(items).block(block).highlight_style(t.selected());
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn sessions_title(&self) -> String {
        let mut title = format!("Sesiones · {} · {}", self.group_name, self.visible.len());
        if let Some(agent) = &self.agent_filter {
            title.push_str(&format!(" · solo {agent}"));
        }
        if !self.search.is_empty() {
            title.push_str(&format!(" · «{}»", self.search));
        }
        if self.show_hidden {
            title.push_str(" · con ocultas");
        }
        title
    }

    fn draw_sessions(&mut self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let block = t.pane(self.sessions_title());
        if self.visible.is_empty() {
            let text = if self.indexing.is_some() && self.rows.is_empty() {
                "leyendo las sesiones de tus agentes…"
            } else {
                "nada que mostrar con estos filtros"
            };
            frame.render_widget(Paragraph::new(text).style(t.muted()).block(block), area);
            return;
        }
        let now = now_ms();
        let right = |text: String| Line::from(text).right_aligned();
        let inner_width = block.inner(area).width;
        let columns = Columns::fit(inner_width, self.group_name == ALL);
        // El título toma lo que dejan las columnas fijas.
        let title_width = usize::from(inner_width.saturating_sub(columns.fixed()))
            .max(usize::from(Columns::TITLE_MIN));
        let rows: Vec<TableRow> = self
            .visible
            .iter()
            .map(|&i| {
                let r = &self.rows[i];
                let mark = match (&r.live, r.pending) {
                    (Some(l), _) => Span::styled("●", t.status(&l.status)),
                    (None, true) => Span::styled("◐", t.pending()),
                    _ => Span::raw(" "),
                };
                // El título, con lo que el agente usa ahora a la derecha y,
                // debajo, un renglón por subagente en marcha.
                let mut lead = match r.pinned {
                    true => vec![Span::styled("★ ", t.pinned())],
                    false => Vec::new(),
                };
                // Tiene un «continúa» programado: la hora, delante del título.
                if let Some(n) = self.nudge_of(r) {
                    let limits = nudge::limits_of(&self.limits, &n.agent);
                    lead.push(Span::styled(format!("↪ {} ", n.short(limits, now)), t.pending()));
                }
                let tool_max = match title_width {
                    // Lo que corre ahora pesa más que el final del título,
                    // que entero está en el detalle.
                    w if w >= TOOL_TITLE_MIN => (w * 3 / 5).min(TOOL_MAX),
                    _ => 0,
                };
                let tool = r.live.as_ref().and_then(|l| {
                    running_text(self.activity.running(r), now)
                        .map(|text| (text, t.status(&l.status)))
                });
                let mut title = vec![split_line(
                    lead,
                    (r.meta.title.clone(), Style::new()),
                    tool,
                    title_width,
                    tool_max,
                )];
                title.extend(agent_lines(
                    t,
                    self.activity.agents(r),
                    0,
                    title_width,
                    tool_max,
                    now,
                ));
                let height = title.len() as u16;
                let mut cells = vec![Cell::from(mark)];
                if columns.agent {
                    cells.push(Cell::from(r.meta.agent.clone()).style(t.muted()));
                }
                if columns.group {
                    cells.push(Cell::from(r.group.clone()));
                }
                if columns.project > 0 {
                    cells.push(Cell::from(truncate(&r.project(), usize::from(columns.project))));
                }
                cells.extend([
                    Cell::from(title),
                    Cell::from(right(rel_short(r.meta.last_active, now))),
                    Cell::from(right(self.mem.of(r).map(|m| fmt_mem(m.bytes)).unwrap_or_default())),
                ]);
                if columns.cost {
                    cells.extend([
                        Cell::from(right(fmt_tokens(r.meta.usage.total()))).style(t.muted()),
                        Cell::from(right(fmt_cost_marked(r.meta.cost_usd, r.meta.cost_partial)))
                            .style(t.muted()),
                    ]);
                }
                let row = TableRow::new(cells).height(height);
                if r.hidden { row.style(t.muted()) } else { row }
            })
            .collect();
        let left = |text: &'static str| Cell::from(text);
        let head = |text: &'static str| Cell::from(Line::from(text).right_aligned());
        let mut header = vec![left("")];
        header.extend(columns.agent.then(|| left("agente")));
        header.extend(columns.group.then(|| left("grupo")));
        header.extend((columns.project > 0).then(|| left("proyecto")));
        header.extend([left("título"), head("hace"), head("mem")]);
        if columns.cost {
            header.extend([head("tokens"), head("costo≈")]);
        }
        let widths = columns
            .before()
            .into_iter()
            .map(Constraint::Length)
            .chain([Constraint::Min(Columns::TITLE_MIN)])
            .chain(columns.after().into_iter().map(Constraint::Length));
        let table = Table::new(rows, widths)
            .header(TableRow::new(header).style(t.muted()).bottom_margin(1))
            .block(block)
            .column_spacing(COLUMN_GAP)
            .highlight_symbol(Span::styled("▌", t.accent()))
            .highlight_spacing(HighlightSpacing::Always)
            .row_highlight_style(t.selected());
        frame.render_stateful_widget(table, area, &mut self.table);
    }

    fn draw_detail(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let block = t.pane("Detalle");
        let Some(r) = self.selected() else {
            frame.render_widget(block, area);
            return;
        };
        let inner = block.inner(area);
        let m = &r.meta;
        let now = now_ms();
        let label = |text: &str| Span::styled(format!("{text:<LABEL_WIDTH$}"), t.muted());
        let also = |text: &str| Span::styled(format!("   {text} "), t.muted());

        // Estado y datos de la sesión, en una línea bajo el título.
        let mut facts = match (&r.live, r.pending) {
            (Some(l), _) => vec![
                Span::styled(format!("● {}", status_label(&l.status)), t.status(&l.status)),
                Span::styled("  ·  ", t.faint()),
            ],
            (None, true) => {
                vec![Span::styled("◐ por restaurar", t.pending()), Span::styled("  ·  ", t.faint())]
            }
            _ => Vec::new(),
        };
        let mut about = vec![m.agent.clone()];
        about.extend(m.model.clone());
        about.extend(m.branch.as_ref().map(|b| format!("rama {b}")));
        about.push(count(m.messages as usize, "mensaje", "mensajes"));
        facts.push(Span::raw(about.join(" · ")));

        let mut lines = vec![
            Line::styled(m.title.clone(), t.strong()),
            Line::from(facts),
            Line::default(),
            Line::from(vec![
                label("carpeta"),
                Span::raw(tildify(&m.cwd)),
                also("grupo"),
                Span::raw(r.group.clone()),
            ]),
            Line::from(vec![
                label("actividad"),
                Span::raw(format!("empezó {}", local_day(m.started_at))),
                also("última"),
                Span::raw(rel_time(m.last_active, now)),
                also("id"),
                Span::styled(m.id.clone(), t.muted()),
            ]),
            Line::from(vec![
                label("tokens"),
                Span::raw(format!(
                    "entrada {} · salida {} · caché leída {} · caché escrita {}",
                    fmt_tokens(m.usage.input),
                    fmt_tokens(m.usage.output),
                    fmt_tokens(m.usage.cache_read),
                    fmt_tokens(m.usage.cache_write)
                )),
                also("costo≈"),
                Span::raw(fmt_cost_marked(m.cost_usd, m.cost_partial)),
            ]),
        ];
        if let Some(l) = &r.live {
            let mut memory = vec![label("memoria")];
            match self.mem.of(r) {
                Some(tree) => {
                    memory.push(Span::styled(fmt_mem(tree.bytes), t.strong()));
                    memory.push(Span::raw(format!(
                        " en {}",
                        count(tree.procs, "proceso", "procesos")
                    )));
                    let top: Vec<String> = tree
                        .top
                        .iter()
                        .map(|(name, bytes)| format!("{name} {}", fmt_mem(*bytes)))
                        .collect();
                    memory.push(Span::styled(format!("   {}", top.join(" · ")), t.muted()));
                    if let Some(shared) = self.mem.background.get(&m.agent) {
                        memory.push(Span::styled(
                            format!(
                                "   más {} de fondo que comparte {}",
                                fmt_mem(shared.bytes),
                                m.agent
                            ),
                            t.muted(),
                        ));
                    }
                }
                None => memory.push(Span::styled("midiendo…", t.muted())),
            }
            lines.push(Line::from(memory));
            let place = match l.window {
                Some(w) => format!("kitty {} · ventana {}", w.host_pid, w.window_id),
                None => "en otra terminal".to_string(),
            };
            let mut process = vec![
                label("proceso"),
                Span::raw(format!("pid {}", l.pid)),
                also("en"),
                Span::raw(place),
            ];
            // Con todo en la ventana de mando, avisa de la que vive en otra
            // terminal: esa no se puede mover sin cerrarla.
            let elsewhere = self.app.in_app()
                && self.app.host.own_window().is_some_and(|own| {
                    l.window.is_none_or(|window| window.host_pid != own.host_pid)
                });
            if elsewhere {
                process.push(Span::styled(
                    "   otra terminal: enter pregunta si ir o traerla aquí",
                    t.muted(),
                ));
            }
            lines.push(Line::from(process));
            if let Some(n) = self.nudge_of(r) {
                let limits = nudge::limits_of(&self.limits, &n.agent);
                lines.push(Line::from(vec![
                    label("continua"),
                    Span::styled(
                        format!("↪ «{}» {}", n.text, n.describe(limits, now)),
                        t.pending(),
                    ),
                    Span::styled("   C lo quita", t.muted()),
                ]));
            }
        }
        if let Some(l) = &r.live {
            // Qué tiene en marcha, qué usó hace poco y a quién le delegó.
            let running = self.activity.running(r);
            if let Some(main) = main_call(running) {
                let mut using =
                    vec![label("usando"), Span::styled(call_label(main), t.status(&l.status))];
                if main.since > 0 && now - main.since >= ELAPSED_FROM_MS {
                    using.push(Span::styled(
                        format!("  hace {}", rel_short(main.since, now)),
                        t.muted(),
                    ));
                }
                if let Some(note) = &main.note {
                    using.push(Span::styled("  ·  ", t.faint()));
                    using.push(Span::raw(note.clone()));
                }
                let others: Vec<String> = running
                    .iter()
                    .filter(|call| !std::ptr::eq(*call, main))
                    .map(call_label)
                    .collect();
                if !others.is_empty() {
                    using.push(also("y"));
                    using.push(Span::raw(others.join(" · ")));
                }
                lines.push(Line::from(using));
            }
            let recent = self.activity.of(r).map_or(&[][..], |a| a.recent.as_slice());
            if !recent.is_empty() {
                let name = if running.is_empty() { "usó" } else { "antes" };
                lines.push(Line::from(vec![label(name), Span::raw(recent.join(" · "))]));
            }
            for agent in self.activity.agents(r) {
                let mut line = vec![label("subagente"), Span::raw(agent_label(agent))];
                if let Some(tool) = running_text(&agent.running, now) {
                    line.push(Span::styled(format!("   {tool}"), t.status("busy")));
                }
                line.push(Span::styled(
                    format!("   activo {}", ago(agent.last_active, now)),
                    t.muted(),
                ));
                lines.push(Line::from(line));
            }
        }
        if let Some(prompt) = &m.last_prompt {
            lines.push(Line::from(vec![label("último"), Span::raw(prompt.clone())]));
        }

        // La pantalla de la sesión ocupa lo que quede debajo.
        if let Some(peek) = self.peek.as_ref().filter(|p| p.tag == m.tag()) {
            let room = usize::from(inner.height).saturating_sub(lines.len() + 2);
            if room > 0 {
                let rule = usize::from(inner.width).saturating_sub(12);
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::styled("── ", t.faint()),
                    Span::styled("pantalla ", t.muted()),
                    Span::styled("─".repeat(rule), t.faint()),
                ]));
                match &peek.text {
                    Err(why) => lines.push(Line::styled(why.clone(), t.muted())),
                    Ok(text) => {
                        let screen: Vec<&str> = text.trim_end().lines().collect();
                        let from = screen.len().saturating_sub(room);
                        lines.extend(screen[from..].iter().map(|l| Line::raw(l.to_string())));
                    }
                }
            }
        }
        frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
    }

    fn draw_usage(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let scope =
            if self.group_name == ALL { String::new() } else { format!(" · {}", self.group_name) };
        let agent = self.agent_filter.as_ref().map(|a| format!(" · solo {a}")).unwrap_or_default();
        let title = format!(
            "Uso por {} · {}{scope}{agent}",
            self.usage_by.label(),
            self.usage_period.label()
        );
        let block = t.pane(title);
        // Con poco ancho se van primero las columnas de caché y después las
        // de entrada y salida: quedan sesiones y costo.
        let width = block.inner(area).width;
        let (show_cache, show_io) = (width >= 88, width >= 60);
        let cells = |l: &UsageLine| {
            let right = |s: String| Cell::from(Line::from(s).right_aligned());
            let mut cells = vec![Cell::from(l.key.clone()), right(l.sessions.to_string())];
            if show_io {
                cells.extend([right(fmt_tokens(l.usage.input)), right(fmt_tokens(l.usage.output))]);
            }
            if show_cache {
                cells.extend([
                    right(fmt_tokens(l.usage.cache_read)),
                    right(fmt_tokens(l.usage.cache_write)),
                ]);
            }
            cells.push(right(fmt_cost_marked(l.cost_usd, l.cost_partial)));
            TableRow::new(cells)
        };
        let mut rows: Vec<TableRow> = self.usage_lines.iter().map(cells).collect();
        if let Some(total) = &self.usage_total {
            rows.push(cells(total).style(t.strong()).top_margin(1));
        }
        let head = |text: &'static str| Cell::from(Line::from(text).right_aligned());
        let mut header = vec![Cell::from(self.usage_by.label()), head("sesiones")];
        let mut widths = vec![Constraint::Min(18), Constraint::Length(8)];
        if show_io {
            header.extend([head("entrada"), head("salida")]);
            widths.extend([Constraint::Length(9), Constraint::Length(9)]);
        }
        if show_cache {
            header.extend([head("caché leída"), head("caché escrita")]);
            widths.extend([Constraint::Length(11), Constraint::Length(13)]);
        }
        header.push(head("costo≈"));
        widths.push(Constraint::Length(8));
        let table = Table::new(rows, widths)
            .header(TableRow::new(header).style(t.muted()).bottom_margin(1))
            .column_spacing(COLUMN_GAP)
            .block(block);
        frame.render_widget(table, area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let line = match &self.mode {
            Mode::Search => Line::from(vec![
                Span::styled(" buscar ", t.title()),
                Span::raw(format!("{}▏", self.search)),
                Span::styled("   enter mantiene · esc limpia", t.muted()),
            ]),
            Mode::MoveGroup { cwd, input } => Line::from(vec![
                Span::styled(format!(" grupo para {} ", tildify(cwd)), t.title()),
                Span::raw(format!("{input}▏")),
                Span::styled("   vacío = volver a la regla · esc cancela", t.muted()),
            ]),
            Mode::Nudge { tag, input } => {
                let row = self.rows.iter().find(|r| &r.meta.tag() == tag);
                let quota = row.and_then(|r| self.quota_for(&r.meta.agent));
                let now = now_ms();
                let empty = match (row, quota) {
                    (Some(r), Some(when)) => {
                        let limits = nudge::limits_of(&self.limits, &r.meta.agent);
                        let at = Nudge { when, ..nudge_draft(r) }.describe(limits, now);
                        format!("vacío = {at}")
                    }
                    _ => "sin lectura de cupo de este agente".to_string(),
                };
                let text = &self.app.cfg.nudge.text;
                Line::from(vec![
                    Span::styled(format!(" escribir «{text}» "), t.title()),
                    Span::raw(format!("{input}▏")),
                    Span::styled(
                        format!("   hora 03:30 o plazo +2h · {empty} · esc cancela"),
                        t.muted(),
                    ),
                ])
            }
            Mode::ConfirmRestore { count: pending } => Line::from(vec![
                Span::styled(
                    format!(
                        " ¿Reabrir {} de «{}»? ",
                        count(*pending, "sesión", "sesiones"),
                        self.group_name
                    ),
                    t.strong(),
                ),
                Span::styled("s", t.accent()),
                Span::styled(" sí   cualquier otra tecla no", t.muted()),
            ]),
            Mode::Elsewhere { busy, .. } => {
                let mut spans = vec![
                    Span::styled(" Está abierta en otra terminal.  ", t.strong()),
                    Span::styled("enter", t.accent()),
                    Span::styled(" ir allá   ", t.muted()),
                    Span::styled("t", t.accent()),
                    Span::styled(" traerla aquí: se cierra allá y se reanuda aquí", t.muted()),
                ];
                if *busy {
                    spans.push(Span::styled(" · está trabajando, se corta", t.error()));
                }
                spans.push(Span::styled("   esc", t.accent()));
                spans.push(Span::styled(" dejarla", t.muted()));
                Line::from(spans)
            }
            Mode::Usage => Line::from(hints(
                t,
                &[
                    ("b", "desglose"),
                    ("t", "período"),
                    ("a", "agente"),
                    ("d", "tablero"),
                    ("u", "volver"),
                ],
            )),
            Mode::Dash => Line::from(hints_fit(
                t,
                &[
                    ("t", "día/semana/mes"),
                    ("m", "qué se mide"),
                    ("a", "agente"),
                    ("←→", "grupo"),
                    ("u", "tabla de uso"),
                    ("d", "volver"),
                ],
                1,
                usize::from(area.width),
            )),
            _ => match self.status.as_ref().filter(|s| s.at.elapsed() < STATUS_TTL) {
                Some(status) if status.error => {
                    Line::styled(format!(" {}", status.text), t.error())
                }
                Some(status) => Line::raw(format!(" {}", status.text)),
                None => {
                    let mut spans = hints_fit(
                        t,
                        &[
                            ("enter", "abrir"),
                            ("n", "nueva"),
                            ("r", "restaurar"),
                            ("c", "continua"),
                            ("/", "buscar"),
                            ("u", "uso"),
                            ("d", "tablero"),
                            ("?", "ayuda"),
                            ("q", "salir"),
                        ],
                        2,
                        usize::from(area.width),
                    );
                    if self.indexing.is_some() {
                        spans.push(Span::styled("leyendo sesiones…   ", t.muted()));
                    }
                    if let Control::LaunchOnly(_) | Control::Unavailable(_) = &self.control {
                        spans.push(Span::styled(
                            "kitty sin control remoto: `mando setup`",
                            t.pinned(),
                        ));
                    }
                    Line::from(spans)
                }
            },
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    fn draw_help(&self, frame: &mut Frame) {
        let t = &self.theme;
        let mut lines: Vec<Line> = vec![Line::default()];
        lines.extend(HELP.iter().map(|(keys, what)| {
            Line::from(vec![Span::styled(format!("{keys:<16}"), t.accent()), Span::raw(*what)])
        }));
        for action in self.app.cfg.actions.iter().filter(|a| !RESERVED_KEYS.contains(a.key)) {
            lines.push(Line::from(vec![
                Span::styled(format!("{:<16}", action.key), t.accent()),
                Span::raw(format!("{} (atajo propio)", action.name)),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("●", t.status("idle")),
            Span::styled(" esperándote  ", t.muted()),
            Span::styled("●", t.status("busy")),
            Span::styled(" trabajando  ", t.muted()),
            Span::styled("●", t.status("waiting")),
            Span::styled(" pide respuesta  ", t.muted()),
            Span::styled("●", t.status("")),
            Span::styled(" abierta  ", t.muted()),
            Span::styled("◐", t.pending()),
            Span::styled(" por restaurar  ", t.muted()),
            Span::styled("★", t.pinned()),
            Span::styled(" fijada", t.muted()),
        ]));
        lines.push(Line::styled(
            "mem: el agente y todo lo que lanzó · costo≈ lo anota cada agente: + le falta una \
             parte, — no lo reporta",
            t.muted(),
        ));
        lines.push(Line::styled(
            "cupos (abajo): lo que queda de cada ventana, según la última respuesta del agente",
            t.muted(),
        ));
        if self.app.in_app() {
            lines.push(Line::styled(
                "las sesiones se abren como pestañas de esta ventana; una abierta en otra \
                 terminal se puede traer (enter y luego t)",
                t.muted(),
            ));
        }
        lines.push(Line::default());
        let area = frame.area();
        let width = 104.min(area.width);
        let height = (lines.len() as u16 + 2).min(area.height);
        let popup = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(lines).block(t.pane("Teclas")).wrap(Wrap { trim: false }),
            popup,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mando_core::activity::{Activity, ToolKind};
    use mando_core::limits::LimitWindow;
    use mando_core::mem::TreeMem;
    use mando_core::model::SessionMeta;
    use mando_core::store::LiveRow;

    #[test]
    fn hints_that_do_not_fit_go_before_help_and_quit() {
        let pairs =
            [("enter", "abrir"), ("n", "nueva"), ("u", "uso"), ("?", "ayuda"), ("q", "salir")];
        let text = |width| {
            let spans = hints_fit(&Theme::new(None), &pairs, 2, width);
            spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim_end().to_string()
        };
        assert_eq!(text(80), " enter abrir   n nueva   u uso   ? ayuda   q salir");
        assert_eq!(text(50), " enter abrir   n nueva   u uso   ? ayuda   q salir");
        assert_eq!(text(49), " enter abrir   n nueva   ? ayuda   q salir");
        assert_eq!(text(32), " enter abrir   ? ayuda   q salir");
        // Ayuda y salir se quedan aunque no quepan.
        assert_eq!(text(5), " ? ayuda   q salir");
    }

    #[test]
    fn columns_drop_out_as_the_table_gets_narrower() {
        let full = Columns { agent: true, group: true, cost: true, project: 20 };
        assert_eq!(full.needed(), 99);
        assert_eq!(Columns::fit(140, true), full);
        assert_eq!(Columns::fit(99, true), full);
        // Primero el costo, después el grupo, el ancho del proyecto y el agente.
        assert_eq!(Columns::fit(98, true), Columns { cost: false, ..full });
        assert_eq!(Columns::fit(79, true), Columns { cost: false, group: false, ..full });
        let tight = Columns { agent: true, group: false, cost: false, project: 12 };
        assert_eq!(Columns::fit(60, true), tight);
        assert_eq!(Columns::fit(48, true), Columns { agent: false, ..tight });
        assert_eq!(Columns::fit(36, true), Columns { agent: false, project: 0, ..tight });
        // Dentro de un grupo no hay columna de grupo que quitar.
        assert_eq!(Columns::fit(90, false), Columns { group: false, ..full });
        for width in [34, 36, 48, 60, 79, 98, 99, 140] {
            let columns = Columns::fit(width, true);
            assert!(columns.needed() <= width, "{width}: {columns:?}");
        }
    }

    fn session(agent: &str, id: &str, live: bool) -> Row {
        let meta = SessionMeta { agent: agent.into(), id: id.into(), ..Default::default() };
        let live = live.then(|| LiveRow {
            agent: agent.into(),
            id: id.into(),
            pid: 1,
            cwd: "/p".into(),
            status: "idle".into(),
            window: None,
            last_seen: 0,
        });
        Row {
            meta,
            group: "g".into(),
            pinned: false,
            hidden: false,
            live,
            pending: false,
            task: None,
        }
    }

    fn shell(command: &str, since: i64) -> ToolCall {
        ToolCall::shell(command, since)
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn what_runs_now_names_the_command_and_how_long_it_has_been() {
        let now = 10 * 60_000;
        assert_eq!(running_text(&[], now), None);
        // Recién lanzado: sin tiempo.
        let fresh = [shell("vercel deploy --prod", now - 5_000)];
        assert_eq!(running_text(&fresh, now).as_deref(), Some("▸ vercel deploy"));
        // Lleva un rato, y hay otra llamada a la vez: destaca el comando.
        let long = [
            ToolCall::new(ToolKind::Read, "main.rs", now - 1_000),
            shell("gcloud run deploy api", now - 3 * 60_000),
        ];
        assert_eq!(running_text(&long, now).as_deref(), Some("▸ gcloud run deploy +1 3m"));
        let other = |kind, what: &str| call_label(&ToolCall::new(kind, what, 0));
        assert_eq!(other(ToolKind::Edit, "app.rs"), "edita app.rs");
        assert_eq!(
            other(ToolKind::Mcp, "cortex · search_knowledge"),
            "mcp cortex · search_knowledge"
        );
        assert_eq!(other(ToolKind::Ask, ""), "te pregunta");
        assert_eq!(other(ToolKind::Web, ""), "web");
        assert_eq!(other(ToolKind::Shell, ""), "terminal");
    }

    #[test]
    fn the_tool_sits_at_the_right_and_the_title_gives_way() {
        let line = |title: &str, tool: Option<&str>, width, max| {
            text(&split_line(
                Vec::new(),
                (title.to_string(), Style::new()),
                tool.map(|t| (t.to_string(), Style::new())),
                width,
                max,
            ))
        };
        assert_eq!(
            line("Despliegue", Some("▸ vercel deploy"), 30, 20),
            "Despliegue     ▸ vercel deploy"
        );
        // El título se corta; entre ambos quedan dos columnas.
        assert_eq!(
            line("Un título demasiado largo para caber", Some("▸ gh pr list"), 30, 20),
            "Un título demas…  ▸ gh pr list"
        );
        // La herramienta no pasa de su tope.
        assert_eq!(
            line("Título", Some("▸ gcloud run deploy"), 30, 10),
            "Título              ▸ gcloud …"
        );
        // Sin sitio para ella, solo el título.
        assert_eq!(line("Título", Some("▸ gh"), 16, 0), "Título");
        for width in [8usize, 16, 24, 40] {
            let out =
                line("Un título demasiado largo", Some("▸ terraform apply"), width, width / 2);
            assert!(out.chars().count() <= width, "{width}: {out:?}");
        }
    }

    fn sub(role: &str, title: &str, depth: u32, running: Vec<ToolCall>) -> SubAgent {
        SubAgent {
            id: title.into(),
            role: role.into(),
            title: title.into(),
            depth,
            last_active: 0,
            running,
        }
    }

    #[test]
    fn subagents_get_a_line_each_and_the_rest_are_counted() {
        let theme = Theme::new(None);
        let agents: Vec<SubAgent> = vec![
            sub("coder", "Arregla el login", 1, vec![shell("cargo test", 0)]),
            sub("Explore", "Busca usos", 2, Vec::new()),
            sub("", "Hypatia", 1, Vec::new()),
        ];
        let lines: Vec<String> =
            agent_lines(&theme, &agents, 0, 44, 16, 0).iter().map(text).collect();
        assert_eq!(
            lines,
            [
                "↳ coder · Arregla el login      ▸ cargo test",
                " ↳ Explore · Busca usos",
                "↳ Hypatia",
            ]
        );
        let many: Vec<SubAgent> =
            (0..7).map(|i| sub("coder", &format!("tarea {i}"), 1, Vec::new())).collect();
        let lines: Vec<String> = agent_lines(&theme, &many, 3, 30, 0, 0).iter().map(text).collect();
        assert_eq!(lines.len(), SUBAGENTS_SHOWN);
        assert_eq!(lines[0], "   ↳ coder · tarea 0");
        assert_eq!(lines[3], "   ↳ 4 subagentes más");
    }

    /// Dibuja el panel entero en memoria y devuelve sus renglones.
    fn screen(tui: &mut Tui, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| tui.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_panel_shows_what_each_open_session_is_using() {
        use crate::app::tests::app_with;
        use mando_core::host::{Gathered, Placement};
        let (app, _) = app_with(Placement::Tab, Vec::new(), None, Gathered::Here);
        let mut tui = Tui::for_test(app);
        let now = now_ms();
        let mut deploy = session("claude", "a", true);
        deploy.meta.title = "Despliegue del hub a producción".into();
        deploy.meta.cwd = "/p/hub-ti".into();
        deploy.meta.last_active = now;
        if let Some(live) = deploy.live.as_mut() {
            live.status = "busy".into();
        }
        let mut waiting = session("codex", "b", true);
        waiting.meta.title = "Migración de la base".into();
        waiting.meta.cwd = "/p/api".into();
        waiting.meta.last_active = now;
        // Codex no dice su estado: se muestra lo que tenga sin respuesta.
        if let Some(live) = waiting.live.as_mut() {
            live.status = "unknown".into();
        }
        // Abierta pero esperándote: lo que quedó sin respuesta no corre.
        let mut idle = session("claude", "c", true);
        idle.meta.title = "Revisión del informe".into();
        idle.meta.last_active = now;
        let mut closed = session("claude", "d", false);
        closed.meta.title = "Una sesión cerrada".into();
        closed.meta.last_active = now;
        tui.activity.sessions.insert(
            "claude:a".into(),
            Activity {
                running: vec![shell("cd web && npx vercel deploy --prod", now - 4 * 60_000)],
                recent: vec!["vercel".into(), "gcloud".into(), "gh".into()],
                agents: vec![
                    sub("coder", "Arregla el login", 1, vec![shell("cargo test", now)]),
                    sub("Explore", "Busca usos de la API", 1, Vec::new()),
                ],
            },
        );
        tui.activity.sessions.insert(
            "codex:b".into(),
            Activity { running: vec![shell("gcloud run deploy api", now)], ..Default::default() },
        );
        tui.activity.sessions.insert(
            "claude:c".into(),
            Activity { running: vec![shell("terraform apply", now)], ..Default::default() },
        );
        tui.rows = vec![deploy, waiting, idle, closed];
        tui.rebuild(None);
        let lines = screen(&mut tui, 132, 30);
        let all = lines.join("\n");
        println!("{all}");
        let line_with = |needle: &str| {
            lines.iter().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("falta {needle:?}"))
        };
        assert!(line_with("▌●").contains("▸ vercel deploy 4m"), "{all}");
        assert!(line_with("↳ coder · Arregla").contains("▸ cargo test"), "{all}");
        assert!(all.contains("↳ Explore · Busca usos de la API"), "{all}");
        assert!(line_with("Migración").contains("▸ gcloud run deploy"), "{all}");
        assert!(!all.contains("terraform"), "la que te espera no muestra nada en marcha:\n{all}");
        // El detalle de la sesión bajo el cursor.
        assert!(line_with("usando").contains("vercel deploy"), "{all}");
        assert!(line_with("antes").contains("vercel · gcloud · gh"), "{all}");
        assert!(line_with("subagente ").contains("coder · Arregla el login"), "{all}");

        // En una terminal angosta nada se sale de su sitio.
        for (width, height) in [(64u16, 24u16), (88, 24), (200, 40)] {
            let lines = screen(&mut tui, width, height);
            assert!(lines.iter().any(|l| l.contains("Despliegue")), "{width}: {lines:#?}");
        }
    }

    #[test]
    fn c_asks_when_and_the_session_shows_what_is_scheduled() {
        use crate::app::tests::{app_with, window};
        use mando_core::host::{Gathered, Placement};
        use mando_core::limits::LimitWindow;
        use mando_core::nudge::QUOTA_MARGIN_MS;
        let (app, _) = app_with(Placement::Tab, Vec::new(), None, Gathered::Here);
        let mut tui = Tui::for_test(app);
        let now = now_ms();
        let hour = 3_600_000;
        let mut stuck = session("codex", "a", true);
        stuck.meta.title = "Migración de la base".into();
        stuck.meta.cwd = "/p/api".into();
        stuck.meta.last_active = now;
        if let Some(live) = stuck.live.as_mut() {
            live.window = Some(window(5));
        }
        let mut closed = session("claude", "b", false);
        closed.meta.title = "Una sesión cerrada".into();
        closed.meta.last_active = now - 1;
        tui.rows = vec![stuck, closed];
        tui.rebuild(None);
        tui.limits = vec![
            Limits::new(
                "codex",
                vec![
                    LimitWindow::five_hours(100.0, Some(now + 2 * hour)),
                    LimitWindow::week(60.0, Some(now + 90 * hour)),
                ],
                now,
            )
            .unwrap(),
        ];
        let press = |tui: &mut Tui, code: KeyCode| tui.on_key(KeyEvent::from(code));
        let type_in = |tui: &mut Tui, text: &str| {
            for c in text.chars() {
                tui.on_key(KeyEvent::from(KeyCode::Char(c)));
            }
        };
        let has = |lines: &[String], needle: &str| lines.iter().any(|l| l.contains(needle));

        // La tecla pregunta cuándo, y dice qué pasa si no se escribe nada.
        press(&mut tui, KeyCode::Char('c'));
        assert!(matches!(tui.mode, Mode::Nudge { .. }));
        let lines = screen(&mut tui, 150, 30);
        let footer = lines.last().unwrap();
        assert!(footer.contains("escribir «continua»"), "{footer}");
        assert!(footer.contains("vacío = cuando vuelva el cupo de 5h"), "{footer}");

        // Algo que no es una hora: lo dice y sigue preguntando.
        type_in(&mut tui, "pronto");
        press(&mut tui, KeyCode::Enter);
        assert!(matches!(&tui.mode, Mode::Nudge { input, .. } if input == "pronto"));
        assert!(tui.status.as_ref().is_some_and(|s| s.error));
        assert!(tui.nudges.is_empty());

        // Vacío: cuando vuelva el cupo del agente.
        for _ in 0.."pronto".len() {
            press(&mut tui, KeyCode::Backspace);
        }
        press(&mut tui, KeyCode::Enter);
        assert!(matches!(tui.mode, Mode::Normal));
        assert_eq!(tui.nudges.len(), 1);
        assert_eq!(tui.nudges[0].when, When::Quota { minutes: 300, reset: now + 2 * hour });
        let said = tui.status.as_ref().map(|s| s.text.clone()).unwrap_or_default();
        assert!(said.starts_with("«continua» se escribirá cuando vuelva el cupo de 5h"), "{said}");
        // Sin vigilante de esta versión, avisa de qué depende.
        assert!(said.contains("el vigilante no está corriendo"), "{said}");

        // La fila lleva la marca con la hora, y el detalle lo dice entero.
        tui.status = None;
        let lines = screen(&mut tui, 150, 30);
        let row = lines.iter().find(|l| l.contains("api")).expect("la fila de la sesión");
        let at = mando_core::nudge::clock(now + 2 * hour + QUOTA_MARGIN_MS, now);
        assert!(row.contains(&format!("↪ {at} Migración de la base")), "{row}");
        assert!(has(&lines, "↪ «continua» cuando vuelva el cupo de 5h"), "{lines:#?}");
        assert!(has(&lines, "C lo quita"));
        assert!(lines.last().unwrap().contains("c continua"), "{}", lines.last().unwrap());

        // Una hora reemplaza a lo que había; C lo quita.
        press(&mut tui, KeyCode::Char('c'));
        type_in(&mut tui, "+2h");
        press(&mut tui, KeyCode::Enter);
        assert_eq!(tui.nudges.len(), 1);
        assert!(matches!(tui.nudges[0].when, When::At(at) if (at - now - 2 * hour).abs() < 5_000));
        press(&mut tui, KeyCode::Char('C'));
        assert!(tui.nudges.is_empty());
        tui.status = None;
        let lines = screen(&mut tui, 150, 30);
        assert!(!has(&lines, "↪"), "{lines:#?}");

        // En una sesión cerrada no hay dónde escribir.
        press(&mut tui, KeyCode::Down);
        press(&mut tui, KeyCode::Char('c'));
        assert!(matches!(tui.mode, Mode::Normal));
        assert!(tui.status.as_ref().is_some_and(|s| s.error && s.text.contains("no está abierta")));
    }

    #[test]
    fn what_is_due_is_written_on_the_next_pass_and_the_panel_says_so() {
        use crate::app::tests::{app_with, host_window, taken, window};
        use mando_core::host::{Gathered, Placement};
        let windows = vec![host_window(5, 1, false, false)];
        let (app, calls) = app_with(Placement::Tab, windows, None, Gathered::Here);
        let mut tui = Tui::for_test(app);
        let now = now_ms();
        let mut stuck = session("codex", "a", true);
        stuck.meta.title = "Migración de la base".into();
        let live = LiveRow { window: Some(window(5)), ..stuck.live.clone().unwrap() };
        stuck.live = Some(live.clone());
        nudge::schedule(&tui.app, &stuck, When::At(now - 1_000), None, now - 60_000).unwrap();
        tui.rows = vec![stuck];
        tui.rebuild(None);
        tui.load_nudges();
        assert_eq!(tui.nudges.len(), 1);

        tui.run_nudges(&[live]);
        assert_eq!(taken(&calls), ["send 5 \"continua\"", "send 5 \"\\r\""]);
        assert!(tui.nudges.is_empty());
        let said = tui.status.as_ref().map(|s| (s.text.clone(), s.error));
        assert_eq!(said, Some(("«continua» escrito en «Migración de la base»".into(), false)));
    }

    #[test]
    fn the_board_opens_with_d_and_its_keys_change_what_it_shows() {
        use crate::app::tests::app_with;
        use mando_core::host::{Gathered, Placement};
        let (app, _) = app_with(Placement::Tab, Vec::new(), None, Gathered::Here);
        let mut tui = Tui::for_test(app);
        let press = |tui: &mut Tui, key: char| tui.on_key(KeyEvent::from(KeyCode::Char(key)));
        assert!(!press(&mut tui, 'd'));
        assert!(matches!(tui.mode, Mode::Dash));
        // Sin nada registrado lo dice, en vez de una gráfica vacía.
        let lines = screen(&mut tui, 120, 34).join("\n");
        assert!(lines.contains("Tablero · últimos 30 días"), "{lines}");
        assert!(lines.contains("Sin consumo registrado en este período."), "{lines}");
        assert!(lines.contains("t día/semana/mes") && lines.contains("d volver"), "{lines}");
        press(&mut tui, 't');
        press(&mut tui, 'm');
        let lines = screen(&mut tui, 120, 34).join("\n");
        assert!(lines.contains("Tablero · últimas 12 semanas"), "{lines}");
        assert!(lines.contains("Por semana · tokens sin caché leída"), "{lines}");
        // En una terminal chica se queda con lo que cabe, sin romperse.
        for (width, height) in [(60u16, 14u16), (80, 20), (200, 50)] {
            assert!(screen(&mut tui, width, height).iter().any(|l| l.contains("Tablero")));
        }
        // De ahí se pasa a la tabla de uso y se vuelve.
        press(&mut tui, 'u');
        assert!(matches!(tui.mode, Mode::Usage));
        press(&mut tui, 'd');
        assert!(matches!(tui.mode, Mode::Dash));
        press(&mut tui, 'd');
        assert!(matches!(tui.mode, Mode::Normal));
    }

    fn tree(mb: u64, procs: usize) -> TreeMem {
        TreeMem { bytes: mb * 1024 * 1024, procs, top: Vec::new() }
    }

    #[test]
    fn the_strip_has_one_line_per_agent_with_memory_or_limits() {
        let rows = [
            session("codex", "a", true),
            session("codex", "b", true),
            session("claude", "c", false),
        ];
        let mut memory = Memory::default();
        memory.sessions.insert("codex:a".into(), tree(60, 1));
        memory.sessions.insert("codex:b".into(), tree(40, 2));
        // Una medición vieja de una sesión que ya se cerró no cuenta.
        memory.sessions.insert("claude:c".into(), tree(500, 9));
        memory.background.insert("codex".into(), tree(390, 3));
        let limits = [
            Limits::new("claude", vec![LimitWindow::five_hours(30.0, None)], 0).unwrap(),
            Limits::new("codex", vec![LimitWindow::week(74.0, None)], 0).unwrap(),
        ];
        let summaries = agent_summaries(&memory, &rows, &limits);
        let names: Vec<&str> = summaries.iter().map(|s| s.agent.as_str()).collect();
        assert_eq!(names, ["claude", "codex"]);
        // Claude no tiene nada abierto: solo sus cupos.
        assert!(summaries[0].mem.is_none() && summaries[0].limits.is_some());
        let codex = summaries[1].mem.as_ref().unwrap();
        assert_eq!((codex.sessions, codex.procs), (2, 6));
        assert_eq!(codex.bytes(), 490 * 1024 * 1024);

        let text = |width| {
            let line = agent_line(&Theme::new(None), &summaries[1], 0, width);
            line.spans.iter().map(|s| s.content.as_ref()).collect::<String>()
        };
        assert!(
            text(160).starts_with(" codex     490M  2 sesiones · 390M de fondo"),
            "{}",
            text(160)
        );
        assert!(text(160).contains("semana ━"));
        // En una terminal angosta queda el total y los cupos.
        assert!(text(90).starts_with(" codex     490M   semana ━"), "{:?}", text(90));
        // Y en una muy angosta los cupos van sin barra, pero enteros.
        assert_eq!(text(40).trim_end(), " codex     490M   sem  26%");
        for width in [40, 64, 90, 132, 160, 220] {
            assert!(text(width).trim_end().chars().count() <= width, "{width}: {:?}", text(width));
        }
    }
}
