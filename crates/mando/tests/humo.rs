//! Humo: que mando arranca y hace lo básico en el sistema donde se compila,
//! Linux o Windows. Corre `mando` de verdad dentro de una terminal emulada,
//! en carpetas aparte y con un agente de mentira: no toca las sesiones, la
//! configuración ni las ventanas de nadie.

use mando_core::host::TerminalHost;
use mando_hosts::panes::PaneHost;
use mando_term::screen::Screen;
use mando_term::{Terminal, keys};
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Holgado: en Windows, arrancar una consola y PowerShell tarda.
const SOON: Duration = Duration::from_secs(40);
const F2: &str = "\x1bOQ";

const MANDO: &str = env!("CARGO_BIN_EXE_mando");

/// Un agente que dice que está listo y repite lo que se le escribe.
fn fake_agent() -> (&'static str, &'static str) {
    match cfg!(windows) {
        true => (
            "claude.cmd",
            "@echo off\r\necho agente falso listo\r\n:otra\r\nset \"line=\"\r\nset /p line=\r\n\
             if not defined line exit /b\r\necho eco: %line%\r\ngoto otra\r\n",
        ),
        false => (
            "claude",
            "#!/bin/sh\necho 'agente falso listo'\nwhile read line; do echo \"eco: $line\"; done\n",
        ),
    }
}

/// Un programa corto que espera dos renglones y contesta el primero.
fn script() -> Vec<&'static str> {
    match cfg!(windows) {
        true => vec!["cmd", "/v:on", "/c", "echo listo& set /p x=& echo vino: !x!& set /p y="],
        false => vec!["sh", "-c", "printf 'listo\\n'; read x; echo \"vino: $x\"; read y"],
    }
}

struct World {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    panes: PaneHost,
}

