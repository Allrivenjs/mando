//! Los paneles embebidos, con el guardián de verdad (`mando hold`): abrir
//! uno, hablarle desde otro proceso y cerrarlo.

use mando_core::host::{OpenRequest, TerminalHost, WindowRef};
use mando_core::proc;
use mando_hosts::panes::PaneHost;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SOON: Duration = Duration::from_secs(5);

fn until(mut ready: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + SOON;
    while Instant::now() < end {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Cierra el panel al salir de la prueba, falle o no.
struct Closing<'a>(&'a PaneHost, WindowRef);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let _ = self.0.close(self.1);
    }
}

/// El comando de una prueba: un guion de sh o, en Windows, de cmd.
fn script(unix: &str, windows: &str) -> Vec<String> {
    match cfg!(windows) {
        true => ["cmd", "/v:on", "/c", windows].map(String::from).to_vec(),
        false => ["sh", "-c", unix].map(String::from).to_vec(),
    }
}

fn request(dir: &Path, argv: Vec<String>, keep_focus: bool) -> OpenRequest {
    OpenRequest {
        cwd: dir.to_path_buf(),
        argv,
        title: "proyecto · prueba".into(),
        group: Some("casa".into()),
        tag: Some("claude:abc".into()),
        placement: Default::default(),
        keep_focus,
        env: Vec::new(),
    }
}

#[test]
fn a_panel_runs_on_its_own_and_any_process_can_reach_it() {
    let dir = tempfile::tempdir().unwrap();
    let host = PaneHost::at(dir.path().join("run"), PathBuf::from(env!("CARGO_BIN_EXE_mando")));
    let program = script(
        "echo \"panel $MANDO_PANE_HOST/$MANDO_PANE_ID\"; read x; echo \"vino: $x\"; read y",
        "echo panel %MANDO_PANE_HOST%/%MANDO_PANE_ID%& set /p x=& echo vino: !x!& set /p y=",
    );
    let window = host.open(&request(dir.path(), program, false)).unwrap().unwrap();
    let _closing = Closing(&host, window);

    assert!(host.owns(window) && host.reaches(window));
    // Se pidió con el foco: queda dicho qué panel mostrar, una vez.
    assert_eq!(host.take_want(), Some(window));
    assert_eq!(host.take_want(), None);

    let seen =
        |needle: &str| until(|| host.read_text(window, false).is_ok_and(|t| t.contains(needle)));
    assert!(seen(&format!("panel {}/1", window.host_pid)), "{:?}", host.read_text(window, false));

    let listed = host.list().unwrap();
    let [pane] = listed.as_slice() else { panic!("{listed:#?}") };
    assert_eq!(pane.window, window);
    assert_eq!(pane.title, "proyecto · prueba");
    assert_eq!(pane.tag.as_deref(), Some("claude:abc"));
    assert_eq!(pane.group.as_deref(), Some("casa"));
    assert_eq!(pane.cwd, dir.path());
    // El programa de dentro se reconoce como de ese panel, igual que uno
    // de una ventana de kitty se reconoce como de esa ventana.
    let inside = proc::info(pane.pid).unwrap();
    assert_eq!((inside.kitty_pid, inside.kitty_window), (Some(window.host_pid), Some(1)));

    // Así se escribe un «continúa»: el texto, que queda a la vista en la
    // entrada del programa, y aparte el Enter.
    host.send_text(window, "desde fuera").unwrap();
    assert!(seen("desde fuera"), "{:?}", host.read_text(window, false));
    assert!(!host.read_text(window, false).unwrap().contains("vino:"));
    host.send_text(window, "\r").unwrap();
    assert!(seen("vino: desde fuera"), "{:?}", host.read_text(window, false));

    // Cerrarlo termina el programa y su guardián.
    host.close(window).unwrap();
    assert!(until(|| !host.owns(window) && !proc::alive(window.host_pid)));
    assert!(host.list().unwrap().is_empty());
}

#[test]
fn a_panel_whose_program_cannot_start_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let host = PaneHost::at(dir.path().join("run"), PathBuf::from(env!("CARGO_BIN_EXE_mando")));
    let req = request(dir.path(), vec!["/no/existe/este-programa".into()], true);
    let error = format!("{:#}", host.open(&req).unwrap_err());
    assert!(error.contains("este-programa"), "{error}");
    assert!(host.sockets().is_empty());
    assert_eq!(host.take_want(), None);
}

#[cfg(unix)]
#[test]
fn what_is_typed_into_a_program_that_hides_its_input_does_not_show() {
    // Es la señal con que «continúa» decide no pulsar Enter a ciegas: si lo
    // escrito no aparece, no cayó en una entrada de texto.
    let dir = tempfile::tempdir().unwrap();
    let host = PaneHost::at(dir.path().join("run"), PathBuf::from(env!("CARGO_BIN_EXE_mando")));
    let program = script("stty -echo; echo listo; read x; echo \"vino: $x\"; read y", "");
    let window = host.open(&request(dir.path(), program, true)).unwrap().unwrap();
    let _closing = Closing(&host, window);
    // Se pidió sin foco: no queda dicho que haya que mostrarlo.
    assert_eq!(host.take_want(), None);
    let seen =
        |needle: &str| until(|| host.read_text(window, false).is_ok_and(|t| t.contains(needle)));
    assert!(seen("listo"));
    host.send_text(window, "continua").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(!host.read_text(window, false).unwrap().contains("continua"));
    // Lo de atrás también se puede leer, entero.
    host.send_text(window, "\r").unwrap();
    assert!(seen("vino: continua"));
    assert!(host.read_text(window, true).unwrap().starts_with("listo"));
}
