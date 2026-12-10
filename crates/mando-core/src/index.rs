//! Mantiene la caché de sesiones al día leyendo solo lo que cambió.

use crate::adapter::{AgentAdapter, SourceRef};
use crate::store::Store;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashSet;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexStats {
    /// Sesiones leídas en esta pasada.
    pub parsed: usize,
    /// Sesiones que no cambiaron.
    pub cached: usize,
    pub removed: usize,
    pub errors: Vec<String>,
}

pub fn reindex(store: &Store, adapters: &[Box<dyn AgentAdapter>]) -> Result<IndexStats> {
    let mut stats = IndexStats::default();
    for adapter in adapters {
        let agent = adapter.id();
        let sources = match adapter.list_sources() {
            Ok(sources) => sources,
            Err(e) => {
                // Sin listado no se sabe qué desapareció: no se toca la caché.
                stats.errors.push(format!("{agent}: {e:#}"));
                continue;
            }
        };
        let known = store.fingerprints(agent)?;
        let changed: Vec<&SourceRef> =
            sources.iter().filter(|s| known.get(&s.id) != Some(&s.fingerprint)).collect();
        stats.cached += sources.len() - changed.len();

        let results: Vec<_> = changed.par_iter().map(|src| (*src, adapter.parse(src))).collect();
        let mut parsed = Vec::with_capacity(results.len());
        for (src, result) in results {
            let meta = match result {
                Ok(meta) => meta,
                Err(e) => {
                    stats.errors.push(format!("{agent} {}: {e:#}", src.id));
                    None
                }
            };
            parsed.push((src.id.clone(), src.fingerprint.clone(), meta));
        }
        stats.parsed += parsed.len();

        let present: HashSet<&str> = sources.iter().map(|s| s.id.as_str()).collect();
        let removed: Vec<String> =
            known.keys().filter(|id| !present.contains(id.as_str())).cloned().collect();
        stats.removed += removed.len();

        store.apply_index(agent, &parsed, &removed)?;
    }
    Ok(stats)
}

