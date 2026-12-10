//! La pantalla de un programa: interpreta lo que escribe (secuencias de
//! terminal) y guarda qué hay en cada celda, en qué modos está y qué
//! preguntas hay que contestarle.

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, RenderableContent, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, Processor, Rgb};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Cuántos renglones se guardan hacia atrás.
const SCROLLBACK: usize = 10_000;
/// Tamaño de celda que se contesta a quien pregunta por píxeles: mando no
/// lo sabe, y cero confunde a los programas que dividen por él.
const CELL_PIXELS: (u16, u16) = (8, 16);

/// Colores de texto y fondo con que se dibuja, para contestar a los
/// programas que los preguntan (así eligen tema claro u oscuro).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
}

impl Default for Colors {
    fn default() -> Colors {
        Colors { fg: (0xd8, 0xd8, 0xd8), bg: (0x18, 0x18, 0x18) }
    }
}

/// Los 16 colores de siempre, para quien pregunta por uno sin haberlo fijado.
const ANSI: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00),
    (0xcd, 0x00, 0x00),
    (0x00, 0xcd, 0x00),
    (0xcd, 0xcd, 0x00),
    (0x00, 0x00, 0xee),
    (0xcd, 0x00, 0xcd),
    (0x00, 0xcd, 0xcd),
    (0xe5, 0xe5, 0xe5),
    (0x7f, 0x7f, 0x7f),
    (0xff, 0x00, 0x00),
    (0x00, 0xff, 0x00),
    (0xff, 0xff, 0x00),
    (0x5c, 0x5c, 0xff),
    (0xff, 0x00, 0xff),
    (0x00, 0xff, 0xff),
    (0xff, 0xff, 0xff),
];
/// Índices con que el emulador nombra el texto y el fondo.
const FOREGROUND: usize = 256;
const BACKGROUND: usize = 257;

/// Recoge lo que el emulador avisa mientras interpreta.
#[derive(Clone, Default)]
pub(crate) struct Listener(Arc<Mutex<Vec<Event>>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Ok(mut queue) = self.0.lock() {
            queue.push(event);
        }
    }
}

struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Qué se toma al seleccionar con el ratón.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    Cells,
    Words,
    Lines,
}

pub struct Screen {
    pub(crate) term: Term<Listener>,
    pub(crate) parser: Processor,
    events: Listener,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    colors: Colors,
    pub(crate) title: Option<String>,
    bell: bool,
    copied: Vec<String>,
    /// Dónde empezó la selección en curso y de qué tipo es.
    anchor: Option<(Point, Select)>,
    /// El renglón del último hallazgo de una búsqueda.
    found: Option<i32>,
}

impl Screen {
    pub fn new(cols: u16, rows: u16) -> Screen {
        let events = Listener::default();
        let config =
            Config { scrolling_history: SCROLLBACK, kitty_keyboard: true, ..Config::default() };
        let size = Size { cols: usize::from(cols), rows: usize::from(rows) };
        Screen {
            term: Term::new(config, &size, events.clone()),
            parser: Processor::new(),
            events,
            cols,
            rows,
            colors: Colors::default(),
            title: None,
            bell: false,
            copied: Vec::new(),
            anchor: None,
            found: None,
        }
    }

    /// Los colores con que la terminal de fuera dibuja de verdad.
    pub fn set_colors(&mut self, colors: Colors) {
        self.colors = colors;
    }

