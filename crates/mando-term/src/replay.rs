//! Reproduce una pantalla: las secuencias que, escritas en una terminal
//! recién abierta, la dejan igual que esta. Con eso una ventana que llega
//! tarde (o que vuelve) ve lo mismo que el programa lleva escrito.

use crate::screen::Screen;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use std::fmt::Write as _;

/// Los atributos que cambian cómo se ve una celda.
const STYLE: Flags = Flags::INVERSE
    .union(Flags::BOLD)
    .union(Flags::ITALIC)
    .union(Flags::DIM)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT)
    .union(Flags::ALL_UNDERLINES);

/// Con qué se está escribiendo: colores, atributos y enlace.
#[derive(Clone, PartialEq)]
struct Pen {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline: Option<Color>,
    link: Option<Hyperlink>,
}

impl Default for Pen {
    fn default() -> Pen {
        Pen {
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            flags: Flags::empty(),
            underline: None,
            link: None,
        }
    }
}

impl Pen {
    fn of(cell: &Cell) -> Pen {
        Pen {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & STYLE,
            underline: cell.underline_color(),
            link: cell.hyperlink(),
        }
    }
}

/// Añade a `codes` el color: los 16 de siempre con su número, el resto por
/// índice o por componentes.
fn color(codes: &mut String, color: Color, base: u16, bright: u16, extended: u8) {
    let _ = match color {
        Color::Named(named) => match named as u16 {
            index @ 0..=7 => write!(codes, ";{}", base + index),
            index @ 8..=15 => write!(codes, ";{}", bright + index - 8),
            _ => Ok(()),
        },
        Color::Indexed(index) => write!(codes, ";{extended};5;{index}"),
        Color::Spec(rgb) => write!(codes, ";{extended};2;{};{};{}", rgb.r, rgb.g, rgb.b),
    };
}

/// Deja la pluma como `pen`, partiendo de cero.
fn set_pen(out: &mut Vec<u8>, pen: &Pen) {
    let mut codes = String::from("0");
    let marks = [
        (Flags::BOLD, ";1"),
        (Flags::DIM, ";2"),
        (Flags::ITALIC, ";3"),
        (Flags::UNDERLINE, ";4"),
        (Flags::DOUBLE_UNDERLINE, ";4:2"),
        (Flags::UNDERCURL, ";4:3"),
        (Flags::DOTTED_UNDERLINE, ";4:4"),
        (Flags::DASHED_UNDERLINE, ";4:5"),
        (Flags::INVERSE, ";7"),
        (Flags::HIDDEN, ";8"),
        (Flags::STRIKEOUT, ";9"),
    ];
    for (flag, code) in marks {
        if pen.flags.contains(flag) {
            codes.push_str(code);
        }
    }
    color(&mut codes, pen.fg, 30, 90, 38);
    color(&mut codes, pen.bg, 40, 100, 48);
    if let Some(underline) = pen.underline {
        color(&mut codes, underline, 0, 0, 58);
    }
    out.extend_from_slice(format!("\x1b[{codes}m").as_bytes());
}

fn set_link(out: &mut Vec<u8>, link: Option<&Hyperlink>) {
    let text = match link {
        Some(link) => format!("\x1b]8;id={};{}\x1b\\", link.id(), link.uri()),
        None => "\x1b]8;;\x1b\\".to_string(),
    };
    out.extend_from_slice(text.as_bytes());
}

/// Una celda en la que no hay nada que escribir.
fn blank(cell: &Cell) -> bool {
    cell.c == ' '
        && cell.bg == Color::Named(NamedColor::Background)
        && !cell.flags.intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
        && cell.extra.is_none()
}

