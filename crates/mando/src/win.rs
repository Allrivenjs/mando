//! La ventana única: la barra de sesiones a la izquierda y, a su derecha, el
//! chat de la sesión elegida, embebido. Todo en una sola pantalla que es de
//! mando, así que puede dibujar encima, repartir las teclas y escribirle al
//! agente sin pedirle nada a otra terminal.
//!
//! Los programas no corren aquí dentro: cada uno tiene su guardián
//! (`mando hold`). Esta ventana solo los mira; cerrarla no los cierra, y al
//! volver a abrirla se reconecta con lo que siga corriendo.

use crate::app::{App, Row, project_name};
use crate::pick;
use crate::side::{Side, Want};
use anyhow::{Result, bail};
use mando_core::host::{OpenRequest, WindowRef};
use mando_core::shell;
use mando_core::util::{home, now_ms, rel_short, truncate};
use mando_hosts::panes::{PaneHost, UiState};
use mando_term::hold::{self, Link, PANE_ID};
use mando_term::screen::{Colors, Select};
use mando_term::{TermMode, keys, view};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{SetTitle, supports_keyboard_enhancement};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Cada cuánto se mira si hay algo nuevo que dibujar mientras hay movimiento.
const FAST: Duration = Duration::from_millis(8);
/// Y cuando lleva un rato quieta.
const SLOW: Duration = Duration::from_millis(50);
/// Cuánto sin cambios para darla por quieta.
const CALM_AFTER: Duration = Duration::from_secs(1);
/// Cada cuánto se mira si hay paneles nuevos o alguno terminó.
const SCAN_EVERY: Duration = Duration::from_millis(400);
/// Renglones que mueve la rueda.
const WHEEL: i32 = 3;
/// Lo mínimo que se le deja a la barra y al chat al mover el borde.
const SIDE_MIN: u16 = 16;
const CHAT_MIN: u16 = 40;
/// Con menos columnas que estas, la barra y el chat se turnan la pantalla.
const NARROW: u16 = 70;
/// Dos pulsaciones más cerca que esto son un doble clic.
const DOUBLE_CLICK: Duration = Duration::from_millis(350);
/// Cuánto dura un aviso en la franja del chat.
const NOTE_FOR: Duration = Duration::from_secs(3);
/// Lo más que se manda al portapapeles de una vez.
const COPY_MAX: usize = 256 * 1024;
/// Las teclas que son de mando y no llegan al programa.
const TO_SIDE: KeyCode = KeyCode::F(2);
const PALETTE: KeyCode = KeyCode::F(1);
/// Con dos sesiones a la vista, pasa el teclado a la otra.
const TO_OTHER: KeyCode = KeyCode::F(3);
/// La tecla de mando si la configuración no dice otra: abre los atajos
/// desde cualquier parte, también en un teclado sin fila de funciones.
const LEADER: Chord = Chord { code: KeyCode::Char(' '), mods: KeyModifiers::CONTROL };
/// El ancho de cada columna de los atajos: los comandos, y las teclas de la
/// barra y del chat.
const KEYS_LEFT: u16 = 60;
const KEYS_RIGHT: u16 = 56;

/// Una tecla con sus modificadores, como se escribe en la configuración.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chord {
    code: KeyCode,
    mods: KeyModifiers,
}

impl Chord {
    const HELD: KeyModifiers =
        KeyModifiers::CONTROL.union(KeyModifiers::ALT).union(KeyModifiers::SHIFT);

    /// `ctrl+space`, `ctrl+b`, `alt+m`, `f12`. Una letra sola no vale: se
    /// comería lo que se escribe.
    fn parse(text: &str) -> Option<Chord> {
        let mut mods = KeyModifiers::NONE;
        let mut code = None;
        for part in text.split('+') {
            match part.trim().to_lowercase().as_str() {
                "ctrl" | "control" => mods |= KeyModifiers::CONTROL,
                "alt" => mods |= KeyModifiers::ALT,
                "shift" | "mayús" | "mayus" => mods |= KeyModifiers::SHIFT,
                "space" | "espacio" => code = Some(KeyCode::Char(' ')),
                "tab" => code = Some(KeyCode::Tab),
                name => {
                    let mut chars = name.chars();
                    code = match (chars.next(), chars.as_str()) {
                        (Some(c), "") => Some(KeyCode::Char(c)),
                        (Some('f'), number) => {
                            let number: u8 = number.parse().ok()?;
                            (1..=12).contains(&number).then_some(KeyCode::F(number))
                        }
                        _ => None,
                    };
                    code?;
                }
            }
        }
        let code = code?;
        let typed = (mods - KeyModifiers::SHIFT).is_empty() && !matches!(code, KeyCode::F(_));
        (!typed).then_some(Chord { code, mods })
    }

    fn matches(&self, key: &KeyEvent) -> bool {
        let same = match (self.code, key.code) {
            (KeyCode::Char(mine), KeyCode::Char(theirs)) => mine == theirs.to_ascii_lowercase(),
            (mine, theirs) => mine == theirs,
        };
        same && key.modifiers & Chord::HELD == self.mods
    }

    /// Cómo se le nombra a la persona: «ctrl+espacio».
    fn label(&self) -> String {
        let names = [
            (KeyModifiers::CONTROL, "ctrl+"),
            (KeyModifiers::ALT, "alt+"),
            (KeyModifiers::SHIFT, "mayús+"),
        ];
        let mut text: String = names
            .iter()
            .filter(|(held, _)| self.mods.contains(*held))
            .map(|(_, name)| *name)
            .collect();
        match self.code {
            KeyCode::Char(' ') => text.push_str("espacio"),
            KeyCode::Char(c) => text.push(c),
            KeyCode::F(number) => text.push_str(&format!("F{number}")),
            KeyCode::Tab => text.push_str("tab"),
            _ => text.push('?'),
        }
        text
    }
}

/// Cerrar la sesión sin pasar por la lista de atajos.
const CLOSE: Chord = Chord { code: KeyCode::Char('x'), mods: KeyModifiers::ALT };

/// Cambiar de sesión sin pasar por la barra: alt con una flecha (la de al
/// lado, en el orden de la barra) o con su número.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switch {
    Step(isize),
    Number(usize),
}

fn switch_of(key: &KeyEvent) -> Option<Switch> {
    if key.modifiers & Chord::HELD != KeyModifiers::ALT {
        return None;
    }
    match key.code {
        KeyCode::Up => Some(Switch::Step(-1)),
        KeyCode::Down => Some(Switch::Step(1)),
        KeyCode::Char(c @ '1'..='9') => Some(Switch::Number(c as usize - '0' as usize)),
        _ => None,
    }
}
/// Los renglones que necesita cada mitad si van una sobre otra.
const HALF_ROWS: u16 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Side,
    Chat,
}

/// Dónde queda cada cosa en la pantalla.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Areas {
    side: Rect,
    /// Columna del borde entre la barra y el chat.
    divider: Option<u16>,
    /// Todo el lado del chat.
    chat: Rect,
    /// La franja de arriba del chat y el chat: con dos sesiones a la vista,
    /// los de la que tiene el teclado.
    bar: Rect,
    pane: Rect,
    /// La franja y el chat de la otra sesión a la vista.
    other: Option<(Rect, Rect)>,
    /// Columna del borde entre las dos, si van lado a lado.
    seam: Option<u16>,
    /// El tamaño para los programas que ahora no se ven.
    rest: Rect,
    show_side: bool,
    show_chat: bool,
}

impl Areas {
    /// `split` pide dos sesiones a la vista, y dice si el teclado está en la
    /// primera mitad.
    fn of(area: Rect, side_width: u16, focus: Focus, split: Option<bool>) -> Areas {
        let narrow = area.width < NARROW;
        let side_width = if narrow { 0 } else { side_width.clamp(SIDE_MIN, widest(area.width)) };
        let left = if narrow { 0 } else { side_width + 1 };
        let chat = Rect { x: area.x + left, width: area.width.saturating_sub(left), ..area };
        let strip = |half: Rect| {
            let bar = Rect { height: half.height.min(1), ..half };
            let pane = Rect {
                y: half.y + bar.height,
                height: half.height.saturating_sub(bar.height),
                ..half
            };
            (bar, pane)
        };
        let halves = split.and_then(|first| Some((halves_of(chat)?, first)));
        let (mine, other, seam, rest) = match halves {
            Some(((a, b, seam), first)) => {
                let (a, b) = (strip(a), strip(b));
                let (mine, other) = if first { (a, b) } else { (b, a) };
                (mine, Some(other), seam, a.1)
            }
            None => (strip(chat), None, None, strip(chat).1),
        };
        Areas {
            side: if narrow { area } else { Rect { width: side_width, ..area } },
            divider: (!narrow).then_some(area.x + side_width),
            chat,
            bar: mine.0,
            pane: mine.1,
            other,
            seam,
            rest,
            show_side: !narrow || focus == Focus::Side,
            show_chat: !narrow || focus == Focus::Chat,
        }
    }
}

/// Parte el lado del chat en dos: lado a lado si cada mitad queda cómoda de
/// ancho; si no, una sobre otra. Nada si no caben dos.
fn halves_of(chat: Rect) -> Option<(Rect, Rect, Option<u16>)> {
    if chat.width > 2 * CHAT_MIN {
        let left = (chat.width - 1) / 2;
        let seam = chat.x + left;
        let right = Rect { x: seam + 1, width: chat.width - left - 1, ..chat };
        return Some((Rect { width: left, ..chat }, right, Some(seam)));
    }
    if chat.height >= 2 * HALF_ROWS {
        let top = chat.height.div_ceil(2);
        let below = Rect { y: chat.y + top, height: chat.height - top, ..chat };
        return Some((Rect { height: top, ..chat }, below, None));
    }
    None
}

