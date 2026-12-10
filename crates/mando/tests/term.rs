//! `mando term` de punta a punta y sin pantalla: mando corre dentro de una
//! terminal emulada (la misma pieza con que embebe), y dentro de mando corre
//! un programa. Lo que se "teclea" entra por fuera y tiene que llegar adentro.
//!
//! Por ahora solo en Unix: los programas de mentira son guiones de sh.
#![cfg(unix)]

use mando_term::screen::Screen;
use mando_term::{TermMode, Terminal, keys};
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use std::time::Duration;

const SOON: Duration = Duration::from_secs(10);
/// Donde empieza el panel del programa: la franja de mando y su borde.
const PANE_X: usize = 27;

fn mando(inner: &[&str]) -> Vec<String> {
    let head = [env!("CARGO_BIN_EXE_mando"), "term", "--"];
    head.iter().chain(inner).map(|part| part.to_string()).collect()
}

fn key(term: &mut Terminal, code: KeyCode) {
    term.input(&keys::press(code, KeyModifiers::NONE), (0, 0)).unwrap();
}

fn type_in(term: &mut Terminal, text: &str) {
    for c in text.chars() {
        key(term, KeyCode::Char(c));
    }
}

/// Lo que se ve en el panel del programa, renglón por renglón.
fn pane(term: &Terminal) -> Vec<String> {
    term.screen.lines().iter().map(|line| line.chars().skip(PANE_X).collect()).collect()
}

#[test]
fn a_program_runs_inside_mando_and_what_is_typed_reaches_it() {
    let script = "printf 'listo\\n'; read x; echo \"vino: $x\"; read y";
    let mut outer = Terminal::spawn(&mando(&["sh", "-c", script]), None, 90, 20).unwrap();
    let drawn = |s: &Screen| s.lines()[0].ends_with("listo");
    assert!(outer.wait_for(SOON, drawn), "{}", outer.screen.text());
    // La franja de mando a la izquierda y el programa a su derecha.
    let lines = outer.screen.lines();
    assert!(lines[0].starts_with(" mando · embebida"), "{lines:#?}");
    assert_eq!(pane(&outer)[0], "listo");
    assert!(lines[5].chars().nth(PANE_X - 1) == Some('│'), "{lines:#?}");
    // mando tomó la pantalla y pidió pegado marcado y el teclado moderno.
    let mode = outer.screen.mode();
    assert!(mode.contains(TermMode::ALT_SCREEN | TermMode::BRACKETED_PASTE), "{mode:?}");
    assert!(mode.contains(TermMode::DISAMBIGUATE_ESC_CODES), "{mode:?}");

    type_in(&mut outer, "hola");
    key(&mut outer, KeyCode::Enter);
    // Renglón 1: lo tecleado, que la terminal repite. Renglón 2: la respuesta.
    let answered = |s: &Screen| s.lines()[2].ends_with("│vino: hola");
    assert!(outer.wait_for(SOON, answered), "{}", outer.screen.text());

    // F12 es de mando: sale y devuelve la terminal.
    key(&mut outer, KeyCode::F(12));
    outer.wait_for(SOON, |_| false);
    assert!(outer.closed());
    assert_eq!(outer.exit_code(), Some(0));
}

#[test]
fn a_full_screen_editor_inside_mando_follows_the_window_size() {
    let has_vim = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("vim").is_file()));
    if !has_vim {
        eprintln!("sin vim: no se prueba");
        return;
    }
    let command = mando(&["vim", "-u", "NONE", "-i", "NONE", "-N", "-n"]);
    let mut outer = Terminal::spawn(&command, None, 90, 20).unwrap();
    assert!(outer.wait_for(SOON, |s| s.lines()[1].ends_with('~')), "{}", outer.screen.text());
    key(&mut outer, KeyCode::Char('i'));
    type_in(&mut outer, "dentro de mando");
    key(&mut outer, KeyCode::Esc);
    let typed = |s: &Screen| s.lines()[0].ends_with("dentro de mando");
    assert!(outer.wait_for(SOON, typed), "{}", outer.screen.text());
    assert_eq!(pane(&outer)[0], "dentro de mando");

    // La ventana se achica: mando le pasa el tamaño nuevo de su panel.
    outer.resize(70, 12).unwrap();
    // Un momento para que el cambio de tamaño llegue antes que las teclas,
    // como pasa con una persona.
    outer.wait_for(Duration::from_millis(300), |_| false);
    type_in(&mut outer, ":set columns? lines?");
    key(&mut outer, KeyCode::Enter);
    let resized = |s: &Screen| s.text().contains("columns=43");
    assert!(outer.wait_for(SOON, resized), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("lines=12"), "{}", outer.screen.text());

    type_in(&mut outer, ":q!");
    key(&mut outer, KeyCode::Enter);
    outer.wait_for(SOON, |_| false);
    assert!(outer.closed());
}
