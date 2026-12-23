//! `mando setup`: los cambios fuera del proyecto que hacen falta.
//!
//! 1. Un archivo de configuración inicial, si no hay.
//! 2. Control remoto de kitty: `mando.conf` y su `include` en `kitty.conf`.
//! 3. El vigilante (`mando watch`) corriendo siempre: un servicio de usuario
//!    de systemd.
//!
//! En Windows no hay kitty ni systemd: el paso 2 no existe y el vigilante
//! queda anotado para arrancar al iniciar la sesión.
//!
//! Todo es idempotente y `--remove` lo deshace (salvo la configuración y los
//! datos, que son tuyos).

use anyhow::{Context, Result};
use mando_core::config::Config;
use mando_core::util::tildify;
#[cfg(unix)]
use mando_core::util::xdg_config_home;
#[cfg(unix)]
use mando_hosts::kitty;
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Command;

#[cfg(unix)]
const INCLUDE_LINE: &str = "include mando.conf";
#[cfg(unix)]
const INCLUDE_COMMENT: &str = "# mando: control remoto para abrir, enfocar y leer sesiones";
#[cfg(unix)]
const SERVICE: &str = "mando.service";

/// La configuración inicial de este sistema: la plantilla, con la terminal
/// y las carpetas ignoradas que le tocan.
pub fn config_template() -> String {
    template_for(cfg!(windows))
}

fn template_for(windows: bool) -> String {
    match windows {
        true => CONFIG_TEMPLATE
            .replace(r#"ignore = ["~/.cache", "/tmp"]"#, r#"ignore = ["~/AppData/Local/Temp"]"#)
            .replace("\nhost = \"kitty\"\n", "\nhost = \"mando\"\n")
            .replace(
                "#   \"kitty\"  cada sesión en una ventana o pestaña de kitty\n",
                "#   \"kitty\"  cada sesión en una ventana o pestaña de kitty (no en Windows)\n",
            ),
        false => CONFIG_TEMPLATE.to_string(),
    }
}

const CONFIG_TEMPLATE: &str = r#"# Configuración de mando. Todo es opcional.

# Carpetas que contienen tus proyectos. Un proyecto sin regla de grupo toma
# como grupo la primera carpeta bajo la raíz.
# roots = ["~/projects"]

# Carpetas cuyas sesiones no se muestran.
ignore = ["~/.cache", "/tmp"]

# Agente para sesiones nuevas cuando no se indica otro.
default_agent = "claude"

# Versiones nuevas de mando: `check` pregunta una vez al día si hay una (es
# lo único para lo que mando usa la red) y `auto` además la instala.
# [update]
# check = true
# auto = false

# Tareas que unos agentes les encargan a otros (`mando guia`): cuántas trabajan
# a la vez, y la RAM en MB que tiene que quedar libre para abrir otra.
# [equipo]
# max = 4
# min_free_mb = 2048

[terminal]
# Dónde se abre lo nuevo:
#   "kitty"  cada sesión en una ventana o pestaña de kitty
#   "mando"  embebida en la ventana única de mando (`mando ventana`), que
#            muestra la barra de sesiones y el chat en la misma pantalla
host = "kitty"
# Dónde se abren las sesiones:
#   "app"           todo en la ventana de mando: el panel en una pestaña y
#                   cada sesión en la suya (`mando app` la abre)
#   "group-window"  una ventana por grupo, una pestaña por sesión
#   "tab"           pestaña nueva en la ventana actual
#   "os-window"     cada sesión en su propia ventana
placement = "group-window"
# Lanza el agente desde tu shell interactiva: mismo entorno que a mano, y al
# salir del agente queda la shell abierta en la carpeta.
launch_via_shell = true
# Qué shell es esa. Sin decirlo: `$SHELL`, y en Windows PowerShell.
# shell = "pwsh"
# En la ventana de mando, la tecla que abre la lista de atajos.
# leader = "ctrl+space"
# Barra lateral con tus sesiones a la izquierda de cada sesión que mando abre
# o enfoca. `mando dock` la pone en las que ya están abiertas y `mando undock`
# las quita.
sidebar = false
# sidebar_width = 30

# Grupos de trabajo. Gana la primera regla que coincide. Una ruta cubre
# también todo lo que tiene debajo; `*` vale dentro de un nivel.
# [[group]]
# name = "cliente"
# paths = ["~/projects/cliente-*", "~/projects/otra-carpeta"]

# Atajos propios en la interfaz: una tecla que corre un comando sobre la
# sesión seleccionada. Admiten {cwd} {id} {agent} {group} {title}.
# [[action]]
# key = "e"
# name = "abrir en el editor"
# run = "code {cwd}"
"#;

#[cfg(unix)]
fn unit_path() -> PathBuf {
    xdg_config_home().join("systemd/user").join(SERVICE)
}

#[cfg(unix)]
fn unit_text(exe: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=mando: sigue qué sesiones de agentes están abiertas\n\
         \n\
         [Service]\n\
         ExecStart={} watch\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    )
}

