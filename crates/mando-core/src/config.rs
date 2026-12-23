use crate::host::Placement;
use crate::util::home;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `~/.config/mando/config.toml`. Todo es opcional.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Carpetas que contienen proyectos. Un proyecto sin regla de grupo toma
    /// como grupo la primera carpeta bajo la raíz.
    pub roots: Vec<String>,
    /// Carpetas cuyas sesiones no se muestran (cachés, espacios temporales).
    pub ignore: Vec<String>,
    pub default_agent: String,
    pub terminal: TerminalConfig,
    #[serde(rename = "group")]
    pub groups: Vec<GroupRule>,
    #[serde(rename = "action")]
    pub actions: Vec<ActionDef>,
    /// El texto que se programa para que un agente siga con lo suyo.
    #[serde(rename = "continua")]
    pub nudge: NudgeConfig,
    /// Versiones nuevas de mando.
    pub update: UpdateConfig,
    /// Tareas que unos agentes les encargan a otros.
    #[serde(rename = "equipo")]
    pub team: TeamConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TeamConfig {
    /// Cuántas tareas trabajan a la vez; las demás esperan en cola.
    pub max: u32,
    /// RAM que tiene que quedar disponible, en MB, para abrir otra mientras
    /// ya hay alguna trabajando.
    pub min_free_mb: u64,
}

