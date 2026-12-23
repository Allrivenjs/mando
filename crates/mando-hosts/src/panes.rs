//! Los paneles de la ventana de mando: programas embebidos, cada uno con su
//! guardián (`mando hold`), al que se le habla por un socket.
//!
//! Como el guardián es un proceso aparte, cualquier mando los alcanza: la
//! ventana que los dibuja, el vigilante que escribe los «continúa» y los
//! comandos sueltos. Lo que solo sabe la ventana (cuál muestra, de qué
//! tamaño, en qué ventana de fuera corre) lo deja escrito en un archivo.

use anyhow::{Context, Result, bail};
use mando_core::config;
use mando_core::host::{Control, Gathered, HostWindow, OpenRequest, TerminalHost, WindowRef};
use mando_core::proc;
use mando_core::util::{detached, own_exe, which};
use mando_term::hold::{self, PANE_ID, kind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Cuánto se espera a que un guardián recién lanzado abra su panel.
const START_TIMEOUT: Duration = Duration::from_secs(5);
const START_STEP: Duration = Duration::from_millis(5);
/// Tamaño de un panel que se abre sin ventana que diga el suyo.
const DEFAULT_SIZE: (u16, u16) = (110, 32);
/// Donde queda dicho qué panel se pidió mostrar.
const WANT_FILE: &str = "want";
/// Donde la ventana deja dicho lo suyo.
const UI_FILE: &str = "ui";

/// Lo que la ventana de mando deja dicho de sí misma para los demás.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiState {
    pub pid: u32,
    /// La ventana de la terminal de fuera donde corre.
    pub outer: Option<WindowRef>,
    /// Columnas y renglones que les da a sus paneles.
    pub size: Option<(u16, u16)>,
    /// El guardián del panel que muestra.
    pub shown: Option<u32>,
}

fn pair<A: std::str::FromStr, B: std::str::FromStr>(value: &str) -> Option<(A, B)> {
    let (a, b) = value.split_once(',')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

impl UiState {
    fn encode(&self) -> String {
        let mut lines = vec![format!("pid={}", self.pid)];
        if let Some(outer) = self.outer {
            lines.push(format!("outer={},{}", outer.host_pid, outer.window_id));
        }
        if let Some((cols, rows)) = self.size {
            lines.push(format!("size={cols},{rows}"));
        }
        if let Some(shown) = self.shown {
            lines.push(format!("shown={shown}"));
        }
        lines.join("\n")
    }

    fn decode(text: &str) -> UiState {
        let mut state = UiState::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            match key {
                "pid" => state.pid = value.parse().unwrap_or(0),
                "outer" => {
                    state.outer =
                        pair(value).map(|(host_pid, window_id)| WindowRef { host_pid, window_id });
                }
                "size" => state.size = pair(value),
                "shown" => state.shown = value.parse().ok(),
                _ => {}
            }
        }
        state
    }

    /// Si esa ventana sigue corriendo.
    pub fn alive(&self) -> bool {
        self.pid > 0 && proc::alive(self.pid)
    }
}

/// Si este proceso cuelga de un servicio de la persona: lo que lance moriría
/// con él al reiniciarlo, salvo que se le dé un grupo propio.
fn in_service() -> bool {
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|cgroup| in_user_service(&cgroup))
}

/// Solo cuenta un servicio del systemd de la persona (`user@…`), que es a
/// quien se le puede pedir ese grupo: dentro de uno del sistema, como el que
/// corre las pruebas en un servidor, no hay a quién.
fn in_user_service(cgroup: &str) -> bool {
    cgroup
        .lines()
        .map(str::trim_end)
        .any(|line| line.contains("/user@") && line.ends_with(".service"))
}

pub struct PaneHost {
    dir: PathBuf,
    exe: Option<PathBuf>,
}

impl Default for PaneHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneHost {
    pub fn new() -> PaneHost {
        PaneHost { dir: config::run_dir(), exe: own_exe().ok() }
    }