    /// Interpreta lo que el programa escribió. Devuelve lo que hay que
    /// escribirle de vuelta: las respuestas a lo que haya preguntado.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.term, bytes);
        self.replies()
    }

    /// Si el programa tiene a medias una actualización en bloque.
    pub fn sync_pending(&self) -> bool {
        self.parser.sync_timeout().sync_timeout().is_some()
    }

    /// Si el programa dejó a medias una actualización en bloque y pasó el
    /// plazo, se muestra lo que haya. Devuelve si cambió algo.
    pub fn tick(&mut self) -> bool {
        let due = self.parser.sync_timeout().sync_timeout().is_some_and(|at| at <= Instant::now());
        if due {
            self.parser.stop_sync(&mut self.term);
        }
        due
    }

    fn replies(&mut self) -> Vec<u8> {
        let events = match self.events.0.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => Vec::new(),
        };
        let mut reply = Vec::new();
        for event in events {
            match event {
                Event::PtyWrite(text) => reply.extend_from_slice(text.as_bytes()),
                Event::ColorRequest(index, format) => {
                    reply.extend_from_slice(format(self.color(index)).as_bytes());
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.rows,
                        num_cols: self.cols,
                        cell_width: CELL_PIXELS.0,
                        cell_height: CELL_PIXELS.1,
                    };
                    reply.extend_from_slice(format(size).as_bytes());
                }
                Event::Title(title) => self.title = Some(title),
                Event::ResetTitle => self.title = None,
                Event::Bell => self.bell = true,
                Event::ClipboardStore(_, text) => self.copied.push(text),
                _ => {}
            }
        }
        reply
    }

    /// El color que tiene ese índice: el que fijó el programa o el de fuera.
    fn color(&self, index: usize) -> Rgb {
        if let Some(set) = self.term.colors()[index] {
            return set;
        }
        let (r, g, b) = match index {
            BACKGROUND => self.colors.bg,
            i if i < ANSI.len() => ANSI[i],
            _ => self.colors.fg,
        };
        let _ = FOREGROUND;
        Rgb { r, g, b }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            self.term.resize(Size { cols: usize::from(cols), rows: usize::from(rows) });
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// En qué modos puso el programa a su terminal (teclado, ratón, pegado…).
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// Lo que hay que dibujar: celdas a la vista, cursor y colores.
    pub fn content(&self) -> RenderableContent<'_> {
        self.term.renderable_content()
    }

    /// Dónde está el cursor (columna, renglón), si el programa lo muestra.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        let content = self.term.renderable_content();
        if content.cursor.shape == CursorShape::Hidden {
            return None;
        }
        let row = content.cursor.point.line.0 + content.display_offset as i32;
        let col = u16::try_from(content.cursor.point.column.0).ok()?;
        Some((col, u16::try_from(row).ok().filter(|row| *row < self.rows)?))
    }

    /// El texto de cada renglón a la vista, sin los espacios del final.
    pub fn lines(&self) -> Vec<String> {
        let mut rows = vec![String::new(); usize::from(self.rows)];
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        for cell in content.display_iter {
            let row = usize::try_from(cell.point.line.0 + offset).ok();
            let Some(line) = row.and_then(|row| rows.get_mut(row)) else {
                continue;
            };
            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            line.push(cell.c);
            line.extend(cell.zerowidth().into_iter().flatten());
        }
        rows.into_iter().map(|line| line.trim_end().to_string()).collect()
    }

    /// Todo lo que está a la vista, como texto.
    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    /// Lo mismo con todo lo que quedó atrás, desde el principio.
    pub fn full_text(&self) -> String {
        let grid = self.term.grid();
        let top = -(grid.history_size() as i32);
        let mut lines = Vec::new();
        for line in top..grid.screen_lines() as i32 {
            let row = &grid[Line(line)];
            let mut text = String::new();
            for col in 0..grid.columns() {
                let cell = &row[Column(col)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                text.push(if cell.c == '\t' { ' ' } else { cell.c });
                text.extend(cell.zerowidth().into_iter().flatten());
            }
            lines.push(text.trim_end().to_string());
        }
        lines.join("\n")
    }

    /// Cuántos renglones hay guardados hacia atrás, y cuántos se retrocedió.
    pub fn history(&self) -> (usize, usize) {
        let grid = self.term.grid();
        (grid.history_size(), grid.display_offset())
    }

    // ---- selección -----------------------------------------------------------

    /// La celda de la vista (columna, renglón) como punto de la pantalla.
    fn point(&self, col: u16, row: u16) -> Point {
        let offset = self.term.grid().display_offset() as i32;
        let col = usize::from(col.min(self.cols.saturating_sub(1)));
        Point::new(Line(i32::from(row.min(self.rows.saturating_sub(1))) - offset), Column(col))
    }

    /// Empieza a seleccionar en esa celda de la vista.
    pub fn select(&mut self, col: u16, row: u16, kind: Select) {
        self.anchor = Some((self.point(col, row), kind));
        self.select_to(col, row);
    }

    /// Lleva la selección hasta esa celda.
    pub fn select_to(&mut self, col: u16, row: u16) {
        let Some((anchor, kind)) = self.anchor else { return };
        let point = self.point(col, row);
        let ty = match kind {
            Select::Cells => SelectionType::Simple,
            Select::Words => SelectionType::Semantic,
            Select::Lines => SelectionType::Lines,
        };
        // Hacia atrás, la celda donde se empezó también entra.
        let (from, to) =
            if point < anchor { (Side::Right, Side::Left) } else { (Side::Left, Side::Right) };
        let mut selection = Selection::new(ty, anchor, from);
        selection.update(point, to);
        self.term.selection = Some(selection);
    }

    /// El texto seleccionado.
    pub fn selected(&self) -> Option<String> {
        self.term.selection_to_string().filter(|text| !text.is_empty())
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
        self.found = None;
        self.term.selection = None;
    }

    // ---- búsqueda ------------------------------------------------------------

    /// Busca `needle` en lo escrito, sin distinguir mayúsculas: hacia atrás
    /// (`back`) o hacia adelante desde el hallazgo anterior o, si no hay,
    /// desde lo que se ve. Si lo encuentra lo trae a la vista y lo deja
    /// seleccionado.
    pub fn find(&mut self, needle: &str, back: bool) -> bool {
        let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
        let needle: Vec<char> = needle.chars().map(lower).collect();
        if needle.is_empty() {
            return false;
        }
        let grid = self.term.grid();
        let (top, bottom) = (-(grid.history_size() as i32), grid.screen_lines() as i32 - 1);
        let offset = grid.display_offset() as i32;
        let start = match self.found {
            Some(line) => line + if back { -1 } else { 1 },
            None if back => bottom - offset,
            None => -offset,
        };
        let mut line = start;
        let hit = loop {
            if line < top || line > bottom {
                break None;
            }
            // Cada carácter del renglón con la columna donde empieza.
            let row = &grid[Line(line)];
            let cells: Vec<(char, usize)> = (0..grid.columns())
                .filter(|col| {
                    let spacer = Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
                    !row[Column(*col)].flags.intersects(spacer)
                })
                .map(|col| (lower(row[Column(col)].c), col))
                .collect();
            let at = cells
                .windows(needle.len())
                .position(|window| window.iter().map(|(c, _)| *c).eq(needle.iter().copied()));
            if let Some(at) = at {
                break Some((line, cells[at].1, cells[at + needle.len() - 1].1));
            }
            line += if back { -1 } else { 1 };
        };
        let Some((line, from, to)) = hit else { return false };
        // A la vista, hacia el medio si hubo que mover.
        let visible = (-offset..=bottom - offset).contains(&line);
        if !visible {
            let wanted = (bottom / 2 - line).clamp(0, -top);
            self.term.scroll_display(Scroll::Delta(wanted - offset));
        }
        let mut selection =
            Selection::new(SelectionType::Simple, Point::new(Line(line), Column(from)), Side::Left);
        selection.update(Point::new(Line(line), Column(to)), Side::Right);
        self.term.selection = Some(selection);
        self.anchor = None;
        self.found = Some(line);
        true
    }

    /// Mueve la vista por lo ya escrito: positivo hacia atrás.
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// Vuelve la vista al final, donde se escribe.
    pub fn scroll_to_end(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// El título que el programa le puso a su terminal. El que la consola
    /// de Windows pone por su cuenta al arrancar no lo dijo el programa.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref().filter(|title| !is_program_path(title))
    }

    /// Si sonó la campana desde la última vez que se preguntó.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// Lo que el programa mandó a copiar al portapapeles.
    pub fn take_copied(&mut self) -> Vec<String> {
        std::mem::take(&mut self.copied)
    }
}