/// Los modos que se encienden con `ESC [ ? n h`.
const PRIVATE_MODES: [(TermMode, u16); 8] = [
    (TermMode::APP_CURSOR, 1),
    (TermMode::BRACKETED_PASTE, 2004),
    (TermMode::MOUSE_REPORT_CLICK, 1000),
    (TermMode::MOUSE_DRAG, 1002),
    (TermMode::MOUSE_MOTION, 1003),
    (TermMode::UTF8_MOUSE, 1005),
    (TermMode::SGR_MOUSE, 1006),
    (TermMode::FOCUS_IN_OUT, 1004),
];
/// Lo que el teclado moderno reporta, en el orden de sus bits.
const KEYBOARD: [TermMode; 5] = [
    TermMode::DISAMBIGUATE_ESC_CODES,
    TermMode::REPORT_EVENT_TYPES,
    TermMode::REPORT_ALTERNATE_KEYS,
    TermMode::REPORT_ALL_KEYS_AS_ESC,
    TermMode::REPORT_ASSOCIATED_TEXT,
];

impl Screen {
    /// Las secuencias que dejan una pantalla nueva, del mismo tamaño, igual
    /// que esta: lo escrito (con lo que quedó atrás), el cursor y los modos.
    ///
    /// Con el programa en pantalla alterna solo va esa: lo que había debajo
    /// no se puede leer sin borrarla.
    pub fn replay(&mut self) -> Vec<u8> {
        // Lo que estuviera a medias de un bloque se da por escrito: quien
        // llega no vio el principio y no podría terminarlo.
        if self.sync_pending() {
            self.parser.stop_sync(&mut self.term);
        }
        let mode = *self.term.mode();
        let alternate = mode.contains(TermMode::ALT_SCREEN);
        let grid = self.term.grid();
        let (cols, rows) = (grid.columns(), grid.screen_lines() as i32);
        let mut out = Vec::new();
        if alternate {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        let top = if alternate { 0 } else { -(grid.history_size() as i32) };
        let mut pen = Pen::default();
        // El renglón anterior sigue en este: se llena solo, sin salto.
        let mut wrapped = false;
        for line in top..rows {
            let row = &grid[Line(line)];
            let wraps = cols > 0 && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            let used = match wraps {
                true => cols,
                false => {
                    (0..cols).rev().find(|col| !blank(&row[Column(*col)])).map_or(0, |c| c + 1)
                }
            };
            // Tras un renglón partido hace falta escribir algo para que la
            // terminal baje por su cuenta y lo recuerde como partido.
            for col in 0..used.max(usize::from(wrapped)).min(cols) {
                let cell = &row[Column(col)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let next = Pen::of(cell);
                if next != pen {
                    if next.link != pen.link {
                        set_link(&mut out, next.link.as_ref());
                    }
                    set_pen(&mut out, &next);
                    pen = next;
                }
                // Un tabulador guardado volvería a saltar: va como espacio.
                let c = if cell.c == '\t' { ' ' } else { cell.c };
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                for extra in cell.zerowidth().into_iter().flatten() {
                    out.extend_from_slice(extra.encode_utf8(&mut [0; 4]).as_bytes());
                }
            }
            wrapped = wraps;
            if !wraps && line + 1 < rows {
                // Un salto con fondo de color pintaría el renglón nuevo.
                if pen != Pen::default() {
                    if pen.link.is_some() {
                        set_link(&mut out, None);
                    }
                    pen = Pen::default();
                    set_pen(&mut out, &pen);
                }
                out.extend_from_slice(b"\r\n");
            }
        }
        if pen.link.is_some() {
            set_link(&mut out, None);
        }
        if let Some(title) = &self.title {
            let clean: String = title.chars().filter(|c| !c.is_control()).collect();
            out.extend_from_slice(format!("\x1b]2;{clean}\x1b\\").as_bytes());
        }
        let cursor = &grid.cursor;
        let at = format!("\x1b[{};{}H", cursor.point.line.0 + 1, cursor.point.column.0 + 1);
        out.extend_from_slice(at.as_bytes());
        // Con lo que el programa venía escribiendo.
        set_pen(&mut out, &Pen::of(&cursor.template));
        let style = self.term.cursor_style();
        let shape = match style.shape {
            CursorShape::Block => Some(1),
            CursorShape::Underline => Some(3),
            CursorShape::Beam => Some(5),
            _ => None,
        };
        if let Some(shape) = shape {
            let steady = u8::from(!style.blinking);
            out.extend_from_slice(format!("\x1b[{} q", shape + steady).as_bytes());
        }
        for (flag, number) in PRIVATE_MODES {
            if mode.contains(flag) {
                out.extend_from_slice(format!("\x1b[?{number}h").as_bytes());
            }
        }
        let off = [
            (TermMode::SHOW_CURSOR, "\x1b[?25l"),
            (TermMode::ALTERNATE_SCROLL, "\x1b[?1007l"),
            (TermMode::LINE_WRAP, "\x1b[?7l"),
        ];
        for (flag, sequence) in off {
            if !mode.contains(flag) {
                out.extend_from_slice(sequence.as_bytes());
            }
        }
        let on = [
            (TermMode::APP_KEYPAD, "\x1b="),
            (TermMode::INSERT, "\x1b[4h"),
            (TermMode::LINE_FEED_NEW_LINE, "\x1b[20h"),
        ];
        for (flag, sequence) in on {
            if mode.contains(flag) {
                out.extend_from_slice(sequence.as_bytes());
            }
        }
        let keyboard = KEYBOARD
            .iter()
            .enumerate()
            .filter(|(_, flag)| mode.contains(**flag))
            .fold(0u8, |bits, (bit, _)| bits | 1 << bit);
        if keyboard != 0 {
            out.extend_from_slice(format!("\x1b[>{keyboard}u").as_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lo que se ve de cada celda: carácter, colores y atributos.
    fn cells(screen: &Screen) -> Vec<(char, Color, Color, Flags)> {
        screen
            .content()
            .display_iter
            .map(|cell| (cell.c, cell.fg, cell.bg, cell.flags & (STYLE | Flags::WRAPLINE)))
            .collect()
    }

    /// Una pantalla nueva a la que se le escribe lo que `screen` reproduce.
    fn copy_of(screen: &mut Screen) -> Screen {
        let (cols, rows) = screen.size();
        let mut copy = Screen::new(cols, rows);
        let reply = copy.feed(&screen.replay());
        assert!(reply.is_empty(), "reproducir no pregunta nada: {reply:?}");
        copy
    }

    #[test]
    fn a_copy_shows_the_same_text_colours_and_history() {
        let mut screen = Screen::new(20, 5);
        for n in 0..12 {
            screen.feed(format!("renglón {n}\r\n").as_bytes());
        }
        screen.feed(b"\x1b[1;31mrojo\x1b[0m \x1b[4:3;38;5;120;48;2;10;20;30mraro\x1b[0m\r\n");
        screen.feed("un renglón largo que no cabe en veinte columnas\r\n".as_bytes());
        screen.feed("ancho 日本 \x1b[7minverso\x1b[0m".as_bytes());
        let copy = copy_of(&mut screen);
        assert_eq!(copy.lines(), screen.lines());
        assert_eq!(copy.full_text(), screen.full_text());
        assert_eq!(cells(&copy), cells(&screen));
        assert_eq!(copy.cursor(), screen.cursor());
        assert_eq!(copy.mode(), screen.mode());
        assert!(copy.full_text().starts_with("renglón 0\n"), "{}", copy.full_text());
    }

    #[test]
    fn a_copy_rewraps_like_the_original_when_the_width_changes() {
        let mut screen = Screen::new(20, 5);
        screen
            .feed("antes\r\nun renglón largo que no cabe en veinte columnas\r\ndespués".as_bytes());
        let mut copy = copy_of(&mut screen);
        screen.resize(34, 5);
        copy.resize(34, 5);
        assert_eq!(copy.lines(), screen.lines());
        assert!(screen.lines().contains(&"un renglón largo que no cabe en ve".to_string()));
    }

    #[test]
    fn a_copy_keeps_the_modes_a_full_screen_program_asked_for() {
        let mut screen = Screen::new(30, 6);
        screen.feed(b"abajo\r\n\x1b[?1049h\x1b[2J\x1b[H\x1b[44m editor \x1b[0m\x1b[3;5Haqui");
        screen.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[>1u");
        screen.feed(b"\x1b[?25l\x1b]2;mi editor\x07");
        let copy = copy_of(&mut screen);
        assert_eq!(copy.mode(), screen.mode());
        assert!(copy.mode().contains(TermMode::ALT_SCREEN | TermMode::SGR_MOUSE));
        assert!(copy.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert_eq!(copy.lines(), screen.lines());
        assert_eq!(cells(&copy), cells(&screen));
        assert_eq!(copy.cursor(), None);
        assert_eq!(copy.title(), Some("mi editor"));
    }

    #[test]
    fn a_copy_continues_with_the_pen_and_cursor_where_the_program_left_them() {
        let mut screen = Screen::new(20, 4);
        screen.feed(b"uno\r\n\x1b[32mdos");
        let mut copy = copy_of(&mut screen);
        for target in [&mut screen, &mut copy] {
            target.feed(b" tres");
        }
        assert_eq!(copy.lines(), screen.lines());
        assert_eq!(cells(&copy), cells(&screen));
    }
}

#[cfg(test)]
mod find_tests {
    use crate::screen::Screen;

    #[test]
    fn searching_walks_back_through_what_was_written_and_marks_each_hit() {
        let mut screen = Screen::new(30, 4);
        for n in 0..20 {
            let word = if n % 7 == 0 { "Error" } else { "bien" };
            screen.feed(format!("paso {n}: {word}\r\n").as_bytes());
        }
        // Hacia atrás desde lo que se ve: el más reciente primero.
        assert!(screen.find("error", true));
        assert_eq!(screen.selected().as_deref(), Some("Error"));
        assert!(screen.lines().contains(&"paso 14: Error".to_string()), "{:#?}", screen.lines());
        assert!(screen.find("error", true));
        assert!(screen.lines().contains(&"paso 7: Error".to_string()), "{:#?}", screen.lines());
        assert!(screen.find("error", true));
        assert!(screen.lines().contains(&"paso 0: Error".to_string()));
        // No hay más: se queda donde está.
        assert!(!screen.find("error", true));
        assert!(screen.lines().contains(&"paso 0: Error".to_string()));
        // Y de vuelta hacia adelante.
        assert!(screen.find("error", false));
        assert!(screen.lines().contains(&"paso 7: Error".to_string()));
        assert!(!screen.find("no está", true));
        assert!(!screen.find("", true));
    }

    #[test]
    fn dragging_selects_text_and_backwards_includes_where_it_started() {
        use crate::screen::Select;
        let mut screen = Screen::new(30, 4);
        screen.feed(b"uno dos tres\r\ncuatro cinco");
        screen.select(4, 0, Select::Cells);
        screen.select_to(6, 0);
        assert_eq!(screen.selected().as_deref(), Some("dos"));
        screen.select(6, 0, Select::Cells);
        screen.select_to(4, 0);
        assert_eq!(screen.selected().as_deref(), Some("dos"));
        screen.select(5, 0, Select::Words);
        assert_eq!(screen.selected().as_deref(), Some("dos"));
        screen.select(2, 1, Select::Lines);
        assert_eq!(screen.selected().as_deref(), Some("cuatro cinco\n"));
        screen.select(4, 0, Select::Cells);
        screen.select_to(5, 1);
        assert_eq!(screen.selected().as_deref(), Some("dos tres\ncuatro"));
        screen.clear_selection();
        assert_eq!(screen.selected(), None);
    }
}