    /// Con los sockets en `dir` y los guardianes lanzados con `exe`.
    pub fn at(dir: PathBuf, exe: PathBuf) -> PaneHost {
        PaneHost { dir, exe: Some(exe) }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Si esa ventana es un panel de estos, con su guardián a la vista.
    pub fn owns(&self, window: WindowRef) -> bool {
        window.window_id == PANE_ID && hold::socket_of(&self.dir, window.host_pid).exists()
    }

    fn socket(&self, window: WindowRef) -> Result<PathBuf> {
        if !self.owns(window) {
            bail!("ese panel ya no está (guardián {})", window.host_pid);
        }
        Ok(hold::socket_of(&self.dir, window.host_pid))
    }

    /// Olvida a un guardián que no contesta, si es que ya no está: borra lo
    /// que dejó. El que anotó un puerto (Windows) puede haber dejado su nota
    /// de un arranque anterior, con su número ahora en otro programa: ese
    /// tampoco está.
    pub fn forget_if_gone(&self, pid: u32, socket: &Path) {
        let stale_note = || socket.is_file() && !proc::argv(pid).iter().any(|arg| arg == "hold");
        if !proc::alive(pid) || stale_note() {
            let _ = std::fs::remove_file(socket);
        }
    }

    /// Los guardianes que hay, del más antiguo al más nuevo.
    pub fn sockets(&self) -> Vec<(u32, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let pid = hold::pid_of(&path)?;
                let born = entry.metadata().and_then(|m| m.modified()).ok();
                Some((born, pid, path))
            })
            .collect();
        found.sort();
        found.into_iter().map(|(_, pid, path)| (pid, path)).collect()
    }

    /// Lo que dejó dicho la ventana de mando, si hay una corriendo.
    pub fn ui(&self) -> Option<UiState> {
        self.last_ui().filter(UiState::alive)
    }

    /// Lo último que dejó dicho una ventana de mando, siga corriendo o no:
    /// qué mostraba y de qué tamaño eran sus paneles.
    pub fn last_ui(&self) -> Option<UiState> {
        let text = std::fs::read_to_string(self.dir.join(UI_FILE)).ok()?;
        Some(UiState::decode(&text))
    }

    fn last_size(&self) -> Option<(u16, u16)> {
        self.last_ui()?.size
    }

    /// Deja dicho lo de esta ventana.
    pub fn set_ui(&self, state: &UiState) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let fresh = self.dir.join(format!("{UI_FILE}.{}", std::process::id()));
        std::fs::write(&fresh, state.encode())?;
        std::fs::rename(&fresh, self.dir.join(UI_FILE))?;
        Ok(())
    }

    /// El panel que alguien pidió mostrar, una sola vez.
    pub fn take_want(&self) -> Option<WindowRef> {
        let path = self.dir.join(WANT_FILE);
        let text = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        let window = WindowRef { host_pid: text.trim().parse().ok()?, window_id: PANE_ID };
        Some(window).filter(|window| self.owns(*window))
    }

    /// Si hay un panel pedido que nadie ha mostrado todavía.
    pub fn has_want(&self) -> bool {
        self.dir.join(WANT_FILE).exists()
    }

    fn want(&self, window: WindowRef) -> Result<()> {
        let fresh = self.dir.join(format!("{WANT_FILE}.{}", std::process::id()));
        std::fs::write(&fresh, window.host_pid.to_string())?;
        std::fs::rename(&fresh, self.dir.join(WANT_FILE))?;
        Ok(())
    }

    /// El comando que lanza un guardián. Desde un servicio va en un grupo
    /// propio, para que reiniciar el servicio no se lleve lo que corre.
    fn launcher(&self, exe: &Path) -> Command {
        match which("systemd-run").filter(|_| in_service()) {
            Some(run) => {
                let mut cmd = Command::new(run);
                cmd.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(exe);
                cmd
            }
            None => Command::new(exe),
        }
    }
}

/// Cómo se abre una consola nueva en Windows con ese comando: `start`, que
/// usa la terminal por defecto del sistema. Su primer argumento entre
/// comillas es el título de la ventana: va vacío, y mando pone el suyo.
#[cfg(any(windows, test))]
fn start_args(req: &OpenRequest) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["/C".into(), "start".into(), "".into()];
    args.push("/D".into());
    args.push(req.cwd.clone().into());
    args.extend(req.argv.iter().map(std::ffi::OsString::from));
    args
}

