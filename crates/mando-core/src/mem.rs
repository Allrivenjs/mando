//! Memoria que ocupa cada sesión: el proceso del agente y todo lo que lanzó
//! (servidores MCP, comandos, subagentes).

use crate::proc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Cuántos procesos se nombran en el desglose de un árbol.
const TOP: usize = 3;
/// Tope de profundidad por si el árbol cambia mientras se lee.
const MAX_DEPTH: usize = 64;

/// Memoria de un árbol de procesos.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeMem {
    /// RAM atribuible al árbol, en bytes.
    pub bytes: u64,
    pub procs: usize,
    /// Los programas que más ocupan, de mayor a menor. Varios procesos del
    /// mismo programa van sumados.
    pub top: Vec<(String, u64)>,
}

/// Foto de los procesos del sistema: quién lanzó a quién.
#[derive(Debug, Default)]
pub struct Snapshot {
    children: HashMap<u32, Vec<u32>>,
    parents: HashMap<u32, u32>,
    names: HashMap<u32, String>,
}

impl Snapshot {
    pub fn take() -> Snapshot {
        Snapshot::from_procs(proc::parents())
    }

    fn from_procs(procs: impl IntoIterator<Item = (u32, u32, String)>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        for (pid, ppid, name) in procs {
            snapshot.children.entry(ppid).or_default().push(pid);
            snapshot.parents.insert(pid, ppid);
            snapshot.names.insert(pid, name);
        }
        snapshot
    }

    /// Todos los procesos de la foto: (pid, nombre).
    pub fn processes(&self) -> impl Iterator<Item = (u32, &str)> {
        self.names.iter().map(|(pid, name)| (*pid, name.as_str()))
    }

    /// `root` y todos sus descendientes. Vacío si `root` ya no existe.
    pub fn members(&self, root: u32) -> Vec<u32> {
        if !self.names.contains_key(&root) {
            return Vec::new();
        }
        let mut out = vec![root];
        let mut level = vec![root];
        for _ in 0..MAX_DEPTH {
            let next: Vec<u32> = level
                .iter()
                .filter_map(|pid| self.children.get(pid))
                .flatten()
                .copied()
                .filter(|pid| !out.contains(pid))
                .collect();
            if next.is_empty() {
                break;
            }
            out.extend(&next);
            level = next;
        }
        out
    }

    /// De `pids`, los que no cuelgan de otro de la lista: las raíces de sus
    /// árboles, para no contar dos veces a un hijo.
    pub fn roots(&self, pids: &[u32]) -> Vec<u32> {
        let under_another = |pid: u32| {
            let mut current = pid;
            for _ in 0..MAX_DEPTH {
                match self.parents.get(&current) {
                    Some(parent) if pids.contains(parent) => return true,
                    Some(parent) if *parent != current => current = *parent,
                    _ => return false,
                }
            }
            false
        };
        pids.iter().copied().filter(|pid| !under_another(*pid)).collect()
    }

    /// Memoria de `root` y de todo lo que cuelga de él.
    pub fn tree(&self, root: u32) -> TreeMem {
        self.measure(&self.members(root))
    }

    /// Memoria de un conjunto de procesos.
    pub fn measure(&self, pids: &[u32]) -> TreeMem {
        self.measure_with(pids, &process_bytes)
    }

    fn measure_with(&self, pids: &[u32], bytes_of: &dyn Fn(u32) -> Option<u64>) -> TreeMem {
        let mut by_name: HashMap<&str, u64> = HashMap::new();
        let mut tree = TreeMem::default();
        for pid in pids {
            // Un proceso que terminó entre la foto y la lectura no cuenta.
            let Some(bytes) = bytes_of(*pid) else { continue };
            tree.bytes += bytes;
            tree.procs += 1;
            let name = self.names.get(pid).map_or("?", String::as_str);
            *by_name.entry(name).or_default() += bytes;
        }
        let mut top: Vec<(String, u64)> =
            by_name.into_iter().map(|(name, bytes)| (name.to_string(), bytes)).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(TOP);
        tree.top = top;
        tree
    }

    #[cfg(test)]
    fn tree_with(&self, root: u32, bytes_of: &dyn Fn(u32) -> Option<u64>) -> TreeMem {
        self.measure_with(&self.members(root), bytes_of)
    }
}

/// RAM de un proceso. En Linux es la proporcional (PSS), que reparte las
/// páginas compartidas entre quienes las usan: sumar un árbol no cuenta dos
/// veces lo mismo. En el resto es la residente, que sí las cuenta enteras.
pub fn process_bytes(pid: u32) -> Option<u64> {
    proc::memory(pid)
}

/// Memoria de la máquina.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMem {
    pub total: u64,
    pub available: u64,
}

pub fn system() -> Option<SystemMem> {
    let (total, available) = proc::system_memory()?;
    Some(SystemMem { total, available })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn snapshot() -> Snapshot {
        Snapshot::from_procs([
            (1, 0, "systemd".to_string()),
            (10, 1, "claude".to_string()),
            (11, 10, "node".to_string()),
            (12, 10, "node".to_string()),
            (13, 11, "python3".to_string()),
            (20, 1, "codex".to_string()),
            (21, 20, "rg".to_string()),
        ])
    }

    #[test]
    fn a_tree_is_the_agent_plus_everything_it_started() {
        let bytes = |pid: u32| Some(u64::from(pid) * MB);
        let tree = snapshot().tree_with(10, &bytes);
        assert_eq!(tree.procs, 4);
        assert_eq!(tree.bytes, (10 + 11 + 12 + 13) * MB);
        // Los dos `node` van sumados y el orden es de mayor a menor.
        assert_eq!(
            tree.top,
            [
                ("node".to_string(), 23 * MB),
                ("python3".to_string(), 13 * MB),
                ("claude".to_string(), 10 * MB)
            ]
        );
        // El árbol de al lado no se mezcla.
        assert_eq!(snapshot().tree_with(20, &bytes).bytes, 41 * MB);
    }

    #[test]
    fn processes_that_vanished_do_not_count() {
        let bytes = |pid: u32| (pid != 12).then_some(MB);
        let tree = snapshot().tree_with(10, &bytes);
        assert_eq!((tree.procs, tree.bytes), (3, 3 * MB));
        assert_eq!(snapshot().tree_with(999, &bytes), TreeMem::default());
    }

    #[test]
    fn a_cycle_in_a_stale_snapshot_does_not_hang() {
        let looped = Snapshot::from_procs([(5, 6, "a".to_string()), (6, 5, "b".to_string())]);
        assert_eq!(looped.tree_with(5, &|_| Some(MB)).procs, 2);
    }

    #[test]
    fn roots_drop_the_processes_that_hang_from_another_in_the_list() {
        let snap = snapshot();
        let mut roots = snap.roots(&[13, 10, 21, 12]);
        roots.sort();
        // 12 y 13 cuelgan de 10 (13 a través de 11, que no está en la lista).
        assert_eq!(roots, [10, 21]);
        assert_eq!(snap.roots(&[]), Vec::<u32>::new());
        let mut all: Vec<u32> = snap.processes().map(|(pid, _)| pid).collect();
        all.sort();
        assert_eq!(all, [1, 10, 11, 12, 13, 20, 21]);
    }

    #[test]
    fn measures_this_process_and_the_machine() {
        let own = Snapshot::take().tree(std::process::id());
        assert!(own.procs >= 1 && own.bytes > 0, "{own:?}");
        let system = system().unwrap();
        assert!(system.total >= system.available && system.available > 0);
    }
}
