//! Los procesos, preguntados con `sysinfo`: la lectura de Windows y macOS.
//!
//! En las pruebas de Linux también se compila, para comprobarla; ahí no la
//! usa nadie más.
#![cfg_attr(target_os = "linux", allow(dead_code))]

use super::{Brief, ProcInfo, window_vars};
use crate::util::program_name;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Cuánto puede bailar la hora de arranque de una lectura a otra sin que sea
/// otro arranque: se calcula restando al reloj el tiempo encendido, y el
/// reloj se corrige solo.
const BOOT_SLACK: u64 = 90;
/// Dónde queda anotada la hora de arranque que ya se dio por buena.
const BOOT_FILE: &str = "boot";

/// La tabla de procesos, que se va poniendo al día: lo que no cambia de un
/// proceso (su comando, su entorno) se lee una sola vez.
fn table() -> Option<MutexGuard<'static, System>> {
    static TABLE: OnceLock<Option<Mutex<System>>> = OnceLock::new();
    let table = TABLE.get_or_init(|| System::new().ok().map(Mutex::new)).as_ref()?;
    Some(table.lock().unwrap_or_else(PoisonError::into_inner))
}

fn text(value: &OsStr) -> String {
    value.to_string_lossy().into_owned()
}

/// El nombre del programa como lo comparan los adaptadores: `claude`, no
/// `claude.exe`.
fn comm(name: &OsStr) -> String {
    program_name(&name.to_string_lossy()).to_string()
}

/// Sin el separador final con el que Windows cuenta la carpeta de un
/// proceso: así es igual a como la escriben los agentes.
fn tidy(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Quién lanzó a ese proceso. Windows no borra ese dato cuando el padre
/// termina, y su número puede acabar en otro programa: uno que arrancó
/// después que el hijo no es su padre.
fn parent_of(sys: &System, process: &sysinfo::Process) -> u32 {
    let Some(parent) = process.parent() else {
        return 0;
    };
    match sys.process(parent) {
        Some(found) if found.start_time() > process.start_time() => 0,
        _ => parent.as_u32(),
    }
}

/// Pone al día un proceso y lo devuelve, si sigue vivo.
fn fresh(sys: &mut System, pid: u32, kind: ProcessRefreshKind) -> Option<&sysinfo::Process> {
    let id = Pid::from_u32(pid);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[id]), true, kind);
    sys.process(id)
}

pub fn alive(pid: u32) -> bool {
    table().is_some_and(|mut sys| fresh(&mut sys, pid, ProcessRefreshKind::nothing()).is_some())
}

pub fn argv(pid: u32) -> Vec<String> {
    let Some(mut sys) = table() else {
        return Vec::new();
    };
    let kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet);
    fresh(&mut sys, pid, kind)
        .map(|p| p.cmd().iter().map(|a| text(a)).collect())
        .unwrap_or_default()
}

pub fn info(pid: u32) -> Option<ProcInfo> {
    let mut sys = table()?;
    // La carpeta puede cambiar; el comando y el entorno, no.
    let kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_environ(UpdateKind::OnlyIfNotSet)
        .with_cwd(UpdateKind::Always);
    fresh(&mut sys, pid, kind)?;
    let process = sys.process(Pid::from_u32(pid))?;
    let (kitty_pid, kitty_window) =
        window_vars(process.environ().iter().map(|var| var.to_string_lossy()));
    Some(ProcInfo {
        pid,
        ppid: parent_of(&sys, process),
        comm: comm(process.name()),
        argv: process.cmd().iter().map(|a| text(a)).collect(),
        // Sin permiso para leerla queda vacía: el proceso cuenta igual.
        cwd: process.cwd().map(tidy).unwrap_or_default(),
        has_tty: true,
        kitty_pid,
        kitty_window,
    })
}

/// Todos los procesos, con su comando y su memoria ya leídos.
pub fn briefs() -> Vec<Brief> {
    let Some(mut sys) = table() else {
        return Vec::new();
    };
    let kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet).with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    sys.processes()
        .iter()
        .map(|(pid, process)| Brief {
            pid: pid.as_u32(),
            ppid: parent_of(&sys, process),
            comm: comm(process.name()),
            has_tty: true,
            argv: Some(process.cmd().iter().map(|a| text(a)).collect()),
        })
        .collect()
}

