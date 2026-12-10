//! Terminales embebidas: mando es dueño del PTY de un programa, interpreta
//! lo que escribe y lo dibuja en un panel suyo, en vez de pedirle a otra
//! terminal que lo muestre en una ventana aparte.

pub mod hold;
pub mod keys;
pub mod pty;
mod replay;
pub mod screen;
pub mod view;
pub mod wire;

pub use alacritty_terminal::term::TermMode;

use anyhow::Result;
use pty::Pty;
use ratatui::crossterm::event::Event;
use screen::Screen;
use std::path::Path;
use std::time::{Duration, Instant};

/// Cada cuánto se vuelve a mirar mientras se espera algo en la pantalla.
const WAIT_STEP: Duration = Duration::from_millis(10);

/// Un programa corriendo dentro de mando: su PTY y su pantalla.
pub struct Terminal {
    pub screen: Screen,
    pty: Pty,
}

impl Terminal {
    pub fn spawn(argv: &[String], cwd: Option<&Path>, cols: u16, rows: u16) -> Result<Terminal> {
        Terminal::spawn_with(argv, cwd, &[], cols, rows)
    }

    /// Lo mismo, con variables de entorno de más para el programa.
    pub fn spawn_with(
        argv: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
    ) -> Result<Terminal> {
        Ok(Terminal {
            screen: Screen::new(cols, rows),
            pty: Pty::spawn(argv, cwd, env, cols, rows)?,
        })
    }

    /// Interpreta lo que el programa haya escrito y le contesta lo que
    /// pregunte. Devuelve si la pantalla pudo cambiar.
    pub fn pump(&mut self) -> bool {
        let mut changed = self.screen.tick();
        for chunk in self.pty.read() {
            changed = true;
            let reply = self.screen.feed(&chunk);
            if !reply.is_empty() {
                // Si ya terminó no hay a quién contestarle.
                let _ = self.pty.write(&reply);
            }
        }
        changed
    }