/// Lo más ancha que puede ser la barra en una pantalla de ese ancho.
fn widest(screen: u16) -> u16 {
    screen.saturating_sub(CHAT_MIN + 1).max(SIDE_MIN)
}

/// Un programa embebido que esta ventana mira.
struct Pane {
    window: WindowRef,
    link: Link,
    /// `agente:id` de la sesión que corre, si se abrió como una.
    tag: Option<String>,
    name: String,
    cwd: PathBuf,
}

/// Lo que se hace manteniendo pulsado el botón del ratón.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drag {
    /// Mover el borde entre la barra y el chat.
    Divider,
    /// Seleccionar texto del chat, desde esa celda.
    Select { col: u16, row: u16, started: bool },
    /// El programa pidió el ratón: es suyo.
    Program,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    ToSide,
    Next,
    Prev,
    New,
    Shell,
    Nudge,
    Search,
    CopyAll,
    Split,
    Other,
    Literal,
    Panel,
    Close,
    Quit,
}

/// Un comando: qué hace, su atajo directo si tiene, y su tecla tras la de
/// mando.
type Command = (Action, &'static str, &'static str, char);

/// Los comandos, en el orden en que se listan. Cada cuatro, un grupo:
/// moverse, sesiones, lo que se ve, y el resto.
const ACTIONS: [Command; 14] = [
    (Action::ToSide, "Ir a la barra de sesiones, o volver al chat", "F2", 'b'),
    (Action::Next, "Sesión siguiente", "alt+↓", 'j'),
    (Action::Prev, "Sesión anterior", "alt+↑", 'k'),
    (Action::Other, "Pasar a la otra sesión a la vista", "F3", 'o'),
    (Action::New, "Sesión nueva: elegir la carpeta", "", 'n'),
    (Action::Shell, "Terminal en esta carpeta", "", 't'),
    (Action::Nudge, "Programar «continua» en esta sesión", "", 'c'),
    (Action::Close, "Cerrar esta sesión (se puede reanudar)", "alt+x", 'x'),
    (Action::Split, "Ver dos sesiones a la vez (o volver a una)", "", 'd'),
    (Action::Search, "Buscar en lo escrito", "", '/'),
    (Action::CopyAll, "Copiar todo lo escrito", "", 'y'),
    (Action::Panel, "Panel completo: grupos, consumo y cupos", "", 'p'),
    (Action::Literal, "Pasar la próxima tecla al programa (F1, F2…)", "", 'l'),
    (Action::Quit, "Salir de mando (lo abierto sigue corriendo)", "", 'q'),
];

/// Lo que vale en el chat sin pasar por la tecla de mando.
const CHAT_KEYS: &[(&str, &str)] = &[
    ("rueda", "subir y bajar por lo escrito"),
    ("mayús+RePág", "lo mismo, con el teclado"),
    ("arrastrar", "seleccionar y copiar"),
    ("mayús+arrastrar", "si el programa usa el ratón"),
    ("ctrl+AvPág", "sesión siguiente (RePág: la anterior)"),
    ("el borde", "arrastrarlo ensancha la barra"),
];

/// Lo que se dibuja encima y se queda con las teclas.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Overlay {
    Palette {
        input: String,
        at: usize,
    },
    Search {
        input: String,
    },
    /// Todos los atajos. Si no caben las dos columnas, `page` dice cuál se
    /// ve: los comandos, o las teclas de la barra y del chat.
    Keys {
        page: usize,
    },
    /// Antes de cerrar una que no está quieta: cuál, y cómo se llama.
    ConfirmClose {
        window: WindowRef,
        title: String,
    },
    /// Dónde abrir una sesión nueva: lo escrito y las carpetas que se
    /// ofrecen para eso, con la elegida.
    NewSession {
        /// Con qué agente, si la carpeta elegida no tiene uno propio.
        agent: String,
        /// Se eligió el agente a mano (`ctrl+a`): ya no lo cambia la carpeta.
        fixed: bool,
        /// La carpeta de siempre: la de la sesión desde la que se pidió.
        here: PathBuf,
        folders: Vec<pick::Folder>,
        input: String,
        found: Vec<pick::Entry>,
        at: usize,
    },
}

/// El final de un texto que no cabe: de una ruta, lo que más dice es dónde
/// termina.
fn keep_end(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count + 1 - max.max(1)).collect();
    format!("…{kept}")
}

/// Los comandos que casan con lo escrito, sin distinguir mayúsculas.
fn matching(input: &str) -> Vec<Command> {
    let needle = input.to_lowercase();
    ACTIONS
        .iter()
        .copied()
        .filter(|(_, label, ..)| label.to_lowercase().contains(&needle))
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let group = at(0) << 16 | at(1) << 8 | at(2);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            match i <= chunk.len() {
                true => out.push(char::from(ALPHABET[(group >> shift & 63) as usize])),
                false => out.push('='),
            }
        }
    }
    out
}

