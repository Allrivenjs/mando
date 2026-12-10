//! `mando term`: un programa corriendo dentro de mando, en un panel suyo,
//! al lado de una franja propia. Es la prueba de la terminal embebida: mando
//! es dueño del PTY y de la pantalla, en vez de pedirle a kitty otra ventana.

use anyhow::Result;
use mando_term::{TermMode, Terminal, keys, view};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::supports_keyboard_enhancement;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::{DefaultTerminal, Frame};
use std::time::Duration;

/// Columnas de la franja de mando, a la izquierda del programa.
const STRIP: u16 = 26;
/// Con menos columnas que estas, el programa ocupa todo.
const STRIP_FROM: u16 = 60;
/// Cada cuánto se mira si el programa escribió algo.
const TICK: Duration = Duration::from_millis(12);
/// Renglones que mueve la rueda.
const WHEEL: i32 = 3;
/// La tecla que es de mando y no llega al programa: salir.
const QUIT: KeyCode = KeyCode::F(12);

/// Dónde se dibuja el programa dentro de la pantalla.
fn pane_of(area: Rect) -> Rect {
    match area.width >= STRIP_FROM {
        true => Rect { x: area.x + STRIP + 1, width: area.width - STRIP - 1, ..area },
        false => area,
    }
}

fn draw(frame: &mut Frame, term: &Terminal, argv: &[String]) -> Rect {
    let area = frame.area();
    let pane = pane_of(area);
    if pane.x > area.x {
        let room = usize::from(STRIP).saturating_sub(2);
        let cut = |text: String| text.chars().take(room).collect::<String>();
        let lines = vec![
            Line::styled(" mando · embebida", Style::new().add_modifier(Modifier::BOLD)),
            Line::default(),
            Line::from(" corre dentro:"),
            Line::from(format!(" {}", cut(argv.join(" ")))),
            Line::from(format!(" {}", cut(term.screen.title().unwrap_or_default().to_string()))),
            Line::default(),
            Line::from(" F12    salir"),
            Line::from(" rueda  ver lo anterior"),
        ];
        frame.render_widget(Paragraph::new(lines), Rect { width: STRIP, ..area });
        for y in area.y..area.bottom() {
            if let Some(cell) = frame.buffer_mut().cell_mut((area.x + STRIP, y)) {
                cell.set_symbol("│").set_style(Style::new().fg(Color::DarkGray));
            }
        }
    }
    if let Some(cursor) = view::render(&term.screen, pane, frame.buffer_mut()) {
        frame.set_cursor_position(cursor);
    }
    pane
}

/// La rueda: al programa si pidió el ratón; como flechas si está a pantalla
/// completa (un paginador); si no, mueve lo ya escrito.
fn wheel(term: &mut Terminal, event: &Event, lines: i32, pane: Rect) -> Result<()> {
    let mode = term.screen.mode();
    if keys::wants_mouse(mode) {
        return term.input(event, (pane.x, pane.y));
    }
    if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let arrow = if lines > 0 { KeyCode::Up } else { KeyCode::Down };
        for _ in 0..lines.unsigned_abs() {
            term.input(&keys::press(arrow, KeyModifiers::NONE), (pane.x, pane.y))?;
        }
        return Ok(());
    }
    term.screen.scroll(lines);
    Ok(())
}

fn event_loop(terminal: &mut DefaultTerminal, argv: &[String]) -> Result<()> {
    let size = terminal.size()?;
    let mut pane = pane_of(Rect::new(0, 0, size.width, size.height));
    let mut term = Terminal::spawn(argv, None, pane.width, pane.height)?;
    let mut dirty = true;
    loop {
        dirty |= term.pump();
        if term.closed() {
            return Ok(());
        }
        if dirty {
            terminal.draw(|frame| pane = draw(frame, &term, argv))?;
            // Si cambió el tamaño de la pantalla, el programa se entera aquí.
            term.resize(pane.width, pane.height)?;
            dirty = false;
        }
        if !event::poll(TICK)? {
            continue;
        }
        // Todo lo que llegó junto se atiende antes de volver a dibujar.
        let mut together = Vec::new();
        while event::poll(Duration::ZERO)? {
            together.push(event::read()?);
        }
        for event in keys::batch(together, !keys::PASTE_IS_TOLD) {
            dirty = true;
            match &event {
                Event::Key(key) if key.code == QUIT => {
                    if key.kind == KeyEventKind::Press {
                        return Ok(());
                    }
                }
                // El tamaño nuevo le llega al programa antes que cualquier
                // tecla que venga detrás.
                Event::Resize(cols, rows) => {
                    pane = pane_of(Rect::new(0, 0, *cols, *rows));
                    term.resize(pane.width, pane.height)?;
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => wheel(&mut term, &event, WHEEL, pane)?,
                    MouseEventKind::ScrollDown => wheel(&mut term, &event, -WHEEL, pane)?,
                    _ if pane.contains(Position::new(mouse.column, mouse.row)) => {
                        term.input(&event, (pane.x, pane.y))?;
                    }
                    _ => {}
                },
                _ => term.input(&event, (pane.x, pane.y))?,
            }
        }
    }
}

/// Corre `argv` dentro de mando hasta que termine o se pulse F12.
pub fn run(argv: &[String]) -> Result<()> {
    let mut terminal = ratatui::init();
    let mut out = std::io::stdout();
    let _ = execute!(out, EnableMouseCapture, EnableFocusChange);
    // La consola de Windows no avisa de los pegados en bloque: allí se
    // juntan al leerlos (`keys::batch`).
    if keys::PASTE_IS_TOLD {
        let _ = execute!(out, EnableBracketedPaste);
    }
    // Con el teclado moderno de la terminal de fuera, shift+enter y compañía
    // llegan distinguibles y se le pueden pasar igual al programa.
    let modern = supports_keyboard_enhancement().unwrap_or(false);
    if modern {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
        let _ = execute!(out, PushKeyboardEnhancementFlags(flags));
    }
    let result = event_loop(&mut terminal, argv);
    if modern {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    if keys::PASTE_IS_TOLD {
        let _ = execute!(out, DisableBracketedPaste);
    }
    let _ = execute!(out, DisableFocusChange, DisableMouseCapture);
    ratatui::restore();
    result
}