/// La memoria residente: cuenta enteras las páginas compartidas. Vale la de
/// la última vez que se leyeron todos los procesos, que es justo antes de
/// medir un árbol; la de uno que no estaba se lee ahora.
pub fn memory(pid: u32) -> Option<u64> {
    let mut sys = table()?;
    if let Some(process) = sys.process(Pid::from_u32(pid)) {
        return Some(process.memory());
    }
    fresh(&mut sys, pid, ProcessRefreshKind::nothing().with_memory()).map(|p| p.memory())
}

pub fn system_memory() -> Option<(u64, u64)> {
    let mut sys = table()?;
    sys.refresh_memory();
    Some((sys.total_memory(), sys.available_memory())).filter(|(total, _)| *total > 0)
}

/// La hora de arranque, como identificador. No cambia mientras este proceso
/// viva, así que se averigua una vez.
pub fn boot_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let seen = System::boot_time().unwrap_or(0);
        settle_boot(seen, &crate::config::data_dir().join(BOOT_FILE)).to_string()
    })
    .clone()
}

/// La hora de arranque que vale: la ya anotada en `file` si la vista ahora
/// es la misma con unos segundos de diferencia, y si no la vista ahora, que
/// queda anotada.
fn settle_boot(seen: u64, file: &Path) -> u64 {
    let noted = std::fs::read_to_string(file).ok().and_then(|text| text.trim().parse::<u64>().ok());
    if let Some(noted) = noted.filter(|noted| noted.abs_diff(seen) <= BOOT_SLACK) {
        return noted;
    }
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let fresh = file.with_extension(std::process::id().to_string());
    if std::fs::write(&fresh, seen.to_string()).is_ok() {
        let _ = std::fs::rename(&fresh, file);
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process_like_the_native_reading_does() {
        let pid = std::process::id();
        let me = info(pid).expect("propio proceso");
        assert_eq!(me.pid, pid);
        assert!(!me.argv.is_empty(), "{me:?}");
        assert_eq!(me.cwd, std::env::current_dir().unwrap());
        assert!(me.ppid > 0);
        assert!(alive(pid));
        assert_eq!(argv(pid), me.argv);
        assert!(memory(pid).is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn lists_every_process_with_its_parent_and_arguments() {
        let pid = std::process::id();
        let all = briefs();
        let me = all.iter().find(|b| b.pid == pid).expect("propio proceso en la lista");
        assert!(me.argv.as_ref().is_some_and(|argv| !argv.is_empty()));
        assert!(all.iter().any(|b| b.pid == me.ppid), "falta el padre");
    }

    #[test]
    fn a_process_that_ended_is_not_alive() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid));
        assert!(info(pid).is_none());
        assert!(argv(pid).is_empty());
    }

    #[test]
    fn reads_the_memory_of_the_machine() {
        let (total, available) = system_memory().unwrap();
        assert!(total >= available && available > 0);
    }

    #[test]
    fn the_program_name_has_no_windows_extension() {
        assert_eq!(comm(OsStr::new("claude.exe")), "claude");
        assert_eq!(comm(OsStr::new("Code.EXE")), "Code");
        assert_eq!(comm(OsStr::new("zsh")), "zsh");
    }

    #[test]
    fn the_boot_time_holds_while_it_only_drifts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("datos").join(BOOT_FILE);
        assert_eq!(settle_boot(1_000_000, &file), 1_000_000);
        // Otra lectura del mismo arranque, corrida unos segundos.
        assert_eq!(settle_boot(1_000_001, &file), 1_000_000);
        assert_eq!(settle_boot(999_950, &file), 1_000_000);
        // Otro arranque.
        assert_eq!(settle_boot(1_004_000, &file), 1_004_000);
        assert_eq!(settle_boot(1_004_002, &file), 1_004_000);
    }
}