/// El final de `text` que cabe en `max` bytes, sin partir un carácter.
fn tail(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

struct Window {
    side: Side,
    host: PaneHost,
    panes: Vec<Pane>,
    active: Option<usize>,
    /// La otra sesión a la vista, si se pidieron dos.
    other: Option<WindowRef>,
    /// Con dos a la vista, si el teclado está en la primera mitad.
    first: bool,
    focus: Focus,
    side_width: u16,
    areas: Areas,
    drag: Option<Drag>,
    /// La última pulsación en el chat: cuándo, dónde y cuántas seguidas.
    clicks: Option<(Instant, u16, u16, u8)>,
    note: Option<(String, Instant)>,
    /// La próxima tecla va al programa aunque sea una de las de mando.
    literal: bool,
    /// La tecla que abre los atajos.
    leader: Chord,
    overlay: Option<Overlay>,
    /// Al terminar lo que se está escribiendo en la barra, volver al chat.
    back_to_chat: bool,
    /// Las que se mandaron cerrar y aún no terminan, con su sesión.
    closing: Vec<(WindowRef, String, String)>,
    colors: Colors,
    /// La ventana de la terminal de fuera donde corre esta.
    outer: Option<WindowRef>,
    last_scan: Instant,
    last_change: Instant,
    /// Lo último que se dejó dicho a los demás procesos, y el título puesto.
    said: UiState,
    title: String,
    quit: bool,
}

impl Window {
    fn new(mut side: Side, host: PaneHost, colors: Colors, outer: Option<WindowRef>) -> Window {
        let side_width = side.app().side_width();
        let asked = side.app().cfg.terminal.leader.clone();
        let leader = Chord::parse(&asked);
        side.set_leader(leader.unwrap_or(LEADER).label());
        // Una tecla que no se entiende no deja la ventana sin atajos.
        let note = leader.is_none().then(|| {
            let text =
                format!("no entiendo la tecla «{asked}»: los atajos van con {}", LEADER.label());
            (text, Instant::now())
        });
        Window {
            side,
            host,
            panes: Vec::new(),
            active: None,
            other: None,
            first: true,
            focus: Focus::Side,
            side_width,
            areas: Areas::default(),
            drag: None,
            clicks: None,
            note,
            literal: false,
            leader: leader.unwrap_or(LEADER),
            overlay: None,
            back_to_chat: false,
            closing: Vec::new(),
            colors,
            outer,
            last_scan: Instant::now(),
            last_change: Instant::now(),
            said: UiState::default(),
            title: String::new(),
            quit: false,
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.note = Some((text.into(), Instant::now()));
    }

    fn pane(&self) -> Option<&Pane> {
        self.panes.get(self.active?)
    }

    fn pane_mut(&mut self) -> Option<&mut Pane> {
        self.panes.get_mut(self.active?)
    }

    /// La esquina del chat: de ahí se cuentan las posiciones del ratón.
    fn origin(&self) -> (u16, u16) {
        (self.areas.pane.x, self.areas.pane.y)
    }

    /// La otra sesión a la vista y dónde se dibuja.
    fn other_pane(&self) -> Option<(&Pane, Rect, Rect)> {
        let (window, (bar, area)) = self.other.zip(self.areas.other)?;
        let pane = self.panes.iter().find(|pane| pane.window == window)?;
        Some((pane, bar, area))
    }

    /// La sesión que corre en el panel que se muestra.
    fn active_row(&self) -> Option<&Row> {
        self.row_in(self.pane()?)
    }

    fn row_in(&self, pane: &Pane) -> Option<&Row> {
        self.side.row_of(pane.window, pane.tag.as_deref())
    }

    /// Carpeta y agente de lo que se muestra, para abrir algo al lado.
    fn place(&self) -> (PathBuf, String) {
        let default = self.side.app().cfg.default_agent.clone();
        match (self.active_row().or_else(|| self.side.selected()), self.pane()) {
            (Some(row), _) => (row.meta.cwd.clone(), row.meta.agent.clone()),
            (None, Some(pane)) if pane.cwd.is_dir() => (pane.cwd.clone(), default),
            _ => (home(), default),
        }
    }

    // ---- paneles -------------------------------------------------------------

    /// Reparte la pantalla. Si el chat cambió de tamaño, se lo dice a todos
    /// los programas: así ninguno se redibuja recién al mostrarlo.
    fn layout(&mut self, area: Rect, resize: bool) {
        let split = self.other.map(|_| self.first);
        self.areas = Areas::of(area, self.side_width, self.focus, split);
        if resize {
            let shown = self.pane().map(|pane| pane.window);
            let other = self.other.zip(self.areas.other).map(|(window, (_, area))| (window, area));
            let (mine, rest) = (self.areas.pane, self.areas.rest);
            for pane in &mut self.panes {
                let area = match other {
                    Some((window, area)) if window == pane.window => area,
                    _ if Some(pane.window) == shown => mine,
                    _ => rest,
                };
                let _ = pane.link.resize(area.width, area.height);
            }
        }
    }

    /// Se conecta con los guardianes nuevos y suelta los que terminaron.
    /// Devuelve si cambió algo.
    fn scan(&mut self) -> bool {
        self.last_scan = Instant::now();
        let shown = self.pane().map(|pane| pane.window);
        let before = (self.panes.len(), self.active);
        self.panes.retain(|pane| !pane.link.closed());
        // Ya terminadas: antes, otra lectura las volvería a dar por abiertas.
        let panes = &self.panes;
        let ended = |(window, ..): &mut (WindowRef, String, String)| {
            !panes.iter().any(|pane| pane.window == *window)
        };
        let ended: Vec<_> = self.closing.extract_if(.., ended).collect();
        for (_, agent, id) in &ended {
            let _ = self.side.app().store.closed_on_purpose(agent, id);
        }
        if !ended.is_empty() {
            self.side.touch();
        }
        let (cols, rows) = (self.areas.pane.width, self.areas.pane.height);
        for (pid, socket) in self.host.sockets() {
            if self.panes.iter().any(|pane| pane.window.host_pid == pid) {
                continue;
            }
            let Ok(info) = hold::info(&socket) else {
                self.host.forget_if_gone(pid, &socket);
                continue;
            };
            let Ok(link) = Link::attach(&socket, cols, rows, self.colors) else { continue };
            self.panes.push(Pane {
                window: WindowRef { host_pid: pid, window_id: PANE_ID },
                link,
                tag: info.tag,
                name: info.name,
                cwd: info.cwd,
            });
        }
        // El que se mostraba pudo cambiar de puesto, o haber terminado: en
        // ese caso se muestra el que quedó en su lugar.
        let last = self.panes.len().checked_sub(1);
        self.active = shown
            .and_then(|window| self.panes.iter().position(|pane| pane.window == window))
            .or_else(|| last.map(|last| before.1.unwrap_or(0).min(last)));
        if self.active.is_none() {
            self.focus = Focus::Side;
        }
        // La otra a la vista pudo terminar, o quedar como la única.
        let shown = self.pane().map(|pane| pane.window);
        let gone = |other| Some(other) == shown || !self.panes.iter().any(|p| p.window == other);
        let split = self.other;
        if self.other.is_some_and(gone) {
            self.other = None;
            self.first = true;
        }
        self.side.set_panes(self.panes.iter().map(|pane| pane.window).collect());
        self.sync_partner();
        before != (self.panes.len(), self.active) || split != self.other
    }

    /// La barra marca la sesión del panel que se muestra.
    fn sync_partner(&mut self) {
        let window = self.pane().map(|pane| pane.window);
        self.side.set_partner(window);
    }

    /// Si alguien pidió mostrar un panel (al abrir o elegir una sesión, aquí
    /// o desde otro proceso), lo muestra.
    fn wanted(&mut self) -> bool {
        let Some(window) = self.host.take_want() else { return false };
        if !self.panes.iter().any(|pane| pane.window == window) {
            self.scan();
        }
        if let Some(index) = self.panes.iter().position(|pane| pane.window == window) {
            self.show(index);
        }
        true
    }

    /// Le avisa al programa que se muestra que ganó o perdió el foco, si
    /// pidió enterarse.
    fn tell_focus(&mut self, gained: bool) {
        let event = if gained { Event::FocusGained } else { Event::FocusLost };
        let origin = self.origin();
        if let Some(pane) = self.pane_mut() {
            let mode = pane.link.screen().mode();
            let _ = pane.link.tell(&keys::encode(&event, mode, origin));
        }
    }

    fn show(&mut self, index: usize) {
        match self.focus {
            Focus::Chat => self.tell_focus(false),
            Focus::Side => self.side.on_blur(),
        }
        // Si ya está a la vista en la otra mitad, el teclado pasa allá y
        // cada una se queda donde estaba.
        let window = self.panes.get(index).map(|pane| pane.window);
        if window.is_some() && window == self.other {
            self.other = self.pane().map(|pane| pane.window);
            self.first = !self.first;
        }
        self.active = Some(index);
        self.focus = Focus::Chat;
        self.tell_focus(true);
        self.sync_partner();
    }

    fn set_focus(&mut self, focus: Focus) {
        let focus = if self.active.is_none() { Focus::Side } else { focus };
        if focus == self.focus {
            return;
        }
        match focus {
            Focus::Side => self.tell_focus(false),
            Focus::Chat => self.side.on_blur(),
        }
        self.focus = focus;
        if focus == Focus::Chat {
            self.tell_focus(true);
        }
    }

    /// Los paneles en el orden en que la barra lista sus sesiones; después,
    /// los que no son una sesión (una terminal suelta), como se abrieron.
    /// De aquí salen el número de cada uno y cuál es el de al lado.
    fn order(&self) -> Vec<usize> {
        let at = |window: &WindowRef| self.panes.iter().position(|pane| pane.window == *window);
        let mut order: Vec<usize> = self.side.order().iter().filter_map(at).collect();
        let rest: Vec<usize> = (0..self.panes.len()).filter(|i| !order.contains(i)).collect();
        order.extend(rest);
        order
    }

    /// El número de ese panel, contando desde uno.
    fn number_of(&self, index: usize) -> usize {
        self.order().iter().position(|at| *at == index).unwrap_or(index) + 1
    }

    /// El panel siguiente o el anterior, en redondo. El que ya está a la
    /// vista en la otra mitad se salta.
    fn cycle(&mut self, step: isize) {
        let order = self.order();
        let Some(active) = self.active else {
            return self.say("no hay nada abierto todavía");
        };
        let Some(from) = order.iter().position(|at| *at == active) else { return };
        let count = order.len() as isize;
        let mut next = from as isize;
        for _ in 0..count {
            next = (next + step).rem_euclid(count);
            let window = order.get(next as usize).and_then(|at| self.panes.get(*at));
            if window.map(|pane| pane.window) != self.other {
                break;
            }
        }
        match order.get(next as usize) {
            Some(index) if *index != active => self.show(*index),
            _ => self.say("es la única sesión abierta en esta ventana"),
        }
    }

    /// El panel con ese número.
    fn jump(&mut self, number: usize) {
        let index = number.checked_sub(1).and_then(|at| self.order().get(at).copied());
        match index {
            Some(index) => self.show(index),
            None => self.say(format!("no hay sesión {number}: van {}", self.panes.len())),
        }
    }

    /// Pasa el teclado a la otra sesión a la vista.
    fn focus_other(&mut self) {
        let index = self.other.and_then(|other| self.panes.iter().position(|p| p.window == other));
        match index {
            Some(index) => self.show(index),
            None => self.say("hay una sola sesión a la vista: F1 y «dos sesiones»"),
        }
    }

    /// Pone otra sesión a la vista junto a la que se muestra, o la quita.
    fn toggle_split(&mut self) {
        if self.other.take().is_some() {
            self.first = true;
            return;
        }
        let Some(active) = self.active else {
            return self.say("no hay nada abierto todavía");
        };
        if self.panes.len() < 2 {
            return self.say("hace falta otra sesión abierta en esta ventana");
        }
        if halves_of(self.areas.chat).is_none() {
            return self.say("no caben dos en esta pantalla: agrándala");
        }
        let next = (active + 1) % self.panes.len();
        self.other = self.panes.get(next).map(|pane| pane.window);
        self.first = true;
    }

    /// Lo que cambió en las pantallas desde la última vuelta. Devuelve si
    /// hay que dibujar.
    fn pump(&mut self) -> bool {
        let mut changed = false;
        let (mut bell, mut copied) = (false, Vec::new());
        for (index, pane) in self.panes.iter().enumerate() {
            let shown = Some(index) == self.active || Some(pane.window) == self.other;
            let fresh = pane.link.take_changed();
            if !fresh && !shown {
                continue;
            }
            let mut screen = pane.link.screen();
            changed |= shown && (fresh | screen.tick());
            bell |= screen.take_bell();
            copied.extend(screen.take_copied());
        }
        if bell {
            let _ = execute!(std::io::stdout(), Print("\x07"));
        }
        // Lo que un programa mandó copiar llega al portapapeles de verdad.
        for text in copied {
            self.to_clipboard(&text);
        }
        if self.pane().is_some_and(|pane| pane.link.closed()) {
            changed |= self.scan();
        }
        if self.note.as_ref().is_some_and(|(_, at)| at.elapsed() >= NOTE_FOR) {
            self.note = None;
            changed = true;
        }
        if changed {
            self.last_change = Instant::now();
        }
        changed
    }

    fn to_clipboard(&self, text: &str) {
        let sequence = format!("\x1b]52;c;{}\x07", base64(tail(text, COPY_MAX).as_bytes()));
        let _ = execute!(std::io::stdout(), Print(sequence));
    }

    fn copy(&mut self, text: &str) {
        let kept = tail(text, COPY_MAX);
        self.to_clipboard(kept);
        let count = kept.chars().count();
        self.say(match kept.len() < text.len() {
            true => format!("copiado lo último: {count} caracteres"),
            false => format!("copiado: {count} caracteres"),
        });
    }

    /// Deja dicho a los demás procesos qué muestra esta ventana, y pone el
    /// título de la de fuera.
    fn publish(&mut self) {
        let state = UiState {
            pid: std::process::id(),
            outer: self.outer,
            size: Some((self.areas.pane.width, self.areas.pane.height)),
            shown: self.pane().map(|pane| pane.window.host_pid),
        };
        if state != self.said && self.host.set_ui(&state).is_ok() {
            self.said = state;
        }
        let title = match self.pane() {
            Some(_) => format!("{} · mando", self.headline().0),
            None => crate::app::app_title(),
        };
        if title != self.title {
            let _ = execute!(std::io::stdout(), SetTitle(&title));
            self.title = title;
        }
    }

    /// Al cerrar: lo dicho queda para la próxima ventana (qué se mostraba y
    /// de qué tamaño), ya sin dueña.
    fn leave(&self) {
        let _ = self.host.set_ui(&UiState { pid: 0, outer: None, ..self.said });
    }

    /// Cómo se llama lo que se muestra y en qué estado está su sesión.
    fn headline(&self) -> (String, Option<String>) {
        self.pane().map_or((String::new(), None), |pane| self.headline_of(pane))
    }

    fn headline_of(&self, pane: &Pane) -> (String, Option<String>) {
        match self.row_in(pane) {
            Some(row) => (
                format!("{} · {}", row.project(), row.meta.title),
                row.live.as_ref().map(|live| live.status.clone()),
            ),
            None => {
                // Un programa que al salir deja el título vacío no deja el
                // renglón en blanco: vuelve el nombre del panel.
                let title = pane.link.screen().title().map(str::to_string);
                let title = title.filter(|title| !title.trim().is_empty());
                (title.unwrap_or_else(|| pane.name.clone()), None)
            }
        }
    }

    // ---- acciones --------------------------------------------------------------

    fn act(&mut self, action: Action, terminal: &mut DefaultTerminal) -> Result<()> {
        match action {
            Action::ToSide => {
                self.set_focus(if self.focus == Focus::Chat { Focus::Side } else { Focus::Chat });
            }
            Action::Next => self.cycle(1),
            Action::Prev => self.cycle(-1),
            Action::New => {
                let place = self.place();
                self.ask_where(place);
            }
            Action::Shell => {
                let (cwd, _) = self.place();
                let shell = shell::pick(&self.side.app().cfg.terminal.shell);
                let req = OpenRequest {
                    argv: shell::interactive(&shell),
                    title: format!("{} · terminal", project_name(&cwd)),
                    group: self.side.app().resolver.resolve(&cwd),
                    cwd,
                    tag: None,
                    placement: Default::default(),
                    keep_focus: false,
                    env: Vec::new(),
                };
                if let Err(e) = self.side.app().host.open(&req) {
                    self.say(format!("{e:#}"));
                }
                self.after_open();
            }
            Action::Nudge => match self.active_row().map(|row| row.meta.tag()) {
                Some(tag) => {
                    self.side.ask_nudge_for(&tag);
                    self.set_focus(Focus::Side);
                    self.back_to_chat = true;
                }
                None => self.say("lo que se muestra no es una sesión de agente"),
            },
            Action::Search => match self.pane() {
                Some(_) => self.overlay = Some(Overlay::Search { input: String::new() }),
                None => self.say("no hay nada abierto donde buscar"),
            },
            Action::CopyAll => {
                if let Some(text) = self.pane().map(|pane| pane.link.screen().full_text()) {
                    self.copy(text.trim_end());
                }
            }
            Action::Split => self.toggle_split(),
            Action::Other => self.focus_other(),
            Action::Literal => {
                if self.pane().is_some() {
                    self.set_focus(Focus::Chat);
                    self.literal = true;
                }
            }
            Action::Panel => self.panel(terminal)?,
            Action::Close => self.close(),
            Action::Quit => self.quit = true,
        }
        Ok(())
    }

    /// Cierra la sesión que se muestra o, con el teclado en la barra, la que
    /// está bajo el cursor. Pregunta si no consta que esté quieta.
    fn close(&mut self) {
        let window = match self.focus {
            Focus::Chat => self.pane().map(|pane| pane.window),
            Focus::Side => match self.side.selected().map(|row| row.live.as_ref()) {
                Some(Some(live)) => live.window,
                Some(None) => return self.say("esa sesión no está abierta"),
                None => return,
            },
        };
        let Some(pane) = self.panes.iter().find(|pane| Some(pane.window) == window) else {
            return self.say("esa sesión está en otra terminal: ciérrala allá");
        };
        let window = pane.window;
        // La etiqueta sola no basta: dice con qué se abrió, no lo que corre.
        let row = self.row_in(pane);
        let row = row.filter(|r| r.live.as_ref().is_some_and(|l| l.window == Some(window)));
        let title = row.map_or_else(|| pane.name.clone(), |row| row.meta.title.clone());
        match row.is_some_and(|row| self.side.app().at_rest(row)) {
            true => self.kill(window, &title),
            false => self.overlay = Some(Overlay::ConfirmClose { window, title }),
        }
    }

    fn kill(&mut self, window: WindowRef, title: &str) {
        let live = |row: &&Row| row.live.as_ref().is_some_and(|l| l.window == Some(window));
        let session = self.side.rows().iter().find(live);
        let session = session.map(|row| (window, row.meta.agent.clone(), row.meta.id.clone()));
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.window == window) {
            pane.link.kill();
            self.closing.extend(session);
            self.say(format!("cerrada: {}", truncate(title, 40)));
        }
    }

    /// Tras pedir que se abra algo: se conecta y lo muestra sin esperar a la
    /// próxima vuelta.
    fn after_open(&mut self) {
        self.scan();
        self.wanted();
        self.side.touch();
    }

    /// Pregunta en qué carpeta abrir una sesión nueva de ese agente. La
    /// primera que se ofrece es la de siempre: con ↵ se abre ahí.
    fn ask_where(&mut self, (here, agent): (PathBuf, String)) {
        let folders = pick::folders(self.side.rows());
        let found = pick::entries(&folders, &here, "", &home());
        self.overlay = Some(Overlay::NewSession {
            agent,
            fixed: false,
            here,
            folders,
            input: String::new(),
            found,
            at: 0,
        });
    }

    /// Con qué agente se abriría la sesión en esa carpeta: el que tenga
    /// asignado, salvo que ya se haya elegido uno a mano.
    fn agent_in(&self, agent: &str, fixed: bool, entry: Option<&pick::Entry>) -> String {
        entry
            .filter(|_| !fixed)
            .and_then(|entry| self.side.app().folder_agent(&entry.path))
            .unwrap_or_else(|| agent.to_string())
    }

    /// Lo pegado mientras se pregunta la carpeta va a lo escrito.
    fn paste_where(&mut self, text: &str) {
        if let Some(Overlay::NewSession { here, folders, input, found, at, .. }) = &mut self.overlay
        {
            input.extend(text.chars().filter(|c| !c.is_control()));
            *found = pick::entries(folders, here, input, &home());
            *at = 0;
        }
    }

    /// El panel completo, sobre toda la pantalla, hasta que se salga de él o
    /// se abra una sesión desde ahí.
    fn panel(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let wants = PaneHost::new();
        let result = App::load_embedded()
            .and_then(|app| crate::tui::run_in(app, terminal, &|| wants.has_want()));
        if let Err(e) = result {
            self.say(format!("{e:#}"));
        }
        terminal.clear()?;
        self.after_open();
        Ok(())
    }

    /// Lo que la barra pidió con la última tecla o pulsación.
    fn after_side(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        for want in self.side.take_wants() {
            match want {
                Want::Chat => self.set_focus(Focus::Chat),
                Want::Panel => self.panel(terminal)?,
                Want::Keys => self.overlay = Some(Overlay::Keys { page: 1 }),
                Want::Close => self.close(),
                // Desde la barra, la carpeta de siempre es la de la sesión
                // bajo el cursor.
                Want::New => {
                    let selected = self.side.selected();
                    let place = selected.map(|row| (row.meta.cwd.clone(), row.meta.agent.clone()));
                    let place = place.unwrap_or_else(|| self.place());
                    self.ask_where(place);
                }
            }
        }
        if self.host.has_want() {
            self.after_open();
        }
        if self.back_to_chat && !self.side.typing() {
            self.back_to_chat = false;
            self.set_focus(Focus::Chat);
        }
        Ok(())
    }

    // ---- teclado y ratón -------------------------------------------------------

    fn on_event(&mut self, event: Event, terminal: &mut DefaultTerminal) -> Result<()> {
        match &event {
            Event::Key(key) => self.on_key(*key, &event, terminal)?,
            Event::Paste(text) if matches!(self.overlay, Some(Overlay::NewSession { .. })) => {
                self.paste_where(text);
            }
            Event::Paste(text) => match self.focus {
                Focus::Chat => self.forward(&event),
                Focus::Side if self.side.typing() => {
                    for c in text.chars().filter(|c| !c.is_control()) {
                        self.side.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                    }
                }
                Focus::Side => {}
            },
            Event::Mouse(mouse) => self.on_mouse(*mouse, &event, terminal)?,
            Event::Resize(cols, rows) => self.layout(Rect::new(0, 0, *cols, *rows), true),
            Event::FocusGained | Event::FocusLost => match self.focus {
                Focus::Chat => self.tell_focus(matches!(event, Event::FocusGained)),
                Focus::Side if matches!(event, Event::FocusLost) => self.side.on_blur(),
                Focus::Side => {}
            },
        }
        Ok(())
    }

    /// Le pasa al programa que se muestra una tecla, un pegado o el ratón.
    fn forward(&mut self, event: &Event) {
        let origin = self.origin();
        if let Some(pane) = self.pane_mut()
            && pane.link.input(event, origin).is_err()
        {
            self.say("se perdió la conexión con ese panel");
        }
    }

    fn on_key(
        &mut self,
        key: KeyEvent,
        event: &Event,
        terminal: &mut DefaultTerminal,
    ) -> Result<()> {
        let pressed = key.kind != KeyEventKind::Release;
        if pressed && self.overlay.is_some() {
            return self.on_overlay_key(key, terminal);
        }
        if pressed && self.literal {
            // Una tecla que mando se quedaría, esta vez para el programa.
            self.literal = false;
            if self.focus == Focus::Chat && self.active.is_some() {
                self.forward(event);
            }
            return Ok(());
        }
        // Las de mando valen en el chat y en la barra por igual.
        let switch = switch_of(&key);
        if self.leader.matches(&key) || switch.is_some() {
            match switch {
                _ if !pressed => {}
                Some(Switch::Step(step)) => self.cycle(step),
                Some(Switch::Number(number)) => self.jump(number),
                None => {
                    let page = usize::from(self.focus == Focus::Side);
                    self.overlay = Some(Overlay::Keys { page });
                }
            }
            return Ok(());
        }
        if CLOSE.matches(&key) {
            // Dejarla pulsada no cierra una detrás de otra.
            if key.kind == KeyEventKind::Press {
                self.close();
            }
            return Ok(());
        }
        if pressed && key.code == PALETTE {
            self.overlay = Some(Overlay::Palette { input: String::new(), at: 0 });
            return Ok(());
        }
        if pressed && key.code == TO_SIDE {
            self.set_focus(if self.focus == Focus::Chat { Focus::Side } else { Focus::Chat });
            return Ok(());
        }
        if self.focus == Focus::Side || self.active.is_none() {
            if pressed {
                if self.side.on_key(key) {
                    self.quit = true;
                }
                self.after_side(terminal)?;
            }
            return Ok(());
        }
        if pressed {
            let (ctrl, shift) = (
                key.modifiers.contains(KeyModifiers::CONTROL),
                key.modifiers.contains(KeyModifiers::SHIFT),
            );
            match key.code {
                TO_OTHER if self.other.is_some() => {
                    self.focus_other();
                    return Ok(());
                }
                KeyCode::PageDown | KeyCode::PageUp if ctrl => {
                    self.cycle(if key.code == KeyCode::PageDown { 1 } else { -1 });
                    return Ok(());
                }
                KeyCode::PageUp | KeyCode::PageDown if shift && self.scrolls() => {
                    let page = i32::from(self.areas.pane.height.saturating_sub(2).max(1));
                    let lines = if key.code == KeyCode::PageUp { page } else { -page };
                    if let Some(pane) = self.pane() {
                        pane.link.screen().scroll(lines);
                    }
                    return Ok(());
                }
                _ => {}
            }
            // Escribir suelta lo que estuviera seleccionado.
            if let Some(pane) = self.pane() {
                pane.link.screen().clear_selection();
            }
        }
        self.forward(event);
        Ok(())
    }

    /// Si lo que se muestra guarda lo ya escrito (no está a pantalla completa).
    fn scrolls(&self) -> bool {
        self.pane().is_some_and(|pane| !pane.link.screen().mode().contains(TermMode::ALT_SCREEN))
    }

    fn on_overlay_key(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<()> {
        let Some(overlay) = self.overlay.take() else { return Ok(()) };
        // La tecla de mando lleva a los atajos desde cualquier otra lista.
        if self.leader.matches(&key) && !matches!(overlay, Overlay::Keys { .. }) {
            self.overlay = Some(Overlay::Keys { page: 0 });
            return Ok(());
        }
        match overlay {
            Overlay::Palette { mut input, mut at } => {
                let found = matching(&input);
                match key.code {
                    KeyCode::Esc => return Ok(()),
                    KeyCode::Enter => {
                        return match found.get(at) {
                            Some((action, ..)) => self.act(*action, terminal),
                            None => Ok(()),
                        };
                    }
                    KeyCode::Up => at = at.saturating_sub(1),
                    KeyCode::Down => at = (at + 1).min(found.len().saturating_sub(1)),
                    KeyCode::Backspace => {
                        input.pop();
                        at = 0;
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                        at = 0;
                    }
                    _ => {}
                }
                self.overlay = Some(Overlay::Palette { input, at });
            }
            Overlay::Search { mut input } => {
                let back = match key.code {
                    KeyCode::Esc => return Ok(()),
                    KeyCode::Enter | KeyCode::Up => Some(true),
                    KeyCode::Down => Some(false),
                    KeyCode::Backspace => {
                        input.pop();
                        None
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                        None
                    }
                    _ => None,
                };
                if let Some(back) = back
                    && let Some(pane) = self.pane()
                    && !pane.link.screen().find(&input, back)
                {
                    self.say(match back {
                        true => format!("«{input}» no aparece más atrás"),
                        false => format!("«{input}» no aparece más adelante"),
                    });
                }
                self.overlay = Some(Overlay::Search { input });
            }
            Overlay::Keys { page } => {
                if key.code == KeyCode::Esc || self.leader.matches(&key) {
                    return Ok(());
                }
                let action = match key.code {
                    PALETTE | KeyCode::Char(':') => {
                        self.overlay = Some(Overlay::Palette { input: String::new(), at: 0 });
                        return Ok(());
                    }
                    KeyCode::Char('?') | KeyCode::Tab => {
                        self.overlay = Some(Overlay::Keys { page: usize::from(page == 0) });
                        return Ok(());
                    }
                    KeyCode::Char(c @ '1'..='9') => {
                        self.jump(c as usize - '0' as usize);
                        return Ok(());
                    }
                    TO_SIDE => Some(Action::ToSide),
                    TO_OTHER => Some(Action::Other),
                    KeyCode::Down => Some(Action::Next),
                    KeyCode::Up => Some(Action::Prev),
                    KeyCode::Char(c) => {
                        let c = c.to_ascii_lowercase();
                        ACTIONS.iter().find(|(.., key)| *key == c).map(|(action, ..)| *action)
                    }
                    _ => None,
                };
                match action {
                    Some(action) => return self.act(action, terminal),
                    // Una tecla que no es de aquí no quita la lista de la vista.
                    None => self.overlay = Some(Overlay::Keys { page }),
                }
            }
            Overlay::ConfirmClose { window, title } => {
                if matches!(key.code, KeyCode::Char('s' | 'S' | 'y')) {
                    self.kill(window, &title);
                }
            }
            Overlay::NewSession {
                mut agent,
                mut fixed,
                here,
                folders,
                mut input,
                mut found,
                mut at,
            } => {
                let before = input.clone();
                let held = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => return Ok(()),
                    KeyCode::Enter => {
                        if let Some(entry) = found.get(at) {
                            let agent = self.agent_in(&agent, fixed, Some(entry));
                            if let Err(e) = self.side.app().new_session(&entry.path, &agent) {
                                self.say(format!("{e:#}"));
                            }
                            self.after_open();
                            return Ok(());
                        }
                    }
                    // Entra en la carpeta elegida: se ve lo que hay dentro.
                    KeyCode::Tab => {
                        if let Some(entry) = found.get(at) {
                            input = pick::inside(&entry.path, &home());
                        }
                    }
                    KeyCode::Up => at = at.saturating_sub(1),
                    KeyCode::Down => at = (at + 1).min(found.len().saturating_sub(1)),
                    KeyCode::Backspace => {
                        input.pop();
                    }
                    KeyCode::Char('u') if held => input.clear(),
                    // Para otro agente: el siguiente de los instalados.
                    KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        let shown = self.agent_in(&agent, fixed, found.get(at));
                        agent = self.side.app().next_agent(&shown);
                        fixed = true;
                    }
                    KeyCode::Char(c) if !held => input.push(c),
                    _ => {}
                }
                if input != before {
                    found = pick::entries(&folders, &here, &input, &home());
                    at = 0;
                }
                self.overlay =
                    Some(Overlay::NewSession { agent, fixed, here, folders, input, found, at });
            }
        }
        Ok(())
    }

    /// La rueda sobre el chat: al programa si pidió el ratón; como flechas
    /// si está a pantalla completa; si no, mueve lo ya escrito.
    fn wheel(&mut self, event: &Event, lines: i32) {
        let Some(mode) = self.pane().map(|pane| pane.link.screen().mode()) else { return };
        if keys::wants_mouse(mode) {
            return self.forward(event);
        }
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let arrow = if lines > 0 { KeyCode::Up } else { KeyCode::Down };
            for _ in 0..lines.unsigned_abs() {
                self.forward(&keys::press(arrow, KeyModifiers::NONE));
            }
            return;
        }
        if let Some(pane) = self.pane() {
            pane.link.screen().scroll(lines);
        }
    }

    /// La celda del chat bajo el ratón, aunque se haya salido por un borde.
    fn cell(&self, mouse: MouseEvent) -> (u16, u16) {
        let pane = self.areas.pane;
        let last = |from: u16, size: u16| from + size.saturating_sub(1);
        let col = mouse.column.clamp(pane.x, last(pane.x, pane.width)) - pane.x;
        let row = mouse.row.clamp(pane.y, last(pane.y, pane.height)) - pane.y;
        (col, row)
    }

    fn on_mouse(
        &mut self,
        mouse: MouseEvent,
        event: &Event,
        terminal: &mut DefaultTerminal,
    ) -> Result<()> {
        if self.overlay.is_some() {
            return Ok(());
        }
        let at = Position::new(mouse.column, mouse.row);
        let (col, row) = self.cell(mouse);
        // Lo que se venía arrastrando sigue hasta soltar, esté donde esté.
        match (self.drag, mouse.kind) {
            (Some(Drag::Divider), MouseEventKind::Drag(_)) => {
                self.side_width = mouse.column.clamp(SIDE_MIN, widest(terminal.size()?.width));
                return Ok(());
            }
            (Some(Drag::Divider), MouseEventKind::Up(_)) => {
                self.drag = None;
                let _ = self.side.app().set_side_width(self.side_width);
                let screen = terminal.size()?;
                self.layout(Rect::new(0, 0, screen.width, screen.height), true);
                return Ok(());
            }
            (Some(Drag::Select { col: from, row: top, started }), MouseEventKind::Drag(_)) => {
                if let Some(pane) = self.pane() {
                    let mut screen = pane.link.screen();
                    if !started {
                        screen.select(from, top, Select::Cells);
                    }
                    screen.select_to(col, row);
                }
                self.drag = Some(Drag::Select { col: from, row: top, started: true });
                return Ok(());
            }
            (Some(Drag::Select { .. }), MouseEventKind::Up(_)) => {
                self.drag = None;
                if let Some(text) = self.pane().and_then(|pane| pane.link.screen().selected()) {
                    self.copy(&text);
                }
                return Ok(());
            }
            (Some(Drag::Program), MouseEventKind::Up(_)) => {
                self.drag = None;
                self.forward(event);
                return Ok(());
            }
            (Some(Drag::Program), _) => {
                self.forward(event);
                return Ok(());
            }
            _ => {}
        }
        let pressed = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        if pressed && Some(mouse.column) == self.areas.divider {
            self.drag = Some(Drag::Divider);
            return Ok(());
        }
        if self.areas.show_side && self.areas.side.contains(at) {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.set_focus(Focus::Side);
            }
            self.side.on_mouse(mouse);
            return self.after_side(terminal);
        }
        // Sobre la otra sesión a la vista: un clic le pasa el teclado, y la
        // rueda mueve lo que tiene escrito.
        if self.areas.show_chat
            && let Some((pane, bar, area)) = self.other_pane()
            && (bar.contains(at) || area.contains(at))
        {
            let lines = match mouse.kind {
                MouseEventKind::ScrollUp => WHEEL,
                MouseEventKind::ScrollDown => -WHEEL,
                _ => 0,
            };
            let mode = pane.link.screen().mode();
            if lines != 0 && !mode.contains(TermMode::ALT_SCREEN) && !keys::wants_mouse(mode) {
                pane.link.screen().scroll(lines);
            }
            if pressed {
                self.focus_other();
            }
            return Ok(());
        }
        if !(self.areas.show_chat && self.areas.pane.contains(at)) {
            return Ok(());
        }
        let Some(mode) = self.pane().map(|pane| pane.link.screen().mode()) else { return Ok(()) };
        // Con mayúsculas el ratón es de mando aunque el programa lo pida.
        let theirs = keys::wants_mouse(mode) && !mouse.modifiers.contains(KeyModifiers::SHIFT);
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(event, WHEEL),
            MouseEventKind::ScrollDown => self.wheel(event, -WHEEL),
            MouseEventKind::Down(MouseButton::Left) => {
                self.set_focus(Focus::Chat);
                if theirs {
                    self.drag = Some(Drag::Program);
                    self.forward(event);
                    return Ok(());
                }
                let again = self.clicks.filter(|(when, c, r, _)| {
                    when.elapsed() < DOUBLE_CLICK && (*c, *r) == (col, row)
                });
                let count = again.map_or(1, |(_, _, _, count)| count % 3 + 1);
                self.clicks = Some((Instant::now(), col, row, count));
                if let Some(pane) = self.pane() {
                    let mut screen = pane.link.screen();
                    screen.clear_selection();
                    match count {
                        2 => screen.select(col, row, Select::Words),
                        3 => screen.select(col, row, Select::Lines),
                        _ => {}
                    }
                }
                self.drag = Some(Drag::Select { col, row, started: count > 1 });
            }
            _ if theirs => self.forward(event),
            _ => {}
        }
        Ok(())
    }

    // ---- dibujo ------------------------------------------------------------------

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.layout(area, self.drag != Some(Drag::Divider));
        let areas = self.areas;
        self.side.set_focused(self.focus == Focus::Side);
        if areas.show_side {
            self.side.draw_in(frame, areas.side);
        }
        let theme = self.side.theme();
        let (muted, strong, accent) = (theme.muted(), theme.strong(), theme.accent());
        let selected = theme.selected();
        if let Some(x) = areas.divider {
            // El borde se enciende cuando el teclado está en la barra.
            let lit = self.drag == Some(Drag::Divider) || self.focus == Focus::Side;
            let style = if lit { accent } else { muted };
            for y in area.top()..area.bottom() {
                if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                    cell.set_symbol("│").set_style(style);
                }
            }
        }
        if !areas.show_chat {
            return;
        }
        if let Some(x) = areas.seam {
            for y in areas.chat.top()..areas.chat.bottom() {
                if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                    cell.set_symbol("│").set_style(muted);
                }
            }
        }
        if let Some((pane, bar, area)) = self.other_pane() {
            let (title, status) = self.headline_of(pane);
            let dot = status.as_deref().map_or(muted, |status| theme.status(status));
            let number = self.panes.iter().position(|p| p.window == pane.window);
            let hint = match number.map(|index| self.number_of(index)) {
                Some(number @ 1..=9) => format!(" alt+{number} pasar aquí "),
                _ => " F3 pasar aquí ".to_string(),
            };
            let hint = Span::styled(hint, muted);
            let room = usize::from(bar.width).saturating_sub(hint.width() + 4);
            let name = Span::styled(truncate(&title, room), muted);
            let left = Line::from(vec![Span::raw(" "), Span::styled("● ", dot), name]);
            view::render(&pane.link.screen(), area, frame.buffer_mut());
            frame.render_widget(Paragraph::new(left), bar);
            frame.render_widget(Paragraph::new(Line::from(hint).right_aligned()), bar);
        }
        self.draw_bar(frame, areas.bar, muted, strong, accent);
        let chatting = self.focus == Focus::Chat && self.overlay.is_none();
        match self.pane() {
            Some(pane) => {
                let screen = pane.link.screen();
                let cursor = view::render(&screen, areas.pane, frame.buffer_mut());
                if let Some(cursor) = cursor.filter(|_| chatting) {
                    frame.set_cursor_position(cursor);
                }
            }
            None => {
                let leader = self.leader.label();
                let lines = vec![
                    Line::raw(""),
                    Line::styled("  Nada abierto en esta ventana todavía.", strong),
                    Line::raw(""),
                    Line::styled("  ↵   abre o reanuda la sesión marcada en la barra", muted),
                    Line::styled("  n   sesión nueva", muted),
                    Line::styled("  t   ver también las sesiones recientes", muted),
                    Line::styled(format!("  {leader}   todos los atajos"), muted),
                ];
                frame.render_widget(Paragraph::new(lines), areas.pane);
            }
        }
        match &self.overlay {
            Some(Overlay::Palette { input, at }) => {
                self.draw_palette(frame, area, input, *at, muted, accent, selected);
            }
            Some(Overlay::Keys { page }) => self.draw_keys(frame, area, *page),
            Some(Overlay::NewSession { agent, fixed, input, found, at, .. }) => {
                let agent = &self.agent_in(agent, *fixed, found.get(*at));
                self.draw_where(frame, area, agent, input, found, *at, muted, accent, selected);
            }
            Some(Overlay::ConfirmClose { title, .. }) => {
                let title = truncate(title, 40);
                let text =
                    format!(" ¿Cerrar «{title}»? Termina lo que corre ahí.  s sí · otra tecla no ");
                let width = (text.chars().count() as u16).min(area.width);
                let rect = Rect {
                    x: area.x + (area.width - width) / 2,
                    y: area.y + area.height / 2,
                    width,
                    height: 1.min(area.height),
                };
                frame.render_widget(Clear, rect);
                frame.render_widget(Paragraph::new(text).style(selected), rect);
            }
            _ => {}
        }
    }

    /// La franja de arriba del chat: qué se muestra y qué se puede hacer.
    fn draw_bar(&self, frame: &mut Frame, bar: Rect, muted: Style, strong: Style, accent: Style) {
        let theme = self.side.theme();
        let (title, status) = self.headline();
        let behind = self.pane().map_or(0, |pane| pane.link.screen().history().1);
        let right = match (&self.overlay, &self.note) {
            (Some(Overlay::Search { input }), note) => {
                let hint =
                    note.as_ref().map_or("↵ ↑ anterior · ↓ siguiente · esc", |(text, _)| text);
                Span::styled(format!(" buscar: {input}▏  {hint} "), accent)
            }
            _ if self.literal => Span::styled(" pulsa la tecla para el programa ", accent),
            (_, Some((note, _))) => Span::styled(format!(" {note} "), accent),
            _ if behind > 0 => {
                Span::styled(format!(" ↑ {behind} renglones atrás · rueda o mayús AvPág "), accent)
            }
            // Con el teclado en la barra se dice, para no escribirle a ella.
            _ if self.focus == Focus::Side && self.active.is_some() => {
                Span::styled(" teclado en la barra · esc al chat ", accent)
            }
            _ => Span::styled(format!(" {} atajos ", self.leader.label()), muted),
        };
        let room = usize::from(bar.width).saturating_sub(right.width() + 8);
        let mut left = vec![Span::raw(" ")];
        if let Some(index) = self.active {
            let dot = status.as_deref().map_or(muted, |status| theme.status(status));
            left.push(Span::styled("● ", dot));
            let name = if self.focus == Focus::Chat { strong } else { muted };
            left.push(Span::styled(truncate(&title, room), name));
            if self.panes.len() > 1 {
                let number = self.number_of(index);
                left.push(Span::styled(format!("  {number}/{}", self.panes.len()), muted));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(left)), bar);
        frame.render_widget(Paragraph::new(Line::from(right).right_aligned()), bar);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_palette(
        &self,
        frame: &mut Frame,
        area: Rect,
        input: &str,
        at: usize,
        muted: Style,
        accent: Style,
        selected: Style,
    ) {
        let found = matching(input);
        let width = 62.min(area.width.saturating_sub(2));
        let height = (found.len() as u16 + 4).min(area.height.saturating_sub(2));
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 3,
            width,
            height,
        };
        frame.render_widget(Clear, rect);
        let block = self.side.theme().pane("comandos");
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let wide = usize::from(inner.width);
        let mut lines = vec![
            Line::from(vec![Span::styled(" › ", accent), Span::raw(format!("{input}▏"))]),
            Line::styled(" escribe para filtrar · ↵ elegir · esc cerrar", muted),
        ];
        // Si no caben todos, la lista corre para que el elegido se vea.
        let room = usize::from(inner.height).saturating_sub(lines.len()).max(1);
        let first = at.saturating_sub(room - 1);
        for (index, (_, label, key, _)) in found.iter().enumerate().skip(first).take(room) {
            let pad = wide.saturating_sub(label.chars().count() + key.chars().count() + 3);
            let text = format!(" {label}{}{key} ", " ".repeat(pad.max(1)));
            let style =
                if index == at { selected.add_modifier(Modifier::BOLD) } else { Style::new() };
            lines.push(Line::styled(text, style));
        }
        if found.is_empty() {
            lines.push(Line::styled(" ningún comando se llama así", muted));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// Dónde abrir la sesión nueva: lo escrito, y las carpetas que se
    /// ofrecen con cuántas sesiones tuvo cada una y cuándo fue la última.
    #[allow(clippy::too_many_arguments)]
    fn draw_where(
        &self,
        frame: &mut Frame,
        area: Rect,
        agent: &str,
        input: &str,
        found: &[pick::Entry],
        at: usize,
        muted: Style,
        accent: Style,
        selected: Style,
    ) {
        const HEAD: u16 = 3;
        let app = self.side.app();
        let name = app.adapter(agent).map_or_else(|_| agent.to_string(), |a| a.name().to_string());
        let width = 78.min(area.width.saturating_sub(2));
        let rows = found.len().max(1) as u16;
        let height = (rows + HEAD + 2).min(area.height.saturating_sub(2));
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 3,
            width,
            height,
        };
        frame.render_widget(Clear, rect);
        let block = self.side.theme().pane(format!("sesión nueva de {name}: ¿en qué carpeta?"));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let wide = usize::from(inner.width);
        let spread = |left: &str, right: &str| {
            let used = left.chars().count() + right.chars().count();
            format!("{left}{}{right}", " ".repeat(wide.saturating_sub(used).max(1)))
        };
        let heading = format!(" {}", pick::heading(input, &home()));
        let mut lines = vec![
            Line::from(vec![Span::styled(" › ", accent), Span::raw(format!("{input}▏"))]),
            Line::styled(
                " filtra o escribe una ruta · tab entra · ctrl+a agente · ↵ abre · esc cierra",
                muted,
            ),
            Line::styled(spread(&heading, "sesiones · última "), muted),
        ];
        // Si no caben todas, la lista corre para que la elegida se vea.
        let room = usize::from(inner.height).saturating_sub(lines.len()).max(1);
        let first = at.saturating_sub(room - 1);
        let now = now_ms();
        for (index, entry) in found.iter().enumerate().skip(first).take(room) {
            let right = match (entry.here, entry.used) {
                (true, _) => "aquí ".to_string(),
                (false, Some((sessions, last))) => {
                    format!("{sessions} · {} ", rel_short(last, now))
                }
                (false, None) => String::new(),
            };
            // La elegida lleva además una marca: no se distingue solo por
            // el color.
            let mark = if index == at { "›" } else { " " };
            let lead = format!(" {mark} {}", "  ".repeat(entry.depth));
            let room = wide.saturating_sub(lead.chars().count() + right.chars().count() + 1);
            let left = format!("{lead}{}", keep_end(&entry.label, room));
            if index == at {
                let style = selected.add_modifier(Modifier::BOLD);
                lines.push(Line::styled(spread(&left, &right), style));
            } else {
                let gap = wide.saturating_sub(left.chars().count() + right.chars().count());
                lines.push(Line::from(vec![
                    Span::raw(format!("{left}{}", " ".repeat(gap.max(1)))),
                    Span::styled(right, muted),
                ]));
            }
        }
        if found.is_empty() {
            lines.push(Line::styled(" no hay ninguna carpeta así", muted));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// Todos los atajos: lo que se pide tras la tecla de mando y, al lado,
    /// las teclas de la barra y las del chat. Si no caben las dos columnas,
    /// se ve una y `?` pasa a la otra.
    fn draw_keys(&self, frame: &mut Frame, area: Rect, page: usize) {
        let theme = self.side.theme();
        let (muted, strong, accent) = (theme.muted(), theme.strong(), theme.accent());
        let leader = self.leader.label();

        let wide = usize::from(KEYS_LEFT);
        let command = |key: &str, label: &str, direct: &str| {
            let used = 9 + label.chars().count() + direct.chars().count() + 1;
            Line::from(vec![
                Span::styled(format!(" {key:<7} "), accent),
                Span::raw(label.to_string()),
                Span::raw(" ".repeat(wide.saturating_sub(used).max(1))),
                Span::styled(format!("{direct} "), muted),
            ])
        };
        let head = format!(" {leader} y después una tecla");
        let mut left = vec![Line::from(vec![
            Span::styled(format!(" {leader}"), accent),
            Span::styled(" y después una tecla", strong),
            Span::raw(" ".repeat(wide.saturating_sub(head.chars().count() + 10).max(1))),
            Span::styled("o directo ", muted),
        ])];
        for (index, (_, label, direct, key)) in ACTIONS.iter().enumerate() {
            if index % 4 == 0 {
                left.push(Line::default());
            }
            let key = match key {
                'j' => "j  ↓".to_string(),
                'k' => "k  ↑".to_string(),
                key => key.to_string(),
            };
            left.push(command(&key, label, direct));
            if index == 2 {
                left.push(command("1…9", "Ir a la sesión con ese número", "alt+1…9"));
            }
        }
        left.push(Line::default());
        left.push(command(":", "Lista de comandos, escribiendo para filtrar", "F1"));

        let key = |key: &str, what: &str| {
            Line::from(vec![
                Span::styled(format!(" {key:<16}"), accent),
                Span::raw(what.to_string()),
            ])
        };
        let mut right = vec![Line::styled(" En la barra de sesiones", strong), Line::default()];
        right.extend(crate::side::KEYS.iter().map(|(keys, what)| key(keys, what)));
        right.push(key("q", "salir de mando (pregunta antes)"));
        right.push(Line::styled(" ● abierta  ◐ por restaurar  ▌ la que se muestra", muted));
        right.push(Line::default());
        right.push(Line::styled(" En el chat", strong));
        right.push(Line::default());
        right.extend(CHAT_KEYS.iter().map(|(keys, what)| key(keys, what)));

        let both = area.width >= KEYS_LEFT + KEYS_RIGHT + 5;
        let (width, foot) = match (both, page) {
            (true, _) => (KEYS_LEFT + KEYS_RIGHT + 3, " esc cierra".to_string()),
            (false, 0) => (KEYS_LEFT + 2, " esc cierra · ? teclas de la barra y del chat".into()),
            (false, _) => (KEYS_RIGHT + 2, format!(" esc cierra · ? lo que abre {leader}")),
        };
        let width = width.min(area.width.saturating_sub(2));
        let longest = match (both, page) {
            (true, _) => left.len().max(right.len()),
            (false, 0) => left.len(),
            (false, _) => right.len(),
        };
        // Si no cabe a lo alto, primero sobran los renglones en blanco.
        let room = usize::from(area.height.saturating_sub(5));
        if longest > room {
            left.retain(|line| line.width() > 0);
            right.retain(|line| line.width() > 0);
        }
        let longest = match (both, page) {
            (true, _) => left.len().max(right.len()),
            (false, 0) => left.len(),
            (false, _) => right.len(),
        };
        let height = (longest as u16 + 4).min(area.height.saturating_sub(1));
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 3,
            width,
            height,
        };
        frame.render_widget(Clear, rect);
        let block = theme.pane("atajos de mando");
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let body = Rect { height: inner.height.saturating_sub(2), ..inner };
        match (both, page) {
            (true, _) => {
                let first = Rect { width: KEYS_LEFT.min(body.width), ..body };
                let seam = first.x + first.width;
                let second =
                    Rect { x: seam + 1, width: body.width.saturating_sub(first.width + 1), ..body };
                frame.render_widget(Paragraph::new(left), first);
                frame.render_widget(Paragraph::new(right), second);
                for y in body.top()..body.bottom() {
                    if let Some(cell) = frame.buffer_mut().cell_mut((seam, y)) {
                        cell.set_symbol("│").set_style(muted);
                    }
                }
            }
            (false, 0) => frame.render_widget(Paragraph::new(left), body),
            (false, _) => frame.render_widget(Paragraph::new(right), body),
        }
        let last =
            Rect { y: inner.bottom().saturating_sub(1), height: inner.height.min(1), ..inner };
        frame.render_widget(Paragraph::new(Line::styled(foot, muted)), last);
    }

    // ---- vuelta principal ----------------------------------------------------------

    fn event_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let size = terminal.size()?;
        self.layout(Rect::new(0, 0, size.width, size.height), false);
        self.scan();
        // Lo que se pidió mostrar; si no, lo que mostraba la ventana anterior.
        if !self.wanted() {
            let last = self.host.last_ui().and_then(|ui| ui.shown);
            let index = self.panes.iter().position(|pane| Some(pane.window.host_pid) == last);
            if let Some(index) = index.or(self.active) {
                self.show(index);
            }
        }
        let mut dirty = true;
        loop {
            if self.last_scan.elapsed() >= SCAN_EVERY {
                dirty |= self.scan();
                dirty |= self.wanted();
            }
            dirty |= self.side.tick();
            dirty |= self.pump();
            if dirty {
                self.publish();
                terminal.draw(|frame| self.draw(frame))?;
                dirty = false;
            }
            let calm = self.last_change.elapsed() >= CALM_AFTER;
            if !event::poll(if calm { SLOW } else { FAST })? {
                continue;
            }
            // Todo lo que llegó junto se atiende antes de volver a dibujar.
            let mut together = Vec::new();
            while event::poll(Duration::ZERO)? {
                together.push(event::read()?);
            }
            for event in keys::batch(together, !keys::PASTE_IS_TOLD) {
                // El ratón paseando no cambia nada a la vista: si el
                // programa lo sigue, lo que conteste ya pedirá dibujar.
                let hover = matches!(&event, Event::Mouse(m) if m.kind == MouseEventKind::Moved);
                if !hover {
                    self.last_change = Instant::now();
                    dirty = true;
                }
                self.on_event(event, terminal)?;
                if self.quit {
                    return Ok(());
                }
            }
        }
    }
}