    /// Le escribe al programa tal cual, y vuelve la vista al final.
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.screen.scroll_to_end();
        self.pty.write(bytes)
    }

    /// Le pasa una tecla, un pegado o el ratón, en la forma que pidió.
    pub fn input(&mut self, event: &Event, origin: (u16, u16)) -> Result<()> {
        let bytes = keys::encode(event, self.screen.mode(), origin);
        self.send(&bytes)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        if (cols, rows) == self.screen.size() || cols == 0 || rows == 0 {
            return Ok(());
        }
        self.screen.resize(cols, rows);
        self.pty.resize(cols, rows)
    }

    /// El programa terminó y ya se leyó todo lo que escribió.
    pub fn closed(&self) -> bool {
        self.pty.closed()
    }

    pub fn pid(&self) -> Option<u32> {
        self.pty.pid()
    }

    pub fn exit_code(&mut self) -> Option<u32> {
        self.pty.exit_code()
    }

    /// Espera a que la pantalla cumpla algo, hasta `timeout`. Sirve para
    /// comprobar que algo escrito quedó a la vista antes de seguir.
    pub fn wait_for(&mut self, timeout: Duration, mut ready: impl FnMut(&Screen) -> bool) -> bool {
        let end = Instant::now() + timeout;
        loop {
            self.pump();
            if ready(&self.screen) {
                return true;
            }
            if Instant::now() >= end || self.closed() {
                return false;
            }
            std::thread::sleep(WAIT_STEP);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::{Position, Rect};
    use ratatui::style::Color;

    const SOON: Duration = Duration::from_secs(5);

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    #[cfg(unix)]
    fn installed(program: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
    }

    fn text(reply: &[u8]) -> String {
        String::from_utf8_lossy(reply).replace('\x1b', "ESC")
    }

    #[test]
    fn the_screen_answers_what_programs_ask_a_terminal() {
        let mut screen = Screen::new(40, 10);
        // Dónde está el cursor y qué terminal es.
        assert_eq!(text(&screen.feed(b"ab\x1b[6n")), "ESC[1;3R");
        assert!(text(&screen.feed(b"\x1b[c")).starts_with("ESC[?"));
        // De qué color es el fondo: con eso eligen tema claro u oscuro.
        screen.set_colors(screen::Colors { fg: (1, 2, 3), bg: (0x10, 0x20, 0x30) });
        assert_eq!(text(&screen.feed(b"\x1b]11;?\x07")), "ESC]11;rgb:1010/2020/3030\x07");
        // El teclado moderno (shift+enter distinto de enter): se puede
        // activar y preguntar.
        assert_eq!(text(&screen.feed(b"\x1b[?u")), "ESC[?0u");
        screen.feed(b"\x1b[>1u");
        assert!(screen.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert_eq!(text(&screen.feed(b"\x1b[?u")), "ESC[?1u");
        // Pegado marcado, ratón, foco y título.
        screen.feed(b"\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b]2;mi sesion\x07");
        let mode = screen.mode();
        assert!(mode.contains(TermMode::BRACKETED_PASTE | TermMode::SGR_MOUSE));
        assert!(mode.contains(TermMode::FOCUS_IN_OUT) && keys::wants_mouse(mode));
        assert_eq!(screen.title(), Some("mi sesion"));
        // Lo que la consola de Windows pone sola no cuenta como título.
        screen.feed(b"\x1b]0;C:\\Windows\\system32\\cmd.EXE\x07");
        assert_eq!(screen.title(), None);
    }

    #[test]
    fn a_block_update_shows_all_at_once() {
        // Los agentes redibujan en bloque para que no parpadee: nada se ve
        // hasta que el bloque cierra.
        let mut screen = Screen::new(40, 4);
        screen.feed(b"antes\r\n\x1b[?2026hdurante");
        assert_eq!(screen.lines()[..2], ["antes", ""]);
        screen.feed(b"\x1b[?2026l");
        assert_eq!(screen.lines()[..2], ["antes", "durante"]);
        // Y dice que lo sabe hacer a quien pregunta.
        assert_eq!(text(&screen.feed(b"\x1b[?2026$p")), "ESC[?2026;2$y");
    }

    #[test]
    fn the_screen_is_drawn_inside_a_panel_next_to_other_things() {
        let mut screen = Screen::new(30, 6);
        screen.feed("hola\r\n\x1b[31;1mrojo\x1b[0m y 日本\r\n> ".as_bytes());
        let mut buf = Buffer::empty(Rect::new(0, 0, 50, 8));
        buf.set_string(0, 0, "barra de sesiones", ratatui::style::Style::new());
        let area = Rect::new(20, 1, 30, 6);
        let cursor = view::render(&screen, area, &mut buf);
        let row = |y: u16| (0..50).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        assert!(row(0).starts_with("barra de sesiones"));
        assert_eq!(row(1).trim_end(), format!("{}hola", " ".repeat(20)));
        // Un carácter ancho ocupa dos celdas: la segunda queda vacía.
        assert!(row(2).contains("rojo y 日 本"), "{:?}", row(2));
        // Los colores con nombre siguen con nombre: los pinta el tema de fuera.
        assert_eq!(buf[(20, 2)].fg, Color::Red);
        assert!(buf[(20, 2)].modifier.contains(ratatui::style::Modifier::BOLD));
        assert_eq!(buf[(24, 2)].fg, Color::Reset);
        // El cursor queda donde el programa lo dejó, ya en coordenadas de fuera.
        assert_eq!(cursor, Some(Position::new(22, 3)));
    }

    #[test]
    fn keys_reach_the_program_the_way_it_asked_for_them() {
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        let none = KeyModifiers::NONE;
        let plain = TermMode::empty();
        assert_eq!(keys::encode(&key(KeyCode::Char('a'), none), plain, (0, 0)), b"a");
        assert_eq!(keys::encode(&key(KeyCode::Enter, none), plain, (0, 0)), b"\r");
        assert_eq!(
            keys::encode(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), plain, (0, 0)),
            [3]
        );
        assert_eq!(keys::encode(&key(KeyCode::Up, none), plain, (0, 0)), b"\x1b[A");
        assert_eq!(keys::encode(&key(KeyCode::Up, none), TermMode::APP_CURSOR, (0, 0)), b"\x1bOA");
        // Con el teclado moderno, shift+enter deja de ser un enter más.
        let modern = TermMode::DISAMBIGUATE_ESC_CODES;
        let shift_enter = key(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(keys::encode(&shift_enter, modern, (0, 0)), b"\x1b[13;2u");
        assert_eq!(keys::encode(&key(KeyCode::Char('a'), none), modern, (0, 0)), b"a");
        // Soltar una tecla no se avisa si no se pidió.
        let release =
            Event::Key(KeyEvent::new_with_kind(KeyCode::Char('a'), none, KeyEventKind::Release));
        assert!(keys::encode(&release, modern, (0, 0)).is_empty());

        // Pegar: marcado si lo pidió, y sin nada que pueda cerrar la marca.
        let pasted = Event::Paste("uno\ndos\x1b[201~".into());
        assert_eq!(keys::encode(&pasted, plain, (0, 0)), b"uno\rdos\x1b[201~");
        assert_eq!(
            keys::encode(&pasted, TermMode::BRACKETED_PASTE, (0, 0)),
            b"\x1b[200~uno\ndos[201~\x1b[201~"
        );

        // El ratón, solo si lo pidió, y en las coordenadas de su panel.
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 25,
            row: 4,
            modifiers: none,
        });
        assert!(keys::encode(&click, plain, (20, 1)).is_empty());
        let asked = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(keys::encode(&click, asked, (20, 1)), b"\x1b[<0;6;4M");
        // Un clic fuera de su panel no es suyo.
        assert!(keys::encode(&click, asked, (30, 1)).is_empty());
        assert_eq!(keys::encode(&Event::FocusGained, TermMode::FOCUS_IN_OUT, (0, 0)), b"\x1b[I");
        assert!(keys::encode(&Event::FocusGained, plain, (0, 0)).is_empty());
    }

    /// El comando de una prueba: un guion de sh o, en Windows, de cmd.
    fn script(unix: &str, windows: &str) -> Vec<String> {
        match cfg!(windows) {
            true => argv(&["cmd", "/v:on", "/c", windows]),
            false => argv(&["sh", "-c", unix]),
        }
    }

    #[test]
    fn a_shell_runs_inside_and_what_is_typed_reaches_it() {
        let command = script("read x; echo \"vino: $x\"", "set /p x=& echo vino: !x!");
        let mut term = Terminal::spawn(&command, None, 40, 6).unwrap();
        assert!(term.pid().is_some());
        for c in "hola".chars() {
            term.input(&keys::press(KeyCode::Char(c), KeyModifiers::NONE), (0, 0)).unwrap();
        }
        term.input(&keys::press(KeyCode::Enter, KeyModifiers::NONE), (0, 0)).unwrap();
        assert!(term.wait_for(SOON, |s| s.text().contains("vino: hola")), "{}", term.screen.text());
        // Al terminar el programa, el panel lo sabe. La consola de Windows
        // no avisa al cerrarse la salida: ahí se sabe por el código.
        term.wait_for(SOON, |_| false);
        if cfg!(unix) {
            assert!(term.closed());
        }
        assert_eq!(term.exit_code(), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn the_program_sees_the_size_of_its_panel_and_its_changes() {
        let script = "stty size; read x; stty size; read x";
        let mut term = Terminal::spawn(&argv(&["sh", "-c", script]), None, 50, 12).unwrap();
        assert!(term.wait_for(SOON, |s| s.text().contains("12 50")), "{}", term.screen.text());
        term.resize(33, 9).unwrap();
        assert_eq!(term.screen.size(), (33, 9));
        term.send(b"\r").unwrap();
        assert!(term.wait_for(SOON, |s| s.text().contains("9 33")), "{}", term.screen.text());
    }

    /// Un programa de pantalla completa de verdad, manejado de punta a punta.
    #[cfg(unix)]
    #[test]
    fn a_full_screen_editor_works_inside_a_panel() {
        if !installed("vim") {
            eprintln!("sin vim: no se prueba");
            return;
        }
        let command = argv(&["vim", "-u", "NONE", "-i", "NONE", "-N", "-n"]);
        let mut term = Terminal::spawn(&command, None, 60, 16).unwrap();
        assert!(term.wait_for(SOON, |s| s.lines()[1] == "~"), "{}", term.screen.text());
        assert!(term.screen.mode().contains(TermMode::ALT_SCREEN));

        let key = |term: &mut Terminal, code| {
            term.input(&keys::press(code, KeyModifiers::NONE), (0, 0)).unwrap();
        };
        let type_in = |term: &mut Terminal, text: &str| {
            for c in text.chars() {
                term.input(&keys::press(KeyCode::Char(c), KeyModifiers::NONE), (0, 0)).unwrap();
            }
        };
        key(&mut term, KeyCode::Char('i'));
        type_in(&mut term, "hola mundo");
        key(&mut term, KeyCode::Enter);
        type_in(&mut term, "segunda");
        key(&mut term, KeyCode::Esc);
        assert!(
            term.wait_for(SOON, |s| s.lines()[..2] == ["hola mundo", "segunda"]),
            "{}",
            term.screen.text()
        );
        // Las flechas llegan en la forma que vim pide: sube un renglón.
        key(&mut term, KeyCode::Up);
        assert!(term.wait_for(SOON, |s| s.cursor().is_some_and(|(_, row)| row == 0)));

        // Achicar el panel: vim se entera y se redibuja a ese tamaño.
        term.resize(40, 8).unwrap();
        // Si vim contesta antes de redibujarse por el cambio de tamaño, el
        // redibujo borra la respuesta: se le pregunta hasta que quede.
        let answered = (0..5).any(|_| {
            type_in(&mut term, ":set lines?");
            key(&mut term, KeyCode::Enter);
            term.wait_for(Duration::from_secs(1), |s| s.lines()[7].contains("lines=8"))
        });
        assert!(answered, "{}", term.screen.text());
        assert_eq!(term.screen.lines().len(), 8);

        // Y se dibuja dentro de un panel, con el cursor en su sitio.
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 10));
        let cursor = view::render(&term.screen, Rect::new(30, 1, 40, 8), &mut buf);
        let row = |y: u16| (30..70).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        assert_eq!(row(1).trim_end(), "hola mundo");
        assert!(cursor.is_some_and(|at| at.x >= 30 && at.y == 1), "{cursor:?}");

        type_in(&mut term, ":q!");
        key(&mut term, KeyCode::Enter);
        term.wait_for(SOON, |_| false);
        assert!(term.closed());
    }
}