/// Si alguno de `agents` tiene en disco una conversación que la caché todavía
/// no muestra: una fuente nueva, o una que la caché tenía por vacía y cambió.
/// Solo lista, no lee: dice cuándo vale la pena un [`reindex`] sin esperar al
/// siguiente del vigilante.
pub fn has_unseen(store: &Store, adapters: &[Box<dyn AgentAdapter>], agents: &[String]) -> bool {
    adapters.iter().filter(|adapter| agents.iter().any(|id| id == adapter.id())).any(|adapter| {
        let (Ok(sources), Ok(known)) = (adapter.list_sources(), store.index_state(adapter.id()))
        else {
            return false;
        };
        sources.iter().any(|source| match known.get(&source.id) {
            None => true,
            Some((fingerprint, empty)) => *empty && *fingerprint != source.fingerprint,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AgentCommand;
    use crate::model::SessionMeta;
    use crate::store::sample_session;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Adaptador en memoria: cada fuente es `(id, huella)`.
    struct Fake {
        sources: Mutex<Vec<(String, String)>>,
        parses: AtomicUsize,
        fail_listing: bool,
    }

    impl Fake {
        fn new(sources: &[(&str, &str)]) -> Self {
            Fake {
                sources: Mutex::new(
                    sources.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
                ),
                parses: AtomicUsize::new(0),
                fail_listing: false,
            }
        }
    }

    impl AgentAdapter for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn binary(&self) -> &'static str {
            "fake"
        }
        fn list_sources(&self) -> Result<Vec<SourceRef>> {
            if self.fail_listing {
                anyhow::bail!("disco no disponible");
            }
            Ok(self
                .sources
                .lock()
                .unwrap()
                .iter()
                .map(|(id, fp)| SourceRef {
                    id: id.clone(),
                    path: id.into(),
                    fingerprint: fp.clone(),
                })
                .collect())
        }
        fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
            self.parses.fetch_add(1, Ordering::SeqCst);
            match src.id.as_str() {
                "vacía" => Ok(None),
                "rota" => anyhow::bail!("json inválido"),
                id => Ok(Some(sample_session("fake", id, "/p", 100))),
            }
        }
        fn new_command(&self, cwd: &Path) -> AgentCommand {
            AgentCommand { cwd: cwd.into(), argv: vec![] }
        }
        fn resume_command(&self, s: &SessionMeta) -> AgentCommand {
            AgentCommand { cwd: s.cwd.clone(), argv: vec![] }
        }
    }

    #[test]
    fn only_changed_sources_are_parsed_again() {
        let store = Store::in_memory().unwrap();
        let fake = Fake::new(&[("a", "1"), ("b", "1"), ("vacía", "1"), ("rota", "1")]);
        let adapters: Vec<Box<dyn AgentAdapter>> = vec![Box::new(fake)];

        let first = reindex(&store, &adapters).unwrap();
        assert_eq!((first.parsed, first.cached, first.removed), (4, 0, 0));
        assert_eq!(first.errors.len(), 1);
        assert_eq!(store.sessions().unwrap().len(), 2);

        // Nada cambió: ni las vacías ni las rotas se vuelven a leer.
        let second = reindex(&store, &adapters).unwrap();
        assert_eq!((second.parsed, second.cached), (0, 4));
        assert!(second.errors.is_empty());
    }

    #[test]
    fn changed_and_removed_sources() {
        let store = Store::in_memory().unwrap();
        let adapters: Vec<Box<dyn AgentAdapter>> =
            vec![Box::new(Fake::new(&[("a", "1"), ("b", "1")]))];
        reindex(&store, &adapters).unwrap();

        let adapters: Vec<Box<dyn AgentAdapter>> = vec![Box::new(Fake::new(&[("a", "2")]))];
        let stats = reindex(&store, &adapters).unwrap();
        assert_eq!((stats.parsed, stats.cached, stats.removed), (1, 0, 1));
        let ids: Vec<_> = store.sessions().unwrap().into_iter().map(|r| r.meta.id).collect();
        assert_eq!(ids, ["a"]);
    }

    #[test]
    fn a_conversation_the_cache_does_not_show_yet_is_noticed_without_reading() {
        let store = Store::in_memory().unwrap();
        let watched = ["fake".to_string()];
        let adapters = |sources: &[(&str, &str)]| -> Vec<Box<dyn AgentAdapter>> {
            vec![Box::new(Fake::new(sources))]
        };
        reindex(&store, &adapters(&[("a", "1"), ("vacía", "1")])).unwrap();

        // Todo leído: nada que ver, aunque una conversación ya mostrada crezca.
        assert!(!has_unseen(&store, &adapters(&[("a", "1"), ("vacía", "1")]), &watched));
        assert!(!has_unseen(&store, &adapters(&[("a", "2"), ("vacía", "1")]), &watched));
        // Una fuente nueva, o una que estaba vacía y cambió, sí.
        assert!(has_unseen(&store, &adapters(&[("a", "1"), ("vacía", "1"), ("b", "1")]), &watched));
        assert!(has_unseen(&store, &adapters(&[("a", "1"), ("vacía", "2")]), &watched));
        // Solo se mira a los agentes que se piden.
        assert!(!has_unseen(&store, &adapters(&[("b", "1")]), &["otro".to_string()]));
        assert!(!has_unseen(&store, &adapters(&[("b", "1")]), &[]));
    }

    #[test]
    fn failed_listing_keeps_the_cache() {
        let store = Store::in_memory().unwrap();
        let adapters: Vec<Box<dyn AgentAdapter>> = vec![Box::new(Fake::new(&[("a", "1")]))];
        reindex(&store, &adapters).unwrap();

        let mut broken = Fake::new(&[]);
        broken.fail_listing = true;
        let adapters: Vec<Box<dyn AgentAdapter>> = vec![Box::new(broken)];
        let stats = reindex(&store, &adapters).unwrap();
        assert_eq!(stats.errors.len(), 1);
        assert_eq!(store.sessions().unwrap().len(), 1);
    }
}