/// Abre la ventana única en esta terminal.
pub fn run() -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("la ventana necesita una terminal; prueba `mando ls` o `mando --help`");
    }
    let host = PaneHost::new();
    // Dos ventanas mirando los mismos programas se pelearían por su tamaño.
    if let Some(ui) = host.ui() {
        if let Some(outer) = ui.outer {
            let _ = App::load()?.host.focus(outer);
        }
        println!("mando ya tiene su ventana abierta (proceso {}): la traje al frente", ui.pid);
        return Ok(());
    }
    let app = App::load_embedded()?;
    let colors = app.host.colors().map_or_else(Colors::default, |c| Colors { fg: c.fg, bg: c.bg });
    let outer = app.host.own_window();
    let mut window = Window::new(Side::hosted(app)?, host, colors, outer);

    let mut terminal = ratatui::init();
    let asked = Outer::ask();
    let result = window.event_loop(&mut terminal);
    drop(asked);
    ratatui::restore();
    window.leave();
    result
}

/// Lo que se le pide a la terminal de fuera mientras la ventana está
/// abierta: el ratón, los avisos de foco, el pegado en bloque y el teclado
/// moderno. Se deshace al soltarlo, también si algo falla a medio camino.
struct Outer {
    modern: bool,
}

impl Outer {
    fn ask() -> Outer {
        let mut out = std::io::stdout();
        let _ = execute!(out, EnableMouseCapture, EnableFocusChange);
        // La consola de Windows no avisa de los pegados en bloque: allí se
        // juntan al leerlos (`keys::batch`).
        if keys::PASTE_IS_TOLD {
            let _ = execute!(out, EnableBracketedPaste);
        }
        // Con el teclado moderno, mayús+enter y compañía llegan
        // distinguibles y se le pueden pasar igual al programa.
        let modern = supports_keyboard_enhancement().unwrap_or(false);
        if modern {
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            let _ = execute!(out, PushKeyboardEnhancementFlags(flags));
        }
        Outer { modern }
    }
}