impl TerminalHost for PaneHost {
    fn id(&self) -> &'static str {
        "mando"
    }

    fn control(&self) -> Control {
        match &self.exe {
            Some(_) => Control::Full,
            None => Control::Unavailable("no sé dónde está el ejecutable de mando".into()),
        }
    }

    fn gather(&self, _window: WindowRef) -> Result<Gathered> {
        Ok(Gathered::Here)
    }

    fn attach_side(
        &self,
        _window: WindowRef,
        _argv: &[String],
        _columns: u16,
    ) -> Result<WindowRef> {
        bail!("un panel de la ventana de mando ya tiene la barra al lado")
    }

    fn reaches(&self, window: WindowRef) -> bool {
        self.owns(window)
    }

    fn open(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        let exe = self.exe.as_deref().context("no sé dónde está el ejecutable de mando")?;
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("no se pudo crear {}", self.dir.display()))?;
        let (cols, rows) = self.last_size().unwrap_or(DEFAULT_SIZE);
        let mut cmd = self.launcher(exe);
        cmd.arg("hold").arg("--dir").arg(&self.dir).arg("--cwd").arg(&req.cwd);
        cmd.args(["--cols", &cols.to_string(), "--rows", &rows.to_string()]);
        cmd.arg("--title").arg(&req.title);
        if let Some(tag) = &req.tag {
            cmd.arg("--tag").arg(tag);
        }
        if let Some(group) = &req.group {
            cmd.arg("--group").arg(group);
        }
        cmd.arg("--").args(&req.argv);
        if let Some(name) = config::instance() {
            cmd.env(config::ENV_INSTANCE, name);
        }
        // Lo que se abre desde una tarea no es esa tarea.
        cmd.env_remove(mando_core::task::ENV_TASK);
        cmd.envs(req.env.iter().map(|(name, value)| (name, value)));
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        detached(&mut cmd);
        let mut child = cmd.spawn().context("no se pudo lanzar el guardián del panel")?;
        let pid = child.id();
        let socket = hold::socket_of(&self.dir, pid);
        let failure = self.dir.join(format!("{pid}.err"));
        let end = Instant::now() + START_TIMEOUT;
        while !socket.exists() {
            if let Ok(why) = std::fs::read_to_string(&failure) {
                let _ = std::fs::remove_file(&failure);
                let _ = child.wait();
                bail!("{}", why.trim());
            }
            if let Ok(Some(status)) = child.try_wait() {
                bail!("el guardián del panel terminó sin abrirlo ({status})");
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                bail!("el guardián del panel no respondió");
            }
            std::thread::sleep(START_STEP);
        }
        // Vive por su cuenta: solo hace falta que, cuando termine, alguien
        // recoja su estado si este proceso sigue ahí.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let window = WindowRef { host_pid: pid, window_id: PANE_ID };
        if !req.keep_focus {
            self.want(window)?;
        }
        Ok(Some(window))
    }

    /// La ventana de mando no puede ir embebida en sí misma: en Windows,
    /// donde no hay kitty que la abra, va en una consola nueva.
    #[cfg(windows)]
    fn open_outer(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        Command::new("cmd")
            .args(start_args(req))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("no se pudo abrir una consola nueva")?;
        Ok(None)
    }

    fn list(&self) -> Result<Vec<HostWindow>> {
        let shown = self.ui().and_then(|ui| ui.shown);
        let mut windows = Vec::new();
        for (pid, socket) in self.sockets() {
            let info = match hold::info(&socket) {
                Ok(info) => info,
                Err(_) => {
                    self.forget_if_gone(pid, &socket);
                    continue;
                }
            };
            let current = shown == Some(pid);
            windows.push(HostWindow {
                window: WindowRef { host_pid: pid, window_id: PANE_ID },
                tab_id: u64::from(pid),
                os_window_id: 0,
                title: info.title.unwrap_or(info.name),
                cwd: info.cwd,
                tag: info.tag,
                group: info.group,
                focused: current,
                active: current,
                columns: info.cols,
                pid: info.pid,
                side_of: None,
                home: false,
                app: true,
                foreign: false,
            });
        }
        Ok(windows)
    }

    fn focus(&self, window: WindowRef) -> Result<()> {
        self.socket(window)?;
        self.want(window)
    }

    fn send_text(&self, window: WindowRef, text: &str) -> Result<()> {
        hold::tell(&self.socket(window)?, kind::INPUT, text.as_bytes())
    }

    fn read_text(&self, window: WindowRef, scrollback: bool) -> Result<String> {
        hold::text(&self.socket(window)?, scrollback)
    }

    fn close(&self, window: WindowRef) -> Result<()> {
        hold::tell(&self.socket(window)?, kind::KILL, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_windows_the_window_opens_in_a_new_console_with_an_empty_title() {
        let req = OpenRequest {
            argv: vec![r"C:\Program Files\mando\mando.exe".into(), "ventana".into()],
            title: "mando".into(),
            group: None,
            cwd: PathBuf::from(r"C:\Users\u"),
            tag: None,
            placement: Default::default(),
            keep_focus: false,
            env: Vec::new(),
        };
        // El título vacío va primero: sin él, `start` tomaría como título
        // la ruta del programa si lleva comillas.
        let args: Vec<String> =
            start_args(&req).iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let expected = [
            "/C",
            "start",
            "",
            "/D",
            r"C:\Users\u",
            r"C:\Program Files\mando\mando.exe",
            "ventana",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn only_a_service_of_the_person_gets_its_own_group() {
        let user = "/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(in_user_service(&format!("0::{user}/mando.service\n")));
        // Una terminal abierta por la persona no es un servicio.
        assert!(!in_user_service(&format!("0::{user}/app-kitty-123.scope\n")));
        // Y un servicio del sistema no tiene a quién pedirle el grupo.
        assert!(!in_user_service("0::/system.slice/runner.service\n"));
        assert!(!in_user_service(""));
    }

    #[test]
    fn a_note_left_by_a_guardian_that_is_gone_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let host = PaneHost::at(dir.path().to_path_buf(), PathBuf::from("mando"));
        // La nota de un puerto cuyo número ahora es de otro programa: este
        // mismo proceso, que no es un guardián.
        let reused = hold::socket_of(dir.path(), std::process::id());
        std::fs::write(&reused, "tcp 127.0.0.1:9 clave").unwrap();
        host.forget_if_gone(std::process::id(), &reused);
        assert!(!reused.exists());
        // Y la de un proceso que ya no existe.
        let dead = hold::socket_of(dir.path(), u32::MAX - 1);
        std::fs::write(&dead, "tcp 127.0.0.1:9 clave").unwrap();
        host.forget_if_gone(u32::MAX - 1, &dead);
        assert!(!dead.exists());
    }

    #[test]
    fn what_the_window_says_about_itself_reads_back() {
        let state = UiState {
            pid: std::process::id(),
            outer: Some(WindowRef { host_pid: 70, window_id: 5 }),
            size: Some((120, 40)),
            shown: Some(4321),
        };
        assert_eq!(UiState::decode(&state.encode()), state);
        assert_eq!(UiState::decode("pid=9\nsize=mal"), UiState { pid: 9, ..UiState::default() });

        let dir = tempfile::tempdir().unwrap();
        let host = PaneHost::at(dir.path().to_path_buf(), PathBuf::from("/bin/false"));
        assert_eq!(host.ui(), None);
        host.set_ui(&state).unwrap();
        assert_eq!(host.ui(), Some(state));
        // Lo que dejó una ventana que ya no corre no cuenta, salvo el tamaño.
        host.set_ui(&UiState { pid: u32::MAX - 1, ..state }).unwrap();
        assert_eq!(host.ui(), None);
        assert_eq!(host.last_size(), Some((120, 40)));
    }

    #[test]
    fn a_window_without_a_guardian_is_not_a_panel() {
        let dir = tempfile::tempdir().unwrap();
        let host = PaneHost::at(dir.path().to_path_buf(), PathBuf::from("/bin/false"));
        let window = WindowRef { host_pid: 4321, window_id: PANE_ID };
        assert!(!host.owns(window));
        assert!(host.send_text(window, "hola").is_err());
        assert!(host.focus(window).is_err());
        assert_eq!(host.take_want(), None);
        assert!(host.list().unwrap().is_empty());
    }

    /// Un guardián que falla al arrancar se dice, no se espera.
    #[cfg(unix)]
    #[test]
    fn a_guardian_that_dies_at_once_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let host = PaneHost::at(dir.path().to_path_buf(), PathBuf::from("/bin/false"));
        let req = OpenRequest {
            cwd: dir.path().to_path_buf(),
            argv: vec!["true".into()],
            title: "t".into(),
            group: None,
            tag: None,
            placement: Default::default(),
            keep_focus: true,
            env: Vec::new(),
        };
        let error = host.open(&req).unwrap_err().to_string();
        assert!(error.contains("terminó sin abrirlo"), "{error}");
    }
}