/// `kitty.conf` con la línea de inclusión agregada, o `None` si ya la tiene.
#[cfg(unix)]
fn with_include(conf: &str) -> Option<String> {
    if conf.lines().any(|l| l.trim() == INCLUDE_LINE) {
        return None;
    }
    let sep = if conf.is_empty() || conf.ends_with('\n') { "" } else { "\n" };
    Some(format!("{conf}{sep}\n{INCLUDE_COMMENT}\n{INCLUDE_LINE}\n"))
}

/// `kitty.conf` sin lo que agregó `with_include`, o `None` si no había nada.
#[cfg(unix)]
fn without_include(conf: &str) -> Option<String> {
    if !conf.lines().any(|l| l.trim() == INCLUDE_LINE) {
        return None;
    }
    let kept: Vec<&str> =
        conf.lines().filter(|l| l.trim() != INCLUDE_LINE && l.trim() != INCLUDE_COMMENT).collect();
    let mut out = kept.join("\n");
    // Quita la línea en blanco que se dejó antes del comentario.
    while out.ends_with("\n\n") || out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

struct Step {
    dry_run: bool,
}

impl Step {
    fn say(&self, done: &str, would: &str, what: &str) {
        println!("{} {what}", if self.dry_run { would } else { done });
    }

    fn write(&self, path: &Path, content: &str, what: &str) -> Result<bool> {
        if fs::read_to_string(path).is_ok_and(|current| current == content) {
            println!("  ya estaba  {what}");
            return Ok(false);
        }
        self.say("  hecho     ", "  haría     ", what);
        if !self.dry_run {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(path, content)
                .with_context(|| format!("no se pudo escribir {}", path.display()))?;
        }
        Ok(true)
    }

    #[cfg(unix)]
    fn remove(&self, path: &Path, what: &str) -> Result<()> {
        if !path.exists() {
            println!("  no estaba  {what}");
            return Ok(());
        }
        self.say("  quitado   ", "  quitaría  ", what);
        if !self.dry_run {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn systemctl(&self, args: &[&str]) {
        self.run(
            "systemctl",
            &[&["--user"], args].concat(),
            &format!("systemctl --user {}", args.join(" ")),
        );
    }

    /// Corre un comando del sistema y cuenta cómo le fue.
    fn run<S: AsRef<std::ffi::OsStr>>(&self, program: &str, args: &[S], what: &str) -> bool {
        if self.dry_run {
            println!("  haría      {what}");
            return true;
        }
        let quiet = std::process::Stdio::null();
        let ok = Command::new(program).args(args).stdout(quiet).status().is_ok_and(|s| s.success());
        println!("  {}  {what}", if ok { "hecho    " } else { "FALLÓ    " });
        ok
    }
}

// ---- el vigilante donde no hay systemd (Windows) ---------------------------

/// Donde Windows anota qué arrancar cuando la persona inicia su sesión.
#[cfg(any(not(unix), test))]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Con qué nombre queda anotado el vigilante ahí.
#[cfg(any(not(unix), test))]
const RUN_NAME: &str = "mando";

/// Lo que queda anotado: el vigilante, que se suelta de su consola.
#[cfg(any(not(unix), test))]
fn run_line(exe: &Path) -> String {
    format!("\"{}\" watch --detach", exe.display())
}

#[cfg(any(not(unix), test))]
fn run_key_add(exe: &Path) -> Vec<String> {
    let line = run_line(exe);
    ["add", RUN_KEY, "/v", RUN_NAME, "/t", "REG_SZ", "/d", &line, "/f"].map(String::from).to_vec()
}

#[cfg(any(not(unix), test))]
fn run_key_delete() -> Vec<String> {
    ["delete", RUN_KEY, "/v", RUN_NAME, "/f"].map(String::from).to_vec()
}

/// El vigilante al iniciar la sesión, y ahora mismo.
#[cfg(not(unix))]
fn install_watcher(step: &Step, exe: &Path) -> Result<()> {
    println!("vigilante");
    step.run("reg", &run_key_add(exe), &format!("al iniciar la sesión: {}", run_line(exe)));
    step.run(&exe.to_string_lossy(), &["watch", "--detach"], "mando watch --detach");
    Ok(())
}

/// Quita la anotación y termina los vigilantes que corran.
#[cfg(not(unix))]
fn remove_watcher(step: &Step) -> Result<()> {
    println!("vigilante");
    step.run("reg", &run_key_delete(), "ya no arranca al iniciar la sesión");
    let watchers = mando_core::proc::scan(&|comm, argv| {
        comm == "mando" && argv.iter().skip(1).any(|arg| arg == "watch")
    });
    for watcher in watchers {
        if step.dry_run {
            println!("  haría      terminar el vigilante (proceso {})", watcher.pid);
        } else if mando_core::proc::ask_to_end(watcher.pid).unwrap_or(false) {
            println!("  hecho      terminar el vigilante (proceso {})", watcher.pid);
        }
    }
    Ok(())
}

/// Si el binario es uno de compilación: lo que apunte a él se rompe al
/// limpiar el proyecto.
fn warn_if_build(exe: &Path) {
    if exe.components().any(|c| c.as_os_str() == "target") {
        println!(
            "  aviso      el vigilante apuntará a un binario de compilación ({});",
            exe.display()
        );
        println!(
            "             instala mando (`cargo install --path crates/mando`) y repite `mando setup`"
        );
    }
}

fn install(step: &Step) -> Result<()> {
    println!("configuración");
    let cfg = Config::path();
    if cfg.exists() {
        println!("  ya estaba  {}", tildify(&cfg));
    } else {
        step.write(&cfg, &config_template(), &tildify(&cfg))?;
    }

    let exe = mando_core::util::plain(std::env::current_exe()?.canonicalize()?);
    install_terminal(step, &exe)?;
    warn_if_build(&exe);
    install_watcher(step, &exe)
}

/// Fuera de Unix no hay kitty: las sesiones van en la ventana de mando.
#[cfg(not(unix))]
fn install_terminal(_step: &Step, _exe: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn install_terminal(step: &Step, exe: &Path) -> Result<()> {
    println!("kitty");
    let dir = kitty::config_dir();
    step.write(&kitty::conf_path(), &kitty::kitty_conf(exe), &tildify(&kitty::conf_path()))?;
    let conf_path = dir.join("kitty.conf");
    let conf = fs::read_to_string(&conf_path).unwrap_or_default();
    match with_include(&conf) {
        None => println!("  ya estaba  `{INCLUDE_LINE}` en {}", tildify(&conf_path)),
        Some(updated) => {
            let backup = dir.join("kitty.conf.antes-de-mando");
            if !step.dry_run && conf_path.exists() && !backup.exists() {
                fs::copy(&conf_path, &backup)?;
            }
            step.write(
                &conf_path,
                &updated,
                &format!("`{INCLUDE_LINE}` en {}", tildify(&conf_path)),
            )?;
        }
    }
    println!("  nota       vale para los kitty que abras desde ahora; en los ya abiertos,");
    println!("             sin cerrarlos: ctrl+shift+f5 (recarga) y luego ctrl+shift+f9");
    Ok(())
}

#[cfg(unix)]
fn install_watcher(step: &Step, exe: &Path) -> Result<()> {
    println!("vigilante");
    let changed = step.write(&unit_path(), &unit_text(exe), &tildify(&unit_path()))?;
    step.systemctl(&["daemon-reload"]);
    step.systemctl(&["enable", SERVICE]);
    step.systemctl(&[if changed { "restart" } else { "start" }, SERVICE]);
    Ok(())
}

#[cfg(unix)]
fn remove_watcher(step: &Step) -> Result<()> {
    println!("vigilante");
    if unit_path().exists() {
        step.systemctl(&["disable", "--now", SERVICE]);
    }
    step.remove(&unit_path(), &tildify(&unit_path()))?;
    step.systemctl(&["daemon-reload"]);
    Ok(())
}

fn remove(step: &Step) -> Result<()> {
    remove_watcher(step)?;
    remove_terminal(step)?;
    println!("se conservan tu configuración y tus datos de mando");
    Ok(())
}

#[cfg(not(unix))]
fn remove_terminal(_step: &Step) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn remove_terminal(step: &Step) -> Result<()> {
    println!("kitty");
    let dir = kitty::config_dir();
    let conf_path = dir.join("kitty.conf");
    match without_include(&fs::read_to_string(&conf_path).unwrap_or_default()) {
        None => println!("  no estaba  `{INCLUDE_LINE}` en {}", tildify(&conf_path)),
        Some(updated) => {
            step.write(
                &conf_path,
                &updated,
                &format!("{} sin `{INCLUDE_LINE}`", tildify(&conf_path)),
            )?;
        }
    }
    step.remove(&kitty::conf_path(), &tildify(&kitty::conf_path()))?;
    Ok(())
}

pub fn run(dry_run: bool, remove_all: bool) -> Result<()> {
    let step = Step { dry_run };
    if remove_all { remove(&step) } else { install(&step) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn include_is_added_once_and_removal_restores_the_file() {
        let original = "include hyde.conf\n\nfont_size 11\n";
        let added = with_include(original).unwrap();
        assert!(added.starts_with(original));
        assert!(added.ends_with("include mando.conf\n"));
        assert_eq!(with_include(&added), None);
        assert_eq!(without_include(&added).as_deref(), Some(original));
        assert_eq!(without_include(original), None);
    }

    #[cfg(unix)]
    #[test]
    fn include_handles_missing_trailing_newline_and_empty_file() {
        let added = with_include("font_size 11").unwrap();
        assert_eq!(without_include(&added).as_deref(), Some("font_size 11\n"));
        let from_empty = with_include("").unwrap();
        assert_eq!(without_include(&from_empty).as_deref(), Some(""));
    }

    #[test]
    fn template_is_a_valid_config() {
        let cfg = Config::parse(&template_for(false)).unwrap();
        assert_eq!(cfg.default_agent, "claude");
        assert!(cfg.groups.is_empty());
        assert_eq!(cfg.terminal.host, "kitty");
        assert_eq!(cfg.ignore, ["~/.cache", "/tmp"]);
        // La de este sistema es una de las dos.
        assert!(Config::parse(&config_template()).is_ok());
    }

    #[test]
    fn on_windows_the_template_opens_everything_in_the_window_of_mando() {
        let text = template_for(true);
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.terminal.host, "mando");
        assert_eq!(cfg.ignore, ["~/AppData/Local/Temp"]);
        assert!(text.contains("(no en Windows)"));
    }

    #[test]
    fn on_windows_the_watcher_is_noted_to_start_with_the_session() {
        let exe = Path::new(r"C:\Users\u\.cargo\bin\mando.exe");
        assert_eq!(run_line(exe), r#""C:\Users\u\.cargo\bin\mando.exe" watch --detach"#);
        let add = run_key_add(exe);
        assert_eq!(add[..4], ["add", RUN_KEY, "/v", "mando"]);
        assert_eq!(add[add.len() - 2..], [run_line(exe), "/f".to_string()]);
        assert_eq!(run_key_delete(), ["delete", RUN_KEY, "/v", "mando", "/f"]);
    }

    #[cfg(unix)]
    #[test]
    fn unit_runs_the_watcher() {
        let unit = unit_text(Path::new("/home/u/.cargo/bin/mando"));
        assert!(unit.contains("ExecStart=/home/u/.cargo/bin/mando watch\n"));
        assert!(unit.contains("WantedBy=default.target"));
    }
}
