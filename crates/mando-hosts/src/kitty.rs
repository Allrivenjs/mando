//! kitty, manejado por su protocolo de control remoto (`kitty @`).
//!
//! Cada proceso de kitty escucha en su propio socket
//! (`$XDG_RUNTIME_DIR/kitty-<pid>`), que es lo que deja configurado
//! `mando setup`. Un kitty abierto sin esa configuración sigue funcionando
//! como terminal, pero mando no puede listar, enfocar ni leer sus ventanas
//! hasta que se le lanza el puente de `kitty_bridge`, que ofrece ese mismo
//! socket sin reiniciarlo.
//!
//! Las ventanas que abre mando llevan dos variables de usuario:
//! `mando_tag` (`agente:id`) y `mando_group`. Lo que vive en la ventana de
//! mando lleva además `mando_app`: `home` el panel, `session` cada consola.

use crate::hyprland;
use anyhow::{Context, Result, anyhow, bail};
use mando_core::config;
use mando_core::host::{
    Control, Gathered, HostWindow, OpenRequest, Placement, TermColors, TerminalHost, WindowRef,
};
use mando_core::proc;
use mando_core::util::{truncate, which, xdg_config_home};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const VAR_TAG: &str = "mando_tag";
const VAR_GROUP: &str = "mando_group";
/// Marca de una barra lateral: el id de la ventana a la que acompaña.
const VAR_SIDE: &str = "mando_side";
/// Marca de lo que vive en la ventana de mando.
const VAR_APP: &str = "mando_app";
const APP_HOME: &str = "home";
const APP_SESSION: &str = "session";
/// `home` en base64, como lo pide la secuencia que fija una variable.
const APP_HOME_B64: &str = "aG9tZQ==";
/// Clase de la ventana del sistema que mando crea para sí.
const APP_CLASS: &str = "mando";
/// Qué instancia de mando abrió o tomó la ventana. La principal no la pone.
const VAR_INSTANCE: &str = "mando_instance";
/// Columnas que se van en bordes y márgenes al partir una ventana: punto de
/// partida, el ancho real se corrige después de abrirla.
const SPLIT_OVERHEAD: u32 = 4;
const TAB_TITLE_MAX: usize = 48;
pub(crate) const SOCKET_PREFIX: &str = "kitty-";

/// Tecla que, en un kitty que ya estaba abierto, lanza el puente de control.
pub const ADOPT_KEY: &str = "kitty_mod+f9";
const CONF_FILE: &str = "mando.conf";

/// Carpeta de configuración de kitty.
pub fn config_dir() -> PathBuf {
    std::env::var_os("KITTY_CONFIG_DIRECTORY")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg_config_home().join("kitty"))
}

/// Ruta del archivo que `mando setup` incluye desde `kitty.conf`.
pub fn conf_path() -> PathBuf {
    config_dir().join(CONF_FILE)
}

fn adopt_map(mando_exe: &Path) -> String {
    format!("map {ADOPT_KEY} {}", crate::kitty_bridge::launch_line(mando_exe))
}

/// Contenido de `mando.conf`: control remoto por socket para los kitty
/// nuevos y una tecla que se lo da a los que ya estaban abiertos.
pub fn kitty_conf(mando_exe: &Path) -> String {
    format!(
        "\
# Generado por `mando setup`. Deja que mando abra, enfoque y lea ventanas.
# El socket vive en tu carpeta de sesión, accesible solo para tu usuario.
allow_remote_control socket-only
listen_on unix:${{XDG_RUNTIME_DIR}}/kitty-{{kitty_pid}}

# Un kitty que ya estaba abierto no crea ese socket. Para darle el mismo
# control sin cerrarlo: recarga su configuración (ctrl+shift+f5) y pulsa
# esta tecla (ctrl+shift+f9).
{}
",
        adopt_map(mando_exe)
    )
}

/// Lista de pids de kitty, separados por comas, a los que se limita mando.
/// Es para probar contra un kitty desechable sin que nada alcance a los
/// demás que estén abiertos.
const ENV_ONLY: &str = "MANDO_KITTY_ONLY";

pub struct KittyHost {
    runtime_dir: Option<PathBuf>,
    /// El kitty donde corre mando, si corre dentro de uno.
    own_pid: Option<u32>,
    /// Si está, las únicas instancias que se usan.
    only: Option<Vec<u32>>,
    scope: Scope,
}

/// De qué instancia de mando es este proceso y qué debe llevar consigo lo
/// que lanza para ser de la misma.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Scope {
    /// Nombre de la instancia; `None` es la principal.
    name: Option<String>,
    /// Variables de entorno para lo que se lanza. kitty no le pasa a una
    /// ventana nueva el entorno de quien la pidió.
    env: Vec<(String, String)>,
}

impl Scope {
    fn from_env() -> Scope {
        let name = config::instance();
        let mut env: Vec<(String, String)> = config::ENV_CARRIED
            .iter()
            .copied()
            .chain([ENV_ONLY])
            .filter_map(|key| Some((key.to_string(), std::env::var(key).ok()?)))
            .collect();
        if let Some(name) = &name {
            env.push((config::ENV_INSTANCE.to_string(), name.clone()));
        }
        Scope { name, env }
    }

    /// Clase de la ventana de mando en el escritorio.
    fn class(&self) -> String {
        match &self.name {
            Some(name) => format!("{APP_CLASS}-{name}"),
            None => APP_CLASS.to_string(),
        }
    }