impl World {
    /// Carpetas aparte para todo, con esa shell para lanzar al agente
    /// (vacío: la que mando elija en este sistema).
    fn new(shell: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["bin", "home", "data", "config"] {
            std::fs::create_dir_all(path(name)).unwrap();
        }
        let (name, text) = fake_agent();
        let agent = path("bin").join(name);
        std::fs::write(&agent, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut config = format!("roots = [{:?}]\nignore = []\n\n[terminal]\n", dir.path());
        config.push_str("host = \"mando\"\n");
        if !shell.is_empty() {
            config.push_str(&format!("shell = {shell:?}\n"));
        }
        std::fs::write(path("config").join("config.toml"), config).unwrap();

        let mut search = vec![path("bin")];
        search.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
        let search = std::env::join_paths(search).unwrap().to_string_lossy().into_owned();
        let var = |name: &str, value: PathBuf| (name.to_string(), value.display().to_string());
        let mut env = vec![
            // La carpeta personal, como la busca cada sistema.
            var("HOME", path("home")),
            var("USERPROFILE", path("home")),
            var("XDG_CONFIG_HOME", path("home").join(".config")),
            var("XDG_DATA_HOME", path("home").join(".local").join("share")),
            // Donde cada agente guardaría lo suyo, por si quien corre la
            // prueba las tiene cambiadas.
            var("CLAUDE_CONFIG_DIR", path("home").join(".claude")),
            var("CODEX_HOME", path("home").join(".codex")),
            var("GEMINI_CLI_HOME", path("home")),
            var("MANDO_DATA_DIR", path("data")),
            var("MANDO_CONFIG_DIR", path("config")),
            ("PATH".to_string(), search),
            ("MANDO_KITTY_ONLY".to_string(), "1".to_string()),
            // Ninguna prueba pregunta a la red por versiones nuevas.
            ("MANDO_UPDATE_URL".to_string(), "file:///no-existe".to_string()),
        ];
        if cfg!(unix) {
            env.push(("SHELL".to_string(), "/bin/sh".to_string()));
        }
        let panes = PaneHost::at(path("data").join("run"), PathBuf::from(MANDO));
        World { dir, env, panes }
    }

    /// Corre `mando` con esos argumentos, como lo haría un guion: leyendo
    /// todo lo que diga. Si lo que mando lance se quedara con su salida,
    /// esa lectura no terminaría nunca: aquí falla en vez de colgarse.
    fn mando(&self, args: &[&str]) -> Output {
        let child = Command::new(MANDO)
            .args(args)
            .envs(self.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
            // Por si la prueba la corre un agente que hace una tarea.
            .env_remove("MANDO_TASK")
            .env_remove("CODEX_THREAD_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        match result.recv_timeout(SOON) {
            Ok(output) => output.unwrap(),
            Err(_) => panic!(
                "`mando {}` no terminó, o algo que lanzó se quedó con su salida",
                args.join(" ")
            ),
        }
    }

    /// `mando` con esos argumentos dentro de una terminal emulada.
    fn terminal(&self, args: &[&str]) -> Terminal {
        let argv: Vec<String> =
            std::iter::once(MANDO).chain(args.iter().copied()).map(String::from).collect();
        Terminal::spawn_with(&argv, None, &self.env, 120, 30).unwrap()
    }
}

impl Drop for World {
    /// Lo que quede corriendo se cierra, pase lo que pase en la prueba.
    fn drop(&mut self) {
        for window in self.panes.list().unwrap_or_default() {
            let _ = self.panes.close(window.window);
        }
    }
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn shows(outer: &mut Terminal, needle: &str) -> bool {
    outer.wait_for(SOON, |screen: &Screen| screen.text().contains(needle))
}

fn press(outer: &mut Terminal, keys: &str) {
    outer.send(keys.as_bytes()).unwrap();
}

/// Espera a que el programa de esa terminal termine y dice con qué código.
/// La consola de Windows no avisa por la tubería de que terminó: se pregunta.
fn ended(outer: &mut Terminal) -> Option<u32> {
    let end = Instant::now() + SOON;
    while Instant::now() < end {
        outer.wait_for(Duration::from_millis(100), |_| false);
        if let Some(code) = outer.exit_code() {
            return Some(code);
        }
    }
    None
}

#[test]
fn the_command_line_answers() {
    let world = World::new("");
    let version = world.mando(&["--version"]);
    assert!(version.status.success() && said(&version).starts_with("mando "), "{}", said(&version));

    let listed = world.mando(&["ls"]);
    assert!(listed.status.success(), "{}", said(&listed));

    let doctor = world.mando(&["doctor"]);
    assert!(doctor.status.success(), "{}", said(&doctor));
    assert!(said(&doctor).contains("agentes"), "{}", said(&doctor));
    // El agente de mentira está en PATH: lo encuentra con el nombre que
    // lleve en este sistema.
    let agent = world.dir.path().join("bin").join(fake_agent().0).display().to_string();
    let found = said(&doctor).to_lowercase().contains(&agent.to_lowercase());
    assert!(found, "falta {agent} en:\n{}", said(&doctor));

    // Lo que `setup` haría, sin hacerlo.
    let setup = world.mando(&["setup", "--dry-run"]);
    assert!(setup.status.success(), "{}", said(&setup));
    assert!(
        said(&setup).contains("haría") && said(&setup).contains("vigilante"),
        "{}",
        said(&setup)
    );
    let left: Vec<_> =
        std::fs::read_dir(world.dir.path().join("home")).unwrap().flatten().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_program_runs_inside_mando_and_what_is_typed_reaches_it() {
    let world = World::new("");
    let mut args = vec!["term", "--"];
    args.extend(script());
    let mut outer = world.terminal(&args);
    assert!(shows(&mut outer, "listo"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("mando · embebida"), "{}", outer.screen.text());

    press(&mut outer, "hola\r");
    assert!(shows(&mut outer, "vino: hola"), "{}", outer.screen.text());

    // F12 es de mando: sale y devuelve la terminal.
    outer.input(&keys::press(KeyCode::F(12), KeyModifiers::NONE), (0, 0)).unwrap();
    assert_eq!(ended(&mut outer), Some(0), "{}", outer.screen.text());
}

/// Una sesión nueva, pedida desde otra terminal, se abre dentro de la
/// ventana de mando; se le escribe, y sigue viva al cerrar la ventana.
fn a_session_lives_inside_the_window(shell: &str) {
    let world = World::new(shell);
    let home = world.dir.path().join("home");
    let mut outer = world.terminal(&["ventana"]);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());

    let out = world.mando(&["new", &home.display().to_string()]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "desde fuera\r");
    assert!(shows(&mut outer, "eco: desde fuera"), "{}", outer.screen.text());
    assert_eq!(world.panes.list().unwrap().len(), 1);

    // Salir de mando: a la barra, `q` y confirmar.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    press(&mut outer, "q");
    assert!(shows(&mut outer, "¿salir de mando?"), "{}", outer.screen.text());
    press(&mut outer, "s");
    assert_eq!(ended(&mut outer), Some(0), "{}", outer.screen.text());

    // Lo abierto no dependía de la ventana.
    let open = world.panes.list().unwrap();
    assert_eq!(open.len(), 1, "{open:#?}");
    let text = world.panes.read_text(open[0].window, false).unwrap();
    assert!(text.contains("eco: desde fuera"), "{text}");
}

#[test]
fn a_session_lives_inside_the_window_with_the_shell_of_this_system() {
    a_session_lives_inside_the_window("");
}

/// En Windows, además de PowerShell (la de arriba), con `cmd`.
#[cfg(windows)]
#[test]
fn a_session_lives_inside_the_window_with_cmd() {
    a_session_lives_inside_the_window("cmd");
}

#[test]
fn a_task_is_opened_delivered_and_received() {
    let mut world = World::new("");
    let made = world.mando(&["lanzar", "-a", "claude", "mira \"esto\" y 'aquello'"]);
    assert!(made.status.success() && said(&made).contains("tarea 1"), "{}", said(&made));
    // Está abierta en su panel, sin que nadie tuviera que mostrarla.
    let panes = world.panes.list().unwrap();
    assert_eq!(panes.iter().filter(|w| w.tag.as_deref() == Some("tarea:1")).count(), 1);
    let brief = world.mando(&["tarea", "1", "--encargo"]);
    assert!(said(&brief).contains("mira \"esto\" y 'aquello'"), "{}", said(&brief));
    // El agente no dice qué sesión corre: que siga ahí basta para no darla
    // por perdida.
    let start = Instant::now();
    let ready = |w: &World| {
        let screen = w.mando(&["tarea", "1", "--pantalla"]);
        said(&screen).contains("agente falso listo")
    };
    while !ready(&world) {
        assert!(start.elapsed() < SOON, "{}", said(&world.mando(&["tarea", "1", "--pantalla"])));
        std::thread::sleep(Duration::from_millis(100));
    }
    world.env.push(("MANDO_TASK_GRACE_MS".to_string(), "1".to_string()));
    let state = said(&world.mando(&["tarea", "1"]));
    assert!(state.contains("trabajando"), "{state}");
    let done = world.mando(&["listo", "1", "todo bien"]);
    assert!(done.status.success(), "{}", said(&done));
    let got = world.mando(&["esperar", "1"]);
    assert!(said(&got).contains("todo bien"), "{}", said(&got));
}
