//! Dibuja la pantalla de un programa dentro de un panel de ratatui.

use crate::screen::Screen;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color as TermColor, NamedColor};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

/// Los colores con nombre se dejan con nombre: los pinta la terminal de
/// fuera con su tema, igual que al resto de mando.
fn color(color: TermColor) -> Color {
    match color {
        TermColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        TermColor::Indexed(index) => Color::Indexed(index),
        TermColor::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => Color::Black,
            NamedColor::Red | NamedColor::DimRed => Color::Red,
            NamedColor::Green | NamedColor::DimGreen => Color::Green,
            NamedColor::Yellow | NamedColor::DimYellow => Color::Yellow,
            NamedColor::Blue | NamedColor::DimBlue => Color::Blue,
            NamedColor::Magenta | NamedColor::DimMagenta => Color::Magenta,
            NamedColor::Cyan | NamedColor::DimCyan => Color::Cyan,
            NamedColor::White | NamedColor::DimWhite => Color::Gray,
            NamedColor::BrightBlack => Color::DarkGray,
            NamedColor::BrightRed => Color::LightRed,
            NamedColor::BrightGreen => Color::LightGreen,
            NamedColor::BrightYellow => Color::LightYellow,
            NamedColor::BrightBlue => Color::LightBlue,
            NamedColor::BrightMagenta => Color::LightMagenta,
            NamedColor::BrightCyan => Color::LightCyan,
            NamedColor::BrightWhite => Color::White,
            _ => Color::Reset,
        },
    }
}

fn modifiers(flags: Flags) -> Modifier {
    let pairs = [
        (Flags::BOLD, Modifier::BOLD),
        (Flags::ITALIC, Modifier::ITALIC),
        (Flags::DIM, Modifier::DIM),
        (Flags::ALL_UNDERLINES, Modifier::UNDERLINED),
        (Flags::INVERSE, Modifier::REVERSED),
        (Flags::HIDDEN, Modifier::HIDDEN),
        (Flags::STRIKEOUT, Modifier::CROSSED_OUT),
    ];
    pairs
        .into_iter()
        .filter(|(flag, _)| flags.intersects(*flag))
        .fold(Modifier::empty(), |all, (_, modifier)| all | modifier)
}

/// Dibuja lo que cabe de la pantalla en `area`. Devuelve dónde queda el
/// cursor del programa, si lo muestra y cae dentro.
pub fn render(screen: &Screen, area: Rect, buf: &mut Buffer) -> Option<Position> {
    let content = screen.content();
    let offset = content.display_offset as i32;
    let selection = content.selection;
    for cell in content.display_iter {
        let (Ok(row), Ok(col)) =
            (u16::try_from(cell.point.line.0 + offset), u16::try_from(cell.point.column.0))
        else {
            continue;
        };
        if row >= area.height || col >= area.width {
            continue;
        }
        let Some(target) = buf.cell_mut((area.x + col, area.y + row)) else {
            continue;
        };
        target.reset();
        // La segunda mitad de un carácter ancho la ocupa el primero.
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let mut symbol = String::from(cell.c);
        symbol.extend(cell.zerowidth().into_iter().flatten());
        target.set_symbol(&symbol);
        let mut marks = modifiers(cell.flags);
        // Lo seleccionado va invertido; si ya lo estaba, al derecho.
        if selection.is_some_and(|range| range.contains(cell.point)) {
            marks.toggle(Modifier::REVERSED);
        }
        target.set_style(Style::new().fg(color(cell.fg)).bg(color(cell.bg)).add_modifier(marks));
    }
    let (col, row) = screen.cursor()?;
    (col < area.width && row < area.height).then(|| Position::new(area.x + col, area.y + row))
}