    /// Opciones de `kitty @ launch` que marcan la ventana como de esta
    /// instancia y le dan su entorno.
    fn launch_marks(&self) -> Vec<String> {
        let mut marks: Vec<String> =
            self.env.iter().map(|(key, value)| format!("--env={key}={value}")).collect();
        if let Some(name) = &self.name {
            marks.push(format!("--var={VAR_INSTANCE}={name}"));
        }
        marks
    }

    /// Argumento de `kitty @ set-user-vars` que deja la ventana como de esta
    /// instancia: sin `=`, kitty quita la variable.
    fn user_var(&self) -> String {
        match &self.name {
            Some(name) => format!("{VAR_INSTANCE}={name}"),
            None => VAR_INSTANCE.to_string(),
        }
    }

    /// Si una ventana con esas variables es de otra instancia: lleva alguna
    /// marca de mando y el nombre no es el de esta.
    fn is_foreign(&self, vars: &HashMap<String, String>) -> bool {
        let marked = [VAR_TAG, VAR_GROUP, VAR_SIDE, VAR_APP].iter().any(|v| vars.contains_key(*v));
        marked && !self.owns(vars)
    }

    fn owns(&self, vars: &HashMap<String, String>) -> bool {
        vars.get(VAR_INSTANCE).filter(|name| !name.is_empty()) == self.name.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Instance {
    pid: u32,
    /// Dirección para `--to`, con el prefijo `unix:`.
    address: String,
}

// ---- salida de `kitty @ ls` -------------------------------------------------

#[derive(Deserialize)]
struct OsWindow {
    id: u64,
    #[serde(default)]
    tabs: Vec<Tab>,
}

#[derive(Deserialize)]
struct Tab {
    id: u64,
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    columns: u16,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    user_vars: HashMap<String, String>,
    #[serde(default)]
    foreground_processes: Vec<Foreground>,
}

#[derive(Deserialize)]
struct Foreground {
    #[serde(default)]
    cmdline: Vec<String>,
}

/// Si alguno de esos procesos es el panel: `mando` sin subcomando. La marca
/// sola no basta: si el panel murió mal, queda puesta en una ventana vacía.
fn runs_panel(foreground: &[Foreground]) -> bool {
    foreground.iter().any(|p| {
        let Some((exe, rest)) = p.cmdline.split_first() else { return false };
        // Lo único que puede acompañarlo es de qué instancia es.
        let only_instance = match rest {
            [] => true,
            [flag, _name] => flag == "--instance",
            [flag] => flag.starts_with("--instance="),
            _ => false,
        };
        only_instance && Path::new(exe).file_name().is_some_and(|name| name == "mando")
    })
}

fn parse_ls(json: &str, host_pid: u32, scope: &Scope) -> Result<Vec<HostWindow>> {
    let os_windows: Vec<OsWindow> =
        serde_json::from_str(json).context("respuesta de `kitty @ ls` no reconocida")?;
    let mut out = Vec::new();
    for os in os_windows {
        for tab in os.tabs {
            for w in tab.windows {
                out.push(HostWindow {
                    window: WindowRef { host_pid, window_id: w.id },
                    tab_id: tab.id,
                    os_window_id: os.id,
                    title: w.title,
                    cwd: PathBuf::from(w.cwd),
                    tag: w.user_vars.get(VAR_TAG).cloned(),
                    group: w.user_vars.get(VAR_GROUP).cloned(),
                    focused: w.is_focused,
                    active: w.is_active,
                    columns: w.columns,
                    pid: w.pid,
                    side_of: w.user_vars.get(VAR_SIDE).and_then(|v| v.parse().ok()),
                    home: scope.owns(&w.user_vars)
                        && w.user_vars.get(VAR_APP).is_some_and(|v| v == APP_HOME)
                        && runs_panel(&w.foreground_processes),
                    app: scope.owns(&w.user_vars) && w.user_vars.contains_key(VAR_APP),
                    foreign: scope.is_foreign(&w.user_vars),
                });
            }
        }
    }
    Ok(out)
}

/// La ventana que representa a la app en una lista: el panel si está
/// abierto; si no, cualquier consola que mando haya puesto ahí.
fn app_anchor(windows: &[HostWindow]) -> Option<&HostWindow> {
    windows.iter().find(|w| w.home).or_else(|| windows.iter().find(|w| w.app))
}

/// Argumentos de `kitty @ launch` para una petición. `near_tab` es una
/// pestaña de la ventana del sistema donde debe quedar la nueva: la del
/// grupo, o la de mando.
fn launch_args(req: &OpenRequest, near_tab: Option<u64>, scope: &Scope) -> Vec<String> {
    let mut args = vec!["launch".to_string()];
    args.extend(scope.launch_marks());
    let new_os_window = matches!(
        (req.placement, &req.group, near_tab),
        (Placement::OsWindow, _, _)
            | (Placement::GroupWindow, Some(_), None)
            | (Placement::App, _, None)
    );
    if new_os_window {
        args.push("--type=os-window".into());
        if req.placement == Placement::App {
            args.push(format!("--os-window-class={}", scope.class()));
        }
    } else {
        args.push("--type=tab".into());
        if matches!(req.placement, Placement::GroupWindow | Placement::App)
            && let Some(tab) = near_tab
        {
            args.push(format!("--match=id:{tab}"));
        }
    }
    if req.keep_focus {
        args.push("--keep-focus".into());
    }
    args.push(format!("--cwd={}", req.cwd.display()));
    args.push(format!("--tab-title={}", truncate(&req.title, TAB_TITLE_MAX)));
    if let Some(tag) = &req.tag {
        args.push(format!("--var={VAR_TAG}={tag}"));
    }
    if let Some(group) = &req.group {
        args.push(format!("--var={VAR_GROUP}={group}"));
    }
    if req.placement == Placement::App {
        args.push(format!("--var={VAR_APP}={APP_SESSION}"));
    }
    args.extend(req.env.iter().map(|(name, value)| format!("--env={name}={value}")));
    args.push("--".into());
    args.extend(req.argv.iter().cloned());
    args
}

/// `#rrggbb` a sus tres canales.
fn parse_hex(text: &str) -> Option<(u8, u8, u8)> {
    let hex = text.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii())?;
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some((channel(0)?, channel(2)?, channel(4)?))
}

/// Fondo y texto en la salida de `kitty @ get-colors` (`nombre   #rrggbb`).
fn parse_colors(text: &str) -> Option<TermColors> {
    let color = |name: &str| {
        text.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next() == Some(name)).then(|| parts.next().and_then(parse_hex))?
        })
    };
    Some(TermColors { fg: color("foreground")?, bg: color("background")? })
}

