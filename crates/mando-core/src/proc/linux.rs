//! Los procesos, leídos de `/proc`.

use super::{Brief, ProcInfo, window_vars};
use std::fs;

struct Stat {
    comm: String,
    ppid: u32,
    has_tty: bool,
}

fn read_stat(pid: u32) -> Option<Stat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // El nombre va entre paréntesis y puede contener espacios o paréntesis.
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    Some(Stat {
        comm: stat[open + 1..close].to_string(),
        ppid: rest.get(1)?.parse().ok()?,
        has_tty: rest.get(4)?.parse::<i64>().ok()? != 0,
    })
}

pub fn argv(pid: u32) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            b.split(|c| *c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn read_window(pid: u32) -> (Option<u32>, Option<u64>) {
    match fs::read(format!("/proc/{pid}/environ")) {
        Ok(env) => window_vars(env.split(|c| *c == 0).map(String::from_utf8_lossy)),
        Err(_) => (None, None),
    }
}

pub fn alive(pid: u32) -> bool {
    fs::metadata(format!("/proc/{pid}")).is_ok()
}

pub fn info(pid: u32) -> Option<ProcInfo> {
    let stat = read_stat(pid)?;
    let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    let (kitty_pid, kitty_window) = read_window(pid);
    Some(ProcInfo {
        pid,
        ppid: stat.ppid,
        comm: stat.comm,
        argv: argv(pid),
        cwd,
        has_tty: stat.has_tty,
        kitty_pid,
        kitty_window,
    })
}

pub fn briefs() -> Vec<Brief> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = read_stat(pid)?;
            Some(Brief { pid, ppid: stat.ppid, comm: stat.comm, has_tty: stat.has_tty, argv: None })
        })
        .collect()
}

pub fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Valor en kB de una línea `Clave:   123 kB`, en bytes.
fn field_bytes(text: &str, key: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with(key))?;
    let kb: u64 = line[key.len()..].split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

/// Se usa la proporcional (PSS): reparte las páginas compartidas entre
/// quienes las usan, así que sumar un árbol no cuenta dos veces lo mismo.
/// Si el kernel no deja leerla queda la residente (RSS), que sí las cuenta
/// enteras.
pub fn memory(pid: u32) -> Option<u64> {
    let pss = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .ok()
        .and_then(|text| field_bytes(&text, "Pss:"));
    pss.or_else(|| {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        field_bytes(&status, "VmRSS:")
    })
}

pub fn system_memory() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    Some((field_bytes(&text, "MemTotal:")?, field_bytes(&text, "MemAvailable:")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_kb_fields() {
        let text = "Rss:              163000 kB\nPss:              108123 kB\nPss_Dirty:  5 kB\n";
        assert_eq!(field_bytes(text, "Pss:"), Some(108_123 * 1024));
        assert_eq!(field_bytes(text, "Swap:"), None);
        assert_eq!(field_bytes("Pss: mucho kB", "Pss:"), None);
    }
}