impl Default for TeamConfig {
    fn default() -> Self {
        TeamConfig { max: 4, min_free_mb: 2048 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    /// El vigilante pregunta una vez al día si hay una versión nueva. Es lo
    /// único para lo que mando usa la red.
    pub check: bool,
    /// Además de avisar, la instala.
    pub auto: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        UpdateConfig { check: true, auto: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NudgeConfig {
    /// Lo que mando escribe en la sesión, seguido de Enter.
    pub text: String,
}

impl Default for NudgeConfig {
    fn default() -> Self {
        NudgeConfig { text: "continua".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    pub host: String,
    pub placement: Placement,
    /// Lanza el agente desde tu shell interactiva, para que herede el mismo
    /// entorno que cuando lo escribes a mano, y deja la shell al salir.
    pub launch_via_shell: bool,
    /// Pone una barra lateral con tus sesiones junto a cada sesión que mando
    /// abre o enfoca.
    pub sidebar: bool,
    /// Ancho de esa barra, en columnas.
    pub sidebar_width: u16,
    /// En la ventana única, la tecla que abre los atajos de mando desde
    /// cualquier parte: `ctrl+space`, `ctrl+b`, `alt+m`, `f12`…
    pub leader: String,
    /// La shell desde la que se lanzan los agentes y que abre «terminal».
    /// Vacío es la de siempre: `$SHELL`, y en Windows PowerShell.
    pub shell: String,
}

/// La terminal donde se abre lo nuevo si la configuración no dice otra:
/// kitty donde existe; en Windows, la ventana de mando.
pub fn default_host() -> &'static str {
    if cfg!(unix) { "kitty" } else { "mando" }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRule {
    pub name: String,
    /// Rutas o patrones (`*` dentro de un nivel, `**` cualquier profundidad).
    /// Una ruta también cubre todo lo que tiene debajo.
    pub paths: Vec<String>,
}

/// Atajo propio en la TUI: una tecla que corre un comando sobre la sesión
/// seleccionada. Admite `{cwd}`, `{id}`, `{agent}`, `{group}` y `{title}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionDef {
    pub key: char,
    pub name: String,
    pub run: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            roots: Vec::new(),
            ignore: default_ignore(cfg!(windows)),
            default_agent: "claude".into(),
            terminal: TerminalConfig::default(),
            groups: Vec::new(),
            actions: Vec::new(),
            nudge: NudgeConfig::default(),
            update: UpdateConfig::default(),
            team: TeamConfig::default(),
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        TerminalConfig {
            host: default_host().into(),
            placement: Placement::default(),
            launch_via_shell: true,
            sidebar: false,
            sidebar_width: 30,
            leader: "ctrl+space".into(),
            shell: String::new(),
        }
    }
}

/// Las carpetas cuyas sesiones no se muestran si la configuración no dice
/// otras: las temporales y las de caché de cada sistema.
fn default_ignore(windows: bool) -> Vec<String> {
    match windows {
        true => vec!["~/AppData/Local/Temp".into()],
        false => vec!["~/.cache".into(), "/tmp".into()],
    }
}

/// Las carpetas de las que cuelgan la configuración y los datos de mando.
/// Las variables de XDG mandan en todas partes; sin ellas, en Windows son
/// las de las aplicaciones (`%APPDATA%` y `%LOCALAPPDATA%`) y en el resto
/// `~/.config` y `~/.local/share`.
fn base_dirs(
    windows: bool,
    var: &dyn Fn(&str) -> Option<PathBuf>,
    home: &Path,
) -> (PathBuf, PathBuf) {
    let or_home = |name: &str, fallback: &str| var(name).unwrap_or_else(|| home.join(fallback));
    let (config, data) = match windows {
        true => (or_home("APPDATA", "AppData/Roaming"), or_home("LOCALAPPDATA", "AppData/Local")),
        false => (home.join(".config"), home.join(".local/share")),
    };
    (var("XDG_CONFIG_HOME").unwrap_or(config), var("XDG_DATA_HOME").unwrap_or(data))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn system_dirs() -> (PathBuf, PathBuf) {
    base_dirs(cfg!(windows), &env_dir, &home())
}

/// Variable con el nombre de la instancia de mando. Una instancia con
/// nombre tiene su propia ventana y sus propios datos, y convive con la
/// principal sin tocarle nada.
pub const ENV_INSTANCE: &str = "MANDO_INSTANCE";
/// Variables que acompañan a todo lo que mando lanza, para que sus barras
/// y su panel sean de la misma instancia y lean los mismos datos.
pub const ENV_CARRIED: [&str; 3] = ["MANDO_CONFIG_DIR", "MANDO_DATA_DIR", ENV_RUN_DIR];
/// Carpeta de los sockets de los programas embebidos, si no es la de siempre.
pub const ENV_RUN_DIR: &str = "MANDO_RUN_DIR";
/// Largo máximo del nombre de una instancia.
const INSTANCE_MAX: usize = 24;
/// Carpeta, dentro de las de mando, donde vive cada instancia con nombre.
const INSTANCES_DIR: &str = "instances";

static INSTANCE: OnceLock<Option<String>> = OnceLock::new();

/// Si sirve como nombre de instancia: minúsculas, dígitos, `-` y `_`. Va en
/// rutas, en marcas de la terminal y en la clase de la ventana.
pub fn valid_instance(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
    !name.is_empty() && name.len() <= INSTANCE_MAX && name.bytes().all(plain)
}

/// Fija la instancia de este proceso: la de la opción `--instance`. Vale
/// solo la primera vez, antes de leer nada.
pub fn set_instance(name: Option<String>) {
    let _ = INSTANCE.set(name.filter(|n| valid_instance(n)));
}

/// La instancia de este proceso: la fijada con [`set_instance`] o la de
/// `$MANDO_INSTANCE`. `None` es la principal.
pub fn instance() -> Option<String> {
    INSTANCE.get_or_init(|| std::env::var(ENV_INSTANCE).ok().filter(|n| valid_instance(n))).clone()
}

/// Dónde vive una instancia dentro de la carpeta de mando.
fn instance_dir(base: PathBuf, instance: Option<&str>) -> PathBuf {
    match instance {
        Some(name) => base.join(INSTANCES_DIR).join(name),
        None => base,
    }
}

/// `~/.config/mando` (en Windows, `%APPDATA%\mando`): la configuración de
/// la instancia principal.
fn main_config_dir() -> PathBuf {
    system_dirs().0.join("mando")
}

/// `$MANDO_CONFIG_DIR`, o `~/.config/mando`; una instancia con nombre usa
/// `instances/<nombre>` ahí dentro.
pub fn config_dir() -> PathBuf {
    std::env::var_os("MANDO_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| instance_dir(main_config_dir(), instance().as_deref()))
}

/// `$MANDO_DATA_DIR`, o `~/.local/share/mando` (en Windows,
/// `%LOCALAPPDATA%\mando`); una instancia con nombre usa `instances/<nombre>`
/// ahí dentro.
pub fn data_dir() -> PathBuf {
    std::env::var_os("MANDO_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| instance_dir(system_dirs().1.join("mando"), instance().as_deref()))
}

/// Dónde dejan su socket los programas embebidos: `$MANDO_RUN_DIR`; con
/// los datos en otra carpeta (`$MANDO_DATA_DIR`), dentro de ella; y si no,
/// `$XDG_RUNTIME_DIR/mando`, que se vacía sola al cerrar la sesión. Donde
/// no existe esa carpeta (Windows), también van dentro de los datos.
pub fn run_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(ENV_RUN_DIR).filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty());
    match runtime.filter(|_| std::env::var_os("MANDO_DATA_DIR").is_none()) {
        Some(dir) => instance_dir(PathBuf::from(dir).join("mando"), instance().as_deref()),
        None => data_dir().join("run"),
    }
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config.toml")
    }

    /// El archivo que se lee: el de esta instancia o, si no tiene uno
    /// propio, el de la principal.
    pub fn source() -> PathBuf {
        let own = Self::path();
        if own.exists() { own } else { Self::fallback(own, main_config_dir().join("config.toml")) }
    }

    fn fallback(own: PathBuf, main: PathBuf) -> PathBuf {
        if main.exists() { main } else { own }
    }

    /// Carga la configuración; si el archivo no existe usa los valores por
    /// defecto.
    pub fn load() -> Result<Config> {
        Self::load_from(&Self::source())
    }

    pub fn load_from(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("en {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("no se pudo leer {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(toml::from_str(text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_instance_lives_in_its_own_folder() {
        let base = PathBuf::from("/h/.local/share/mando");
        assert_eq!(instance_dir(base.clone(), None), base);
        assert_eq!(
            instance_dir(base, Some("pruebas")),
            PathBuf::from("/h/.local/share/mando/instances/pruebas")
        );
        for good in ["pruebas", "andes-2", "a_b", "x"] {
            assert!(valid_instance(good), "{good}");
        }
        // Nada que pueda salir de su carpeta o romper una marca de la terminal.
        for bad in ["", "../x", "a/b", "Con Espacio", "ñandú", "a=b", &"x".repeat(25)] {
            assert!(!valid_instance(bad), "{bad}");
        }
    }

    #[test]
    fn each_system_keeps_mando_where_its_programs_go() {
        let home = Path::new("/h");
        let none = |_: &str| None;
        assert_eq!(
            base_dirs(false, &none, home),
            (PathBuf::from("/h/.config"), PathBuf::from("/h/.local/share"))
        );
        // En Windows, las carpetas de las aplicaciones; sin sus variables,
        // donde suelen estar.
        assert_eq!(
            base_dirs(true, &none, home),
            (PathBuf::from("/h/AppData/Roaming"), PathBuf::from("/h/AppData/Local"))
        );
        let windows = |name: &str| match name {
            "APPDATA" => Some(PathBuf::from("/u/Roaming")),
            "LOCALAPPDATA" => Some(PathBuf::from("/u/Local")),
            _ => None,
        };
        assert_eq!(
            base_dirs(true, &windows, home),
            (PathBuf::from("/u/Roaming"), PathBuf::from("/u/Local"))
        );
        // Las de XDG, si alguien las puso, mandan en cualquier sistema.
        let xdg = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(PathBuf::from("/x/c")),
            "XDG_DATA_HOME" => Some(PathBuf::from("/x/d")),
            other => windows(other),
        };
        for system in [true, false] {
            assert_eq!(
                base_dirs(system, &xdg, home),
                (PathBuf::from("/x/c"), PathBuf::from("/x/d"))
            );
        }
        assert_eq!(default_ignore(true), ["~/AppData/Local/Temp"]);
        assert_eq!(default_ignore(false), ["~/.cache", "/tmp"]);
    }

    #[test]
    fn empty_file_gives_defaults() {
        let cfg = Config::parse("").unwrap();
        assert_eq!(cfg.terminal.host, default_host());
        assert!(cfg.terminal.shell.is_empty());
        assert_eq!(cfg.default_agent, "claude");
        // Avisa de versiones nuevas, pero no las instala sin que se pida.
        assert!(cfg.update.check && !cfg.update.auto);
        let cfg = Config::parse("[update]\ncheck = false\nauto = true\n").unwrap();
        assert!(!cfg.update.check && cfg.update.auto);
        let cfg = Config::parse("").unwrap();
        assert_eq!(cfg.terminal.placement, Placement::GroupWindow);
        assert!(cfg.terminal.launch_via_shell);
    }

    #[test]
    fn parses_groups_actions_and_terminal() {
        let cfg = Config::parse(
            r#"
            roots = ["/p"]
            [terminal]
            placement = "os-window"
            [[group]]
            name = "andes"
            paths = ["/p/andes-*"]
            [[action]]
            key = "e"
            name = "editor"
            run = "code {cwd}"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.terminal.placement, Placement::OsWindow);
        assert_eq!(cfg.groups[0].name, "andes");
        assert_eq!(cfg.actions[0].key, 'e');
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("rots = []").is_err());
    }
}