fn order(found: &mut [Instance], own: Option<u32>, focused: Option<u32>) {
    found.sort_by_key(|i| (Some(i.pid) != own, Some(i.pid) != focused, i.pid));
}

/// Porcentaje del ancho de la ventana que toma la barra lateral al partirla.
fn side_bias(total_columns: u16, want: u16) -> u32 {
    let total = u32::from(total_columns).max(1);
    ((u32::from(want) + SPLIT_OVERHEAD) * 100).div_ceil(total).clamp(5, 45)
}

/// Argumentos de `kitty @ resize-window` para llevar la ventana `id` de
/// `actual` columnas a `want`. `None` si ya las tiene.
fn resize_args(id: u64, actual: u16, want: u16) -> Option<Vec<String>> {
    let delta = i32::from(want) - i32::from(actual);
    (delta != 0).then(|| {
        vec![
            "resize-window".to_string(),
            format!("--match=id:{id}"),
            "--axis=horizontal".into(),
            format!("--increment={delta}"),
        ]
    })
}

/// Argumentos de `kitty @ launch` para la barra lateral de la ventana `id`.
fn side_args(id: u64, bias: u32, argv: &[String], scope: &Scope) -> Vec<String> {
    let mut args = vec!["launch".to_string()];
    args.extend(scope.launch_marks());
    args.extend([
        "--type=window".to_string(),
        format!("--match=window_id:{id}"),
        format!("--next-to=id:{id}"),
        // En el layout `splits`, `before` la deja a la izquierda.
        "--location=before".into(),
        format!("--bias={bias}"),
        // El foco se queda en el chat.
        "--keep-focus".into(),
        "--title=mando".into(),
        format!("--var={VAR_SIDE}={id}"),
        "--".into(),
    ]);
    args.extend(argv.iter().cloned());
    args
}

