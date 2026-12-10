//! Qué procesos corren: qué agentes están vivos ahora y en qué ventana.
//!
//! En Linux se lee `/proc`, que no cuesta nada. En el resto (Windows,
//! macOS) se pregunta con `sysinfo`. Esa segunda lectura también se compila
//! en las pruebas de Linux, para comprobarla aquí.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(not(target_os = "linux"), test))]
mod portable;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(not(target_os = "linux"))]
use portable as os;

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    /// El nombre del programa. En Windows, sin su `.exe`.
    pub comm: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// Si tiene una terminal. Donde no se puede saber (fuera de Linux), sí.
    pub has_tty: bool,
    /// Tomados del entorno del proceso: kitty los exporta en cada ventana.
    pub kitty_pid: Option<u32>,
    pub kitty_window: Option<u64>,
}

/// Lo mínimo de un proceso, para armar el árbol de quién lanzó a quién.
struct Brief {
    pid: u32,
    ppid: u32,
    comm: String,
    has_tty: bool,
    /// Sus argumentos, si leerlos salió de paso. Si no, se piden aparte.
    argv: Option<Vec<String>>,
}

/// Con estas dos variables marca mando a lo que corre en sus paneles: qué
/// proceso de mando lo tiene y en cuál panel. Valen como las de kitty.
pub const ENV_PANE_HOST: &str = "MANDO_PANE_HOST";
pub const ENV_PANE_ID: &str = "MANDO_PANE_ID";

/// La terminal y la ventana donde corre un proceso, leídas de su entorno:
/// una lista de `NOMBRE=valor`.
fn window_vars<S: AsRef<str>>(vars: impl IntoIterator<Item = S>) -> (Option<u32>, Option<u64>) {
    let (mut kitty_pid, mut kitty_window) = (None, None);
    let (mut pane_host, mut pane) = (None, None);
    for var in vars {
        let Some((name, value)) = var.as_ref().split_once('=') else {
            continue;
        };
        match name {
            "KITTY_PID" => kitty_pid = value.parse().ok(),
            "KITTY_WINDOW_ID" => kitty_window = value.parse().ok(),
            ENV_PANE_HOST => pane_host = value.parse().ok(),
            ENV_PANE_ID => pane = value.parse().ok(),
            _ => {}
        }
    }
    // Un panel de mando manda sobre la terminal de fuera donde mando corre.
    match (pane_host, pane) {
        (Some(host), Some(pane)) => (Some(host), Some(pane)),
        _ => (kitty_pid, kitty_window),
    }
}

pub fn alive(pid: u32) -> bool {
    os::alive(pid)
}

pub fn info(pid: u32) -> Option<ProcInfo> {
    os::info(pid)
}

/// Procesos con terminal que cumplen `matches(comm, argv)`.
///
/// Un agente suele ser un árbol (lanzador, binario nativo, hijos); solo se
/// devuelve la raíz de cada árbol para contar una sesión una vez.
pub fn scan(matches: &dyn Fn(&str, &[String]) -> bool) -> Vec<ProcInfo> {
    let hits = roots(os::briefs(), matches, &os::argv);
    let mut out: Vec<ProcInfo> = hits.into_iter().filter_map(info).collect();
    out.sort_by_key(|p| p.pid);
    out
}

/// De esos procesos, los que cumplen `matches` y no cuelgan de otro que
/// también lo cumple.
fn roots(
    briefs: Vec<Brief>,
    matches: &dyn Fn(&str, &[String]) -> bool,
    argv_of: &dyn Fn(u32) -> Vec<String>,
) -> Vec<u32> {
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let mut hits: Vec<u32> = Vec::new();
    for brief in briefs {
        parents.insert(brief.pid, brief.ppid);
        if !brief.has_tty {
            continue;
        }
        let argv = brief.argv.unwrap_or_else(|| argv_of(brief.pid));
        if matches(&brief.comm, &argv) {
            hits.push(brief.pid);
        }
    }
    let hit_set: HashSet<u32> = hits.iter().copied().collect();
    let has_matching_ancestor = |pid: u32| {
        let mut cur = pid;
        // Tope de profundidad por si el árbol cambia mientras lo leemos.
        for _ in 0..64 {
            match parents.get(&cur) {
                Some(&parent) if parent > 1 && parent != cur => {
                    if hit_set.contains(&parent) {
                        return true;
                    }
                    cur = parent;
                }
                _ => return false,
            }
        }
        false
    };
    hits.into_iter().filter(|pid| !has_matching_ancestor(*pid)).collect()
}