impl Drop for Outer {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        if self.modern {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        if keys::PASTE_IS_TOLD {
            let _ = execute!(out, DisableBracketedPaste);
        }
        let _ = execute!(out, DisableFocusChange, DisableMouseCapture);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_leader_is_read_as_it_is_written_in_the_config() {
        assert_eq!(Chord::parse("ctrl+space"), Some(LEADER));
        assert_eq!(Chord::parse(" Ctrl + Espacio "), Some(LEADER));
        assert_eq!(LEADER.label(), "ctrl+espacio");
        assert_eq!(Chord::parse("alt+m").map(|chord| chord.label()), Some("alt+m".into()));
        assert_eq!(Chord::parse("ctrl+shift+b").map(|c| c.label()), Some("ctrl+mayús+b".into()));
        assert_eq!(Chord::parse("f12").map(|chord| chord.label()), Some("F12".into()));
        // Una letra sola se comería lo que se escribe.
        assert_eq!(Chord::parse("m"), None);
        assert_eq!(Chord::parse("shift+m"), None);
        assert_eq!(Chord::parse("f"), None);
        // Y lo que no se entiende no es ninguna tecla.
        for wrong in ["", "ctrl+", "ctrl+f13", "hola", "ctrl+alt"] {
            assert_eq!(Chord::parse(wrong), None, "{wrong:?}");
        }
    }