/// Base64 con relleno, para las secuencias con que una ventana fija sus
/// propias variables.
fn base64(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for (at, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if at <= chunk.len() {
                out.push(char::from(ALPHABET[(bits >> shift) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl KittyHost {
    pub fn new() -> Self {
        KittyHost {
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            own_pid: std::env::var("KITTY_PID").ok().and_then(|v| v.parse().ok()),
            only: std::env::var(ENV_ONLY)
                .ok()
                .map(|v| v.split(',').filter_map(|pid| pid.trim().parse().ok()).collect()),
            scope: Scope::from_env(),
        }
    }

    /// Instancias de kitty que aceptan control remoto, en orden de
    /// preferencia para abrir algo nuevo: la propia, la que tiene el foco del
    /// escritorio y luego las demás.
    fn instances(&self) -> Vec<Instance> {
        let mut found: Vec<Instance> = Vec::new();
        if let Some(dir) = &self.runtime_dir
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name
                    .to_str()
                    .and_then(|n| n.strip_prefix(SOCKET_PREFIX))
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                let is_socket = entry.file_type().is_ok_and(|t| t.is_socket());
                // Un kitty que murió mal deja su socket huérfano.
                if is_socket && proc::alive(pid) {
                    found.push(Instance {
                        pid,
                        address: format!("unix:{}", entry.path().display()),
                    });
                }
            }
        }
        // Socket configurado a mano con otro nombre: kitty lo anuncia en el
        // entorno de sus ventanas.
        if let (Some(pid), Ok(address)) = (self.own_pid, std::env::var("KITTY_LISTEN_ON"))
            && !found.iter().any(|i| i.pid == pid)
        {
            found.push(Instance { pid, address });
        }
        if let Some(only) = &self.only {
            found.retain(|i| only.contains(&i.pid));
        }
        // Solo hace falta preguntar por el foco si hay entre cuáles elegir.
        let focused = if found.len() > 1 { hyprland::active_pid() } else { None };
        order(&mut found, self.own_pid, focused);
        found
    }

    fn instance(&self, host_pid: u32) -> Result<Instance> {
        self.instances().into_iter().find(|i| i.pid == host_pid).ok_or_else(|| {
            anyhow!("ese kitty (pid {host_pid}) no acepta control remoto: `mando doctor` dice cómo dárselo sin cerrarlo")
        })
    }

    fn run(&self, instance: &Instance, args: &[String], stdin: Option<&str>) -> Result<String> {
        let mut child = Command::new("kitty")
            .arg("@")
            .arg("--to")
            .arg(&instance.address)
            .args(args)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("no se pudo ejecutar kitty")?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("kitty: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn list_instance(&self, instance: &Instance) -> Result<Vec<HostWindow>> {
        parse_ls(&self.run(instance, &["ls".into()], None)?, instance.pid, &self.scope)
    }

    /// Dónde está la ventana de mando: la instancia y una pestaña suya. Con
    /// el panel abierto es la suya; si se cerró, la de cualquier consola
    /// que mando haya puesto ahí.
    fn app_target(&self, instances: &[Instance]) -> Option<(Instance, u64)> {
        let listed: Vec<(&Instance, Vec<HostWindow>)> = instances
            .iter()
            .map(|instance| (instance, self.list_instance(instance).unwrap_or_default()))
            .collect();
        // Un panel abierto en cualquier instancia gana a las consolas sueltas.
        let pick = |anchor: fn(&[HostWindow]) -> Option<&HostWindow>| {
            listed.iter().find_map(|(instance, windows)| {
                anchor(windows).map(|w| ((*instance).clone(), w.tab_id))
            })
        };
        pick(|windows| windows.iter().find(|w| w.home)).or_else(|| pick(app_anchor))
    }

    /// Sin control remoto solo queda abrir un kitty nuevo, sin seguimiento.
    fn spawn_detached(&self, req: &OpenRequest) -> Result<()> {
        let class = if req.placement == Placement::App {
            vec!["--class".to_string(), self.scope.class()]
        } else {
            Vec::new()
        };
        Command::new("kitty")
            .arg("--detach")
            .envs(self.scope.env.iter().map(|(key, value)| (key, value)))
            .envs(req.env.iter().map(|(key, value)| (key, value)))
            .args(class)
            .arg("--directory")
            .arg(&req.cwd)
            .arg("--title")
            .arg(truncate(&req.title, TAB_TITLE_MAX))
            .arg("--")
            .args(&req.argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("no se pudo ejecutar kitty")?;
        Ok(())
    }
}

impl Default for KittyHost {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalHost for KittyHost {
    fn id(&self) -> &'static str {
        "kitty"
    }

    /// Las ventanas de cualquier kitty: si uno no acepta control remoto,
    /// escribirle falla diciendo cómo dárselo.
    fn reaches(&self, window: WindowRef) -> bool {
        self.instances().iter().any(|i| i.pid == window.host_pid)
            || mando_core::proc::info(window.host_pid).is_some_and(|p| p.comm == "kitty")
    }

    fn control(&self) -> Control {
        if which("kitty").is_none() {
            return Control::Unavailable("kitty no está instalado".into());
        }
        if self.instances().is_empty() {
            return Control::LaunchOnly(
                "ningún kitty abierto acepta control remoto todavía".into(),
            );
        }
        Control::Full
    }

    fn adopt_hint(&self, host_pid: u32) -> Option<String> {
        if !proc::alive(host_pid) || self.instances().iter().any(|i| i.pid == host_pid) {
            return None;
        }
        // La tecla solo existe si `mando.conf` ya está instalado.
        let installed = std::fs::read_to_string(conf_path())
            .is_ok_and(|conf| conf.lines().any(|l| l.starts_with(&format!("map {ADOPT_KEY} "))));
        let keys = "en una ventana de cada uno pulsa ctrl+shift+f5 (recarga) y luego ctrl+shift+f9";
        Some(if installed { keys.to_string() } else { format!("corre `mando setup`\n{keys}") })
    }

    fn colors(&self) -> Option<TermColors> {
        // Todas las instancias comparten configuración: sirve la primera.
        let instance = self.instances().into_iter().next()?;
        parse_colors(&self.run(&instance, &["get-colors".into()], None).ok()?)
    }

    fn own_window(&self) -> Option<WindowRef> {
        let window_id = std::env::var("KITTY_WINDOW_ID").ok()?.parse().ok()?;
        Some(WindowRef { host_pid: self.own_pid?, window_id })
    }

    fn mark_home(&self, on: bool) {
        // Solo dentro de kitty: otras terminales no conocen la secuencia.
        if self.own_pid.is_none() {
            return;
        }
        // La ventana fija su propia variable con una secuencia de escape:
        // funciona también en un kitty sin control remoto. Sin valor, la quita.
        let value = if on { format!("={APP_HOME_B64}") } else { String::new() };
        let mut out = std::io::stdout();
        if on {
            // De qué instancia es el panel; la principal quita la marca que
            // pudo dejar otra en esta misma ventana.
            let name = self.scope.name.as_deref().map(|n| format!("={}", base64(n)));
            let _ =
                write!(out, "\x1b]1337;SetUserVar={VAR_INSTANCE}{}\x07", name.unwrap_or_default());
        }
        let _ = write!(out, "\x1b]1337;SetUserVar={VAR_APP}{value}\x07");
        let _ = out.flush();
    }

    fn gather(&self, window: WindowRef) -> Result<Gathered> {
        let instances = self.instances();
        let Some((instance, app_tab)) = self.app_target(&instances) else {
            return Ok(Gathered::Elsewhere);
        };
        // Una ventana no puede pasar de un proceso de kitty a otro.
        if instance.pid != window.host_pid {
            return Ok(Gathered::Elsewhere);
        }
        let windows = self.list_instance(&instance)?;
        let target = windows
            .iter()
            .find(|w| w.window == window)
            .ok_or_else(|| anyhow!("esa ventana ya no existe"))?;
        // Lo de otra instancia de mando se queda donde está.
        if target.foreign {
            return Ok(Gathered::Elsewhere);
        }
        let app_os_window = windows.iter().find(|w| w.tab_id == app_tab).map(|w| w.os_window_id);
        let moved = app_os_window != Some(target.os_window_id);
        if moved {
            // Se mueve la pestaña entera: la consola con su barra lateral.
            let args = [
                "detach-tab".into(),
                format!("--match=id:{}", target.tab_id),
                format!("--target-tab=id:{app_tab}"),
            ];
            self.run(&instance, &args, None)?;
        }
        if !target.app {
            let args = [
                "set-user-vars".into(),
                format!("--match=id:{}", window.window_id),
                format!("{VAR_APP}={APP_SESSION}"),
                self.scope.user_var(),
            ];
            // Sin la marca sigue funcionando mientras el panel esté abierto.
            let _ = self.run(&instance, &args, None);
        }
        Ok(if moved { Gathered::Moved } else { Gathered::Here })
    }

    fn attach_side(&self, window: WindowRef, argv: &[String], columns: u16) -> Result<WindowRef> {
        let instance = self.instance(window.host_pid)?;
        let windows = self.list_instance(&instance)?;
        if let Some(side) = windows.iter().find(|w| w.side_of == Some(window.window_id)) {
            return Ok(side.window);
        }
        let target = windows
            .iter()
            .find(|w| w.window == window)
            .ok_or_else(|| anyhow!("esa ventana ya no existe"))?;
        if target.foreign {
            bail!("esa ventana es de otra instancia de mando");
        }
        let id = window.window_id;
        // Solo el layout `splits` deja elegir el lado y el tamaño.
        self.run(
            &instance,
            &["goto-layout".into(), format!("--match=window_id:{id}"), "splits".into()],
            None,
        )?;
        let stdout = self.run(
            &instance,
            &side_args(id, side_bias(target.columns, columns), argv, &self.scope),
            None,
        )?;
        let side_id = stdout
            .trim()
            .parse::<u64>()
            .with_context(|| format!("kitty no devolvió un id de ventana: {stdout:?}"))?;
        let side =
            self.list_instance(&instance)?.into_iter().find(|w| w.window.window_id == side_id);
        // `--keep-focus` devuelve el foco a donde estaba, pero en una pestaña
        // que no está a la vista la barra queda como su ventana activa: al
        // volver a esa pestaña se escribiría en la barra y no en el chat.
        // La acción corre sobre la pestaña de la barra, sin cambiar de pestaña.
        if side.as_ref().is_some_and(|w| w.active) {
            let args = [
                "action".into(),
                format!("--match=id:{side_id}"),
                "neighboring_window".into(),
                "right".into(),
            ];
            let _ = self.run(&instance, &args, None);
        }
        // El porcentaje es aproximado: se ajusta al ancho pedido. Si no se
        // puede ajustar, queda con el ancho aproximado.
        if let Some(args) = side.and_then(|w| resize_args(side_id, w.columns, columns)) {
            let _ = self.run(&instance, &args, None);
        }
        Ok(WindowRef { host_pid: window.host_pid, window_id: side_id })
    }

    fn resize_side(&self, side: WindowRef, columns: u16) -> Result<()> {
        let instance = self.instance(side.host_pid)?;
        let actual = self
            .list_instance(&instance)?
            .into_iter()
            .find(|w| w.window == side)
            .map(|w| w.columns)
            .ok_or_else(|| anyhow!("esa barra ya no existe"))?;
        if let Some(args) = resize_args(side.window_id, actual, columns) {
            self.run(&instance, &args, None)?;
        }
        Ok(())
    }

    fn open(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        let instances = self.instances();
        let Some(preferred) = instances.first() else {
            self.spawn_detached(req)?;
            return Ok(None);
        };
        // Si el grupo ya tiene ventana en algún kitty, la pestaña va ahí; y
        // con todo en la ventana de mando, va donde esté esa ventana.
        let mut target = (preferred.clone(), None);
        if req.placement == Placement::App {
            if let Some((instance, tab)) = self.app_target(&instances) {
                target = (instance, Some(tab));
            }
        } else if req.placement == Placement::GroupWindow
            && let Some(group) = &req.group
        {
            for instance in &instances {
                let windows = self.list_instance(instance).unwrap_or_default();
                let of_group = |w: &&HostWindow| !w.foreign && w.group.as_ref() == Some(group);
                if let Some(w) = windows.iter().find(of_group) {
                    target = (instance.clone(), Some(w.tab_id));
                    break;
                }
            }
        }
        let (instance, near_tab) = target;
        let stdout = self.run(&instance, &launch_args(req, near_tab, &self.scope), None)?;
        let window_id = stdout
            .trim()
            .parse::<u64>()
            .with_context(|| format!("kitty no devolvió un id de ventana: {stdout:?}"))?;
        Ok(Some(WindowRef { host_pid: instance.pid, window_id }))
    }

    fn list(&self) -> Result<Vec<HostWindow>> {
        let mut all = Vec::new();
        for instance in self.instances() {
            all.extend(self.list_instance(&instance)?);
        }
        Ok(all)
    }

    fn focus(&self, window: WindowRef) -> Result<()> {
        let in_kitty = self.instance(window.host_pid).and_then(|instance| {
            self.run(
                &instance,
                &["focus-window".into(), format!("--match=id:{}", window.window_id)],
                None,
            )?;
            // Ya activa, el título de su ventana del sistema es el suyo.
            let title = self
                .list_instance(&instance)?
                .into_iter()
                .find(|w| w.window == window)
                .map(|w| w.title);
            Ok(title)
        });
        let title = in_kitty.as_ref().ok().and_then(|t| t.as_deref());
        let in_desktop = hyprland::focus_window_of(window.host_pid, title);
        match in_kitty {
            Ok(_) => Ok(()),
            // Sin control remoto al menos se trae al frente su ventana.
            Err(_) if in_desktop => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn send_text(&self, window: WindowRef, text: &str) -> Result<()> {
        let instance = self.instance(window.host_pid)?;
        // Por stdin el texto viaja literal; como argumento kitty interpreta
        // las barras invertidas.
        let args =
            ["send-text".into(), format!("--match=id:{}", window.window_id), "--stdin".into()];
        self.run(&instance, &args, Some(text)).map(drop)
    }

    fn read_text(&self, window: WindowRef, scrollback: bool) -> Result<String> {
        let instance = self.instance(window.host_pid)?;
        let extent = if scrollback { "all" } else { "screen" };
        let args = [
            "get-text".into(),
            format!("--match=id:{}", window.window_id),
            format!("--extent={extent}"),
        ];
        self.run(&instance, &args, None)
    }

    fn close(&self, window: WindowRef) -> Result<()> {
        let instance = self.instance(window.host_pid)?;
        let args = ["close-window".into(), format!("--match=id:{}", window.window_id)];
        self.run(&instance, &args, None).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_terminal_colors_kitty_reports() {
        let text = "active_tab_background   #cba6f7\nbackground              #1e1e2e\n\
                    color0                  #43465a\nforeground              #CDD6F4\n\
                    selection_background    #f5e0dc\n";
        assert_eq!(
            parse_colors(text),
            Some(TermColors { fg: (0xCD, 0xD6, 0xF4), bg: (0x1E, 0x1E, 0x2E) })
        );
        assert_eq!(parse_colors("background #1e1e2e\n"), None);
        assert_eq!(parse_colors("background none\nforeground #ffffff\n"), None);
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#ñandú!"), None);
    }

    #[test]
    fn new_windows_go_to_the_own_kitty_then_the_focused_one() {
        let instance = |pid| Instance { pid, address: format!("unix:/run/kitty-{pid}") };
        let pids = |found: &[Instance]| found.iter().map(|i| i.pid).collect::<Vec<_>>();
        let mut found = vec![instance(30), instance(10), instance(20)];
        order(&mut found, Some(20), Some(30));
        assert_eq!(pids(&found), [20, 30, 10]);
        // Fuera de kitty, o en uno sin control: el que estás mirando.
        order(&mut found, Some(99), Some(30));
        assert_eq!(pids(&found), [30, 10, 20]);
        order(&mut found, None, None);
        assert_eq!(pids(&found), [10, 20, 30]);
    }

    #[test]
    fn side_panel_goes_left_of_its_window_and_keeps_focus_on_it() {
        let args = side_args(
            7,
            12,
            &["/bin/mando".into(), "side".into(), "--window=7".into()],
            &Scope::default(),
        );
        assert_eq!(
            args,
            [
                "launch",
                "--type=window",
                "--match=window_id:7",
                "--next-to=id:7",
                "--location=before",
                "--bias=12",
                "--keep-focus",
                "--title=mando",
                "--var=mando_side=7",
                "--",
                "/bin/mando",
                "side",
                "--window=7"
            ]
        );
        // 30 de 263 columnas, más lo que se pierde al partir.
        assert_eq!(side_bias(263, 30), 13);
        // Ventanas angostas o datos raros no dan porcentajes absurdos.
        assert_eq!(side_bias(40, 30), 45);
        assert_eq!(side_bias(0, 30), 45);
        assert_eq!(side_bias(1000, 30), 5);
    }

    fn named(name: &str) -> Scope {
        Scope { name: Some(name.into()), env: vec![("MANDO_INSTANCE".into(), name.into())] }
    }

    #[test]
    fn a_named_instance_marks_what_it_opens_and_keeps_its_own_window_class() {
        let pruebas = named("pruebas");
        let args = launch_args(&request(Placement::App, None), None, &pruebas);
        assert_eq!(
            &args[..5],
            [
                "launch",
                "--env=MANDO_INSTANCE=pruebas",
                "--var=mando_instance=pruebas",
                "--type=os-window",
                "--os-window-class=mando-pruebas"
            ]
        );
        let side = side_args(7, 12, &["/bin/mando".into(), "side".into()], &pruebas);
        assert!(side.contains(&"--env=MANDO_INSTANCE=pruebas".to_string()), "{side:?}");
        assert!(side.contains(&"--var=mando_instance=pruebas".to_string()), "{side:?}");
        // La principal no agrega nada: sus ventanas son las de siempre.
        let main = launch_args(&request(Placement::App, None), None, &Scope::default());
        assert_eq!(&main[..3], ["launch", "--type=os-window", "--os-window-class=mando"]);
        assert_eq!(Scope::default().user_var(), "mando_instance");
        assert_eq!(pruebas.user_var(), "mando_instance=pruebas");
    }

    #[test]
    fn each_instance_only_sees_its_own_panel_and_leaves_the_rest_alone() {
        let json = r#"[{"id": 1, "tabs": [{"id": 2, "windows": [
              {"id": 3, "user_vars": {"mando_app": "home"},
               "foreground_processes": [{"cmdline": ["/usr/bin/mando"]}]},
              {"id": 4, "user_vars": {"mando_app": "session", "mando_tag": "claude:abc"}},
              {"id": 5, "user_vars": {"mando_side": "4"}}]}]},
            {"id": 6, "tabs": [{"id": 7, "windows": [
              {"id": 8, "user_vars": {"mando_app": "home", "mando_instance": "pruebas"},
               "foreground_processes": [{"cmdline": ["/usr/bin/mando", "--instance", "pruebas"]}]},
              {"id": 9, "user_vars": {"mando_app": "session", "mando_instance": "pruebas"}},
              {"id": 10, "user_vars": {}}]}]}]"#;
        let flags = |scope: &Scope| -> Vec<(u64, bool, bool, bool)> {
            parse_ls(json, 1, scope)
                .unwrap()
                .iter()
                .map(|w| (w.window.window_id, w.home, w.app, w.foreign))
                .collect()
        };
        // (ventana, es mi panel, está en mi ventana, es de otra instancia)
        assert_eq!(
            flags(&Scope::default()),
            [
                (3, true, true, false),
                (4, false, true, false),
                (5, false, false, false),
                (8, false, false, true),
                (9, false, false, true),
                (10, false, false, false),
            ]
        );
        assert_eq!(
            flags(&named("pruebas")),
            [
                (3, false, false, true),
                (4, false, false, true),
                (5, false, false, true),
                (8, true, true, false),
                (9, false, true, false),
                // Una ventana sin marcas no es de nadie.
                (10, false, false, false),
            ]
        );
        // La barra de otra instancia sigue siendo una barra.
        let theirs = parse_ls(json, 1, &named("pruebas")).unwrap();
        assert_eq!(theirs[2].side_of, Some(4));
    }

    #[test]
    fn the_panel_is_mando_alone_or_with_its_instance() {
        let panel = |cmdline: &[&str]| {
            runs_panel(&[Foreground { cmdline: cmdline.iter().map(|s| s.to_string()).collect() }])
        };
        assert!(panel(&["/usr/bin/mando"]));
        assert!(panel(&["mando", "--instance", "pruebas"]));
        assert!(panel(&["mando", "--instance=pruebas"]));
        assert!(!panel(&["mando", "side", "--window=4"]));
        assert!(!panel(&["mando", "ls"]));
        assert!(!panel(&["bash"]));
        assert!(!panel(&[]));
    }

    #[test]
    fn base64_pads_like_the_terminal_expects() {
        assert_eq!(base64("home"), APP_HOME_B64);
        assert_eq!(base64(""), "");
        assert_eq!(base64("a"), "YQ==");
        assert_eq!(base64("ab"), "YWI=");
        assert_eq!(base64("abc"), "YWJj");
        assert_eq!(base64("pruebas-2"), "cHJ1ZWJhcy0y");
    }

    #[test]
    fn a_side_panel_is_resized_by_the_columns_it_is_off() {
        assert_eq!(resize_args(9, 30, 30), None);
        let grow = resize_args(9, 30, 42).unwrap();
        assert_eq!(grow, ["resize-window", "--match=id:9", "--axis=horizontal", "--increment=12"]);
        let shrink = resize_args(9, 42, 30).unwrap();
        assert_eq!(shrink[3], "--increment=-12");
    }

    #[test]
    fn ls_reports_side_panels_and_sizes() {
        let json = r#"[{"id":1,"tabs":[{"id":4,"windows":[
            {"id":9,"title":"mando","cwd":"/p","columns":30,"pid":77,"user_vars":{"mando_side":"8"}},
            {"id":8,"title":"chat","cwd":"/p","columns":220,"pid":66,"is_focused":true,"is_active":true,
             "user_vars":{"mando_tag":"claude:abc","mando_group":"andes"}}]}]}]"#;
        let windows = parse_ls(json, 5, &Scope::default()).unwrap();
        assert_eq!(windows[0].side_of, Some(8));
        assert_eq!((windows[0].columns, windows[0].pid), (30, 77));
        assert_eq!(windows[1].side_of, None);
        assert_eq!((windows[0].active, windows[1].active), (false, true));
        assert_eq!(windows[1].tag.as_deref(), Some("claude:abc"));
    }

    #[test]
    fn conf_enables_the_socket_and_maps_the_adopt_key() {
        let conf = kitty_conf(Path::new("/home/u/.local/bin/mando"));
        assert!(conf.contains("\nallow_remote_control socket-only\n"));
        assert!(conf.contains("\nlisten_on unix:${XDG_RUNTIME_DIR}/kitty-{kitty_pid}\n"));
        assert!(conf.ends_with(
            "\nmap kitty_mod+f9 launch --type=background --allow-remote-control /home/u/.local/bin/mando kitty-bridge\n"
        ));
    }

    fn request(placement: Placement, group: Option<&str>) -> OpenRequest {
        OpenRequest {
            cwd: "/p/mi proyecto".into(),
            argv: vec!["claude".into(), "--resume".into(), "abc".into()],
            title: "Arreglar login".into(),
            group: group.map(String::from),
            tag: Some("claude:abc".into()),
            placement,
            keep_focus: false,
            env: Vec::new(),
        }
    }

    #[test]
    fn app_sessions_are_tabs_of_the_mando_window() {
        let args = launch_args(&request(Placement::App, Some("andes")), Some(7), &Scope::default());
        assert_eq!(&args[..3], ["launch", "--type=tab", "--match=id:7"]);
        assert!(args.contains(&"--var=mando_app=session".to_string()));
        assert!(!args.contains(&"--keep-focus".to_string()));
        // Sin ventana de mando todavía, se crea una con su propia clase.
        let first = launch_args(&request(Placement::App, None), None, &Scope::default());
        assert_eq!(&first[..3], ["launch", "--type=os-window", "--os-window-class=mando"]);
        // Al restaurar varias, ninguna le quita el foco al panel.
        let quiet = OpenRequest { keep_focus: true, ..request(Placement::App, None) };
        assert!(
            launch_args(&quiet, Some(7), &Scope::default()).contains(&"--keep-focus".to_string())
        );
        // En los otros modos no se marca nada.
        let tab = launch_args(&request(Placement::Tab, None), None, &Scope::default());
        assert!(!tab.iter().any(|a| a.contains("mando_app")));
    }

    #[test]
    fn the_panel_anchors_the_app_and_its_sessions_do_when_it_is_closed() {
        let json = r#"[{"id": 1, "tabs": [
            {"id": 3, "windows": [
              {"id": 4, "user_vars": {"mando_app": "session", "mando_tag": "claude:abc"},
               "foreground_processes": [{"cmdline": ["claude", "--resume", "abc"]}]}]},
            {"id": 6, "windows": [
              {"id": 7, "user_vars": {"mando_app": "home"},
               "foreground_processes": [{"cmdline": ["/home/u/.local/bin/mando"]}]},
              {"id": 8, "user_vars": {"mando_side": "4"},
               "foreground_processes": [{"cmdline": ["/home/u/.local/bin/mando", "side"]}]}]}]},
          {"id": 2, "tabs": [{"id": 9, "windows": [
              {"id": 10, "user_vars": {"mando_app": "home"},
               "foreground_processes": [{"cmdline": ["zsh"]}]}]}]}]"#;
        let windows = parse_ls(json, 77, &Scope::default()).unwrap();
        let flags: Vec<(u64, bool, bool)> =
            windows.iter().map(|w| (w.window.window_id, w.home, w.app)).collect();
        // La 10 quedó marcada por un panel que ya no corre: no es el panel.
        assert_eq!(
            flags,
            [(4, false, true), (7, true, true), (8, false, false), (10, false, true)]
        );
        assert_eq!(app_anchor(&windows).map(|w| w.tab_id), Some(6));
        let without_panel: Vec<HostWindow> = windows.into_iter().filter(|w| !w.home).collect();
        assert_eq!(app_anchor(&without_panel).map(|w| w.tab_id), Some(3));
        assert!(app_anchor(&[]).is_none());
    }

    #[test]
    fn group_without_window_opens_an_os_window() {
        let args =
            launch_args(&request(Placement::GroupWindow, Some("andes")), None, &Scope::default());
        assert_eq!(
            args,
            [
                "launch",
                "--type=os-window",
                "--cwd=/p/mi proyecto",
                "--tab-title=Arreglar login",
                "--var=mando_tag=claude:abc",
                "--var=mando_group=andes",
                "--",
                "claude",
                "--resume",
                "abc"
            ]
        );
    }

    #[test]
    fn group_with_window_adds_a_tab_next_to_it() {
        let args = launch_args(
            &request(Placement::GroupWindow, Some("andes")),
            Some(7),
            &Scope::default(),
        );
        assert_eq!(&args[..3], ["launch", "--type=tab", "--match=id:7"]);
    }

    #[test]
    fn other_placements() {
        let tab = launch_args(&request(Placement::Tab, Some("andes")), Some(7), &Scope::default());
        assert_eq!(&tab[..2], ["launch", "--type=tab"]);
        assert!(!tab.iter().any(|a| a.starts_with("--match")));
        let own = launch_args(&request(Placement::OsWindow, None), None, &Scope::default());
        assert_eq!(own[1], "--type=os-window");
        // Sin grupo no hay ventana de grupo que crear.
        let loose = launch_args(&request(Placement::GroupWindow, None), None, &Scope::default());
        assert_eq!(loose[1], "--type=tab");
        assert!(!loose.iter().any(|a| a.contains("mando_group")));
    }

    #[test]
    fn parses_ls_output() {
        let json = r#"[{"id": 1, "is_focused": true, "tabs": [
            {"id": 3, "title": "t", "windows": [
              {"id": 4, "title": "Arreglar login", "cwd": "/p/x", "is_focused": true, "pid": 9,
               "user_vars": {"mando_tag": "claude:abc", "mando_group": "andes"}},
              {"id": 5, "title": "zsh", "cwd": "/home/u", "user_vars": {}}]}]},
          {"id": 2, "tabs": []}]"#;
        let windows = parse_ls(json, 77, &Scope::default()).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].window, WindowRef { host_pid: 77, window_id: 4 });
        assert_eq!((windows[0].tab_id, windows[0].os_window_id), (3, 1));
        assert_eq!(windows[0].tag.as_deref(), Some("claude:abc"));
        assert_eq!(windows[0].group.as_deref(), Some("andes"));
        assert!(windows[0].focused);
        assert_eq!(windows[1].tag, None);
        assert!(parse_ls("no es json", 1, &Scope::default()).is_err());
    }
}