/// Argumentos con los que corre un proceso. Vacío si ya no existe.
pub fn argv(pid: u32) -> Vec<String> {
    os::argv(pid)
}

/// Todos los procesos del sistema: (pid, pid del padre, nombre).
pub fn parents() -> Vec<(u32, u32, String)> {
    os::briefs().into_iter().map(|b| (b.pid, b.ppid, b.comm)).collect()
}

/// Identificador del arranque actual del sistema; cambia en cada reinicio.
pub fn boot_id() -> String {
    os::boot_id()
}

/// El comando que le pide a un proceso que termine. Un programa de consola
/// de Windows no tiene a quién pedírselo: ahí se termina, con lo que lanzó.
fn end_command(pid: u32, windows: bool) -> Vec<String> {
    let pid = pid.to_string();
    let words: &[&str] = match windows {
        true => &["taskkill", "/PID", &pid, "/T", "/F"],
        false => &["kill", "-TERM", &pid],
    };
    words.iter().map(|word| word.to_string()).collect()
}

/// Le pide a un proceso que termine. `Ok(false)` si no se dejó.
pub fn ask_to_end(pid: u32) -> std::io::Result<bool> {
    use std::process::{Command, Stdio};
    let argv = end_command(pid, cfg!(windows));
    let (program, args) = argv.split_first().ok_or(std::io::ErrorKind::InvalidInput)?;
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

/// RAM de un proceso, en bytes. `None` si ya no existe.
pub fn memory(pid: u32) -> Option<u64> {
    os::memory(pid)
}

/// Memoria de la máquina: total y disponible, en bytes.
pub fn system_memory() -> Option<(u64, u64)> {
    os::system_memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_own_process() {
        let me = info(std::process::id()).expect("propio proceso");
        assert_eq!(me.pid, std::process::id());
        assert!(!me.argv.is_empty());
        assert!(alive(me.pid));
        assert!(!boot_id().is_empty());
    }

    fn brief(pid: u32, ppid: u32, comm: &str, has_tty: bool) -> Brief {
        Brief { pid, ppid, comm: comm.into(), has_tty, argv: None }
    }

    #[test]
    fn only_the_root_of_each_agent_tree_counts() {
        let briefs = vec![
            brief(10, 1, "zsh", true),
            brief(20, 10, "agente", true),
            brief(21, 20, "agente", true),
            brief(22, 21, "node", true),
            brief(30, 1, "agente", true),
            // Sin terminal: un servicio de fondo, no una sesión.
            brief(40, 1, "agente", false),
            // Un proceso que figura como su propio padre no cuelga a nadie.
            brief(50, 50, "agente", true),
        ];
        let argv_of = |pid: u32| vec![format!("/bin/de/{pid}")];
        let mut found = roots(briefs, &|comm, _| comm == "agente", &argv_of);
        found.sort_unstable();
        assert_eq!(found, [20, 30, 50]);
    }

    #[test]
    fn arguments_already_read_are_not_asked_again() {
        let mut known = brief(7, 1, "node", true);
        known.argv = Some(vec!["node".into(), "/x/agente.js".into()]);
        let asked = std::cell::Cell::new(0);
        let argv_of = |_| {
            asked.set(asked.get() + 1);
            Vec::new()
        };
        let found = roots(vec![known], &|_, argv| argv.len() == 2, &argv_of);
        assert_eq!((found, asked.get()), (vec![7], 0));
    }

    #[test]
    fn a_process_is_asked_to_end_the_way_its_system_does() {
        assert_eq!(end_command(42, false), ["kill", "-TERM", "42"]);
        assert_eq!(end_command(42, true), ["taskkill", "/PID", "42", "/T", "/F"]);
        // Uno que ya no existe no se deja.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert_eq!(ask_to_end(child.id()).ok(), Some(false));
    }

    #[test]
    fn a_program_in_a_mando_pane_belongs_to_that_pane() {
        // En una ventana de kitty, la de kitty.
        assert_eq!(window_vars(["A=1", "KITTY_PID=70", "KITTY_WINDOW_ID=5"]), (Some(70), Some(5)));
        // Dentro de un panel de mando, el panel: aunque mando corra en kitty.
        let nested =
            ["KITTY_PID=70", "KITTY_WINDOW_ID=5", "MANDO_PANE_HOST=900", "MANDO_PANE_ID=2"];
        assert_eq!(window_vars(nested), (Some(900), Some(2)));
        // A medias no vale.
        assert_eq!(window_vars(["MANDO_PANE_ID=2", "KITTY_PID=70"]), (Some(70), None));
        assert_eq!(window_vars(["SIN_NADA=1"]), (None, None));
    }
}