    #[test]
    fn the_keys_of_mando_are_told_apart_from_what_is_typed() {
        let key = KeyEvent::new;
        let (ctrl, alt, shift) = (KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SHIFT);
        assert!(LEADER.matches(&key(KeyCode::Char(' '), ctrl)));
        assert!(!LEADER.matches(&key(KeyCode::Char(' '), KeyModifiers::NONE)));
        assert!(!LEADER.matches(&key(KeyCode::Char(' '), ctrl | alt)));
        // Con mayúsculas la letra llega en mayúscula: es la misma tecla.
        let chord = Chord::parse("ctrl+shift+b");
        assert!(chord.is_some_and(|chord| chord.matches(&key(KeyCode::Char('B'), ctrl | shift))));

        assert_eq!(switch_of(&key(KeyCode::Char('3'), alt)), Some(Switch::Number(3)));
        assert_eq!(switch_of(&key(KeyCode::Down, alt)), Some(Switch::Step(1)));
        assert_eq!(switch_of(&key(KeyCode::Up, alt)), Some(Switch::Step(-1)));
        // Sin alt, con algo más, o con el cero, son del programa.
        assert_eq!(switch_of(&key(KeyCode::Char('3'), KeyModifiers::NONE)), None);
        assert_eq!(switch_of(&key(KeyCode::Down, alt | shift)), None);
        assert_eq!(switch_of(&key(KeyCode::Char('0'), alt)), None);
        assert_eq!(switch_of(&key(KeyCode::Left, alt)), None);
    }