/// Si el título es la ruta de un programa de Windows (`C:\…\cmd.exe`, con
/// «Administrador: » delante si corre con privilegios): es lo que su consola
/// pone mientras el programa no dice otra cosa.
fn is_program_path(title: &str) -> bool {
    let Some(colon) = title.find(":\\").filter(|at| *at > 0) else {
        return false;
    };
    let Some((before, drive)) = title[..colon].split_at_checked(colon - 1) else {
        return false;
    };
    let from_a_drive = drive.chars().all(|c| c.is_ascii_alphabetic())
        && (before.is_empty() || before.ends_with(": "));
    let program = title.len() >= 4
        && title.get(title.len() - 4..).is_some_and(|end| end.eq_ignore_ascii_case(".exe"));
    from_a_drive && program
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_a_windows_console_gives_on_its_own_is_not_a_title() {
        for given in [
            r"C:\Windows\system32\cmd.EXE",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"Administrador: C:\Windows\System32\cmd.exe",
        ] {
            assert!(is_program_path(given), "{given}");
        }
        let said = [
            "proyecto · prueba",
            "✳ ordenar las pruebas",
            r"vim C:\notas.txt",
            "a: b.exe",
            "é:\\x.exe",
            "",
        ];
        for title in said {
            assert!(!is_program_path(title), "{title}");
        }
    }
}