    #[test]
    fn every_command_has_its_own_key_after_the_leader() {
        let mut keys: Vec<char> = ACTIONS.iter().map(|(.., key)| *key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), ACTIONS.len(), "dos comandos comparten tecla");
        // Y ninguna pisa a las que la lista usa para otra cosa.
        assert!(keys.iter().all(|key| !matches!(key, '1'..='9' | ':' | '?')), "{keys:?}");
        // Los renglones caben en su columna.
        for (_, label, direct, _) in ACTIONS {
            let used = 9 + label.chars().count() + direct.chars().count() + 2;
            assert!(used <= usize::from(KEYS_LEFT), "{label}");
        }
        for (keys, what) in crate::side::KEYS.iter().chain(CHAT_KEYS) {
            let used = 17 + what.chars().count();
            assert!(keys.chars().count() <= 15 && used <= usize::from(KEYS_RIGHT), "{keys}");
        }
    }

    #[test]
    fn the_screen_is_split_between_the_sidebar_and_the_chat() {
        let areas = Areas::of(Rect::new(0, 0, 120, 30), 30, Focus::Chat, None);
        assert_eq!(areas.side, Rect::new(0, 0, 30, 30));
        assert_eq!(areas.divider, Some(30));
        assert_eq!(areas.bar, Rect::new(31, 0, 89, 1));
        assert_eq!(areas.pane, Rect::new(31, 1, 89, 29));
        assert!(areas.show_side && areas.show_chat);
        // La barra no se come al chat por ancha que se pida.
        let areas = Areas::of(Rect::new(0, 0, 80, 30), 70, Focus::Chat, None);
        assert_eq!((areas.side.width, areas.pane.width), (39, 40));
    }

    #[test]
    fn a_narrow_screen_shows_one_thing_at_a_time_without_resizing_the_chat() {
        let chat = Areas::of(Rect::new(0, 0, 50, 20), 30, Focus::Chat, None);
        let side = Areas::of(Rect::new(0, 0, 50, 20), 30, Focus::Side, None);
        assert_eq!((chat.show_side, chat.show_chat), (false, true));
        assert_eq!((side.show_side, side.show_chat), (true, false));
        assert_eq!(chat.pane, Rect::new(0, 1, 50, 19));
        assert_eq!(chat.pane, side.pane);
        assert_eq!(chat.divider, None);
    }

    #[test]
    fn two_sessions_share_the_chat_side_by_side_or_stacked() {
        // Ancha: lado a lado, con un borde entre las dos.
        let wide = Areas::of(Rect::new(0, 0, 151, 30), 30, Focus::Chat, Some(true));
        assert_eq!(wide.chat, Rect::new(31, 0, 120, 30));
        assert_eq!(wide.seam, Some(90));
        assert_eq!((wide.bar, wide.pane), (Rect::new(31, 0, 59, 1), Rect::new(31, 1, 59, 29)));
        assert_eq!(wide.other, Some((Rect::new(91, 0, 60, 1), Rect::new(91, 1, 60, 29))));
        // Con el teclado en la segunda mitad cambian de papel, no de sitio.
        let swapped = Areas::of(Rect::new(0, 0, 151, 30), 30, Focus::Chat, Some(false));
        assert_eq!(swapped.pane, Rect::new(91, 1, 60, 29));
        assert_eq!(swapped.other, Some((wide.bar, wide.pane)));
        // Lo que no se ve guarda el tamaño de la primera mitad, esté donde
        // esté el teclado: así no se redibuja al pasar de una a otra.
        assert_eq!((wide.rest, swapped.rest), (wide.pane, wide.pane));

        // Más angosta: una sobre otra, cada cual con su franja.
        let tall = Areas::of(Rect::new(0, 0, 110, 25), 30, Focus::Chat, Some(true));
        assert_eq!(tall.seam, None);
        assert_eq!((tall.bar, tall.pane), (Rect::new(31, 0, 79, 1), Rect::new(31, 1, 79, 12)));
        assert_eq!(tall.other, Some((Rect::new(31, 13, 79, 1), Rect::new(31, 14, 79, 11))));

        // Donde no caben dos, se ve una sola.
        let small = Areas::of(Rect::new(0, 0, 110, 9), 30, Focus::Chat, Some(true));
        assert_eq!((small.other, small.pane), (None, Rect::new(31, 1, 79, 8)));
        assert_eq!(small.rest, small.pane);
    }

    #[test]
    fn the_palette_filters_by_what_is_typed() {
        assert_eq!(matching("").len(), ACTIONS.len());
        let found = matching("TERMINAL");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, Action::Shell);
        assert!(matching("no existe").is_empty());
    }

    #[test]
    fn text_for_the_clipboard_is_encoded_and_cut_at_a_character() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("ñandú".as_bytes()), "w7FhbmTDug==");
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("añb", 2), "b");
        assert_eq!(tail("ab", 10), "ab");
    }
}
