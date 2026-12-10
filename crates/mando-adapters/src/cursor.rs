//! Cursor CLI (`cursor-agent`).
//!
//! En disco, bajo la carpeta de configuración del CLI (`$CURSOR_CONFIG_DIR`,
//! si no `$XDG_CONFIG_HOME/cursor`, si no `~/.cursor`):
//! - `chats/<md5 de la ruta>/<id-de-chat>/store.db`: SQLite con las tablas
//!   `meta` y `blobs`. La conversación vive en blobs binarios sin formato
//!   documentado; este adaptador no los abre.
//! - `chats/<md5>/<id>/meta.json`: archivo auxiliar que el propio CLI escribe
//!   junto a la base con `cwd`, `title`, `createdAtMs`, `updatedAtMs`,
//!   `hasConversation` e `isSubagent`. Es la fuente de todo lo que se muestra.
//!
//! El directorio `<md5>` es un hash de un solo sentido: la carpeta real solo
//! se conoce por `meta.json`. Sin él (chats de versiones viejas del CLI) la
//! sesión se omite. Modelo, mensajes y tokens no se pueden leer sin
//! interpretar los blobs, así que quedan en `None` y cero.

use crate::common::{file_fingerprint, mtime_ms, title_from_prompt};
use anyhow::Result;
use mando_core::adapter::{AgentAdapter, AgentCommand, SourceRef};
use mando_core::model::{SessionMeta, Usage};
use mando_core::util::home;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const ID: &str = "cursor";

pub struct CursorAdapter {
    /// Carpetas de configuración; los chats están en `<raíz>/chats`.
    roots: Vec<PathBuf>,
}

impl CursorAdapter {
    pub fn new() -> Self {
        let mut roots = Vec::new();
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let primary = env("CURSOR_CONFIG_DIR")
            .or_else(|| env("XDG_CONFIG_HOME").map(|x| x.join("cursor")))
            .unwrap_or_else(|| home().join(".cursor"));
        roots.push(primary);
        // Las versiones anteriores del CLI guardaban siempre en `~/.cursor`.
        let legacy = home().join(".cursor");
        if !roots.contains(&legacy) {
            roots.push(legacy);
        }
        CursorAdapter { roots }
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        CursorAdapter { roots: vec![root.into()] }
    }
}

impl Default for CursorAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// `meta.json` junto a `store.db`. Todo es opcional: se acepta lo que haya.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Sidecar {
    cwd: Option<String>,
    title: Option<String>,
    created_at_ms: Option<i64>,
    updated_at_ms: Option<i64>,
    #[serde(default)]
    has_conversation: bool,
    #[serde(default)]
    is_subagent: bool,
}

fn read_sidecar(chat_dir: &Path) -> Option<Sidecar> {
    let bytes = fs::read(chat_dir.join("meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Con SQLite en modo WAL los cambios recientes están en `store.db-wal`.
fn wal_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push("-wal");
    PathBuf::from(s)
}

impl AgentAdapter for CursorAdapter {
    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "Cursor"
    }

    fn binary(&self) -> &'static str {
        "cursor-agent"
    }

    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in &self.roots {
            let Ok(buckets) = fs::read_dir(root.join("chats")) else { continue };
            for bucket in buckets.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                let Ok(chats) = fs::read_dir(&bucket) else { continue };
                for dir in chats.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                    let db = dir.join("store.db");
                    let (Some(id), Some(db_fp)) =
                        (dir.file_name().and_then(|n| n.to_str()), file_fingerprint(&db))
                    else {
                        continue;
                    };
                    if !seen.insert(id.to_string()) {
                        continue;
                    }
                    let part = |p: &Path| file_fingerprint(p).unwrap_or_default();
                    let fingerprint = format!(
                        "{db_fp}|{}|{}",
                        part(&wal_path(&db)),
                        part(&dir.join("meta.json"))
                    );
                    out.push(SourceRef { id: id.to_string(), path: db, fingerprint });
                }
            }
        }
        Ok(out)
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let Some(dir) = src.path.parent() else { return Ok(None) };
        let Some(side) = read_sidecar(dir) else { return Ok(None) };
        if side.is_subagent || !side.has_conversation {
            return Ok(None);
        }
        let Some(cwd) = side.cwd.filter(|c| !c.is_empty()).map(PathBuf::from) else {
            return Ok(None);
        };
        let file_ms = mtime_ms(&src.path).max(mtime_ms(&wal_path(&src.path))).unwrap_or(0);
        let last_active = side.updated_at_ms.filter(|&t| t > 0).unwrap_or(file_ms);
        let started_at = side.created_at_ms.filter(|&t| t > 0).unwrap_or(last_active);
        let title = side
            .title
            .as_deref()
            .map(title_from_prompt)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Chat sin título".to_string());
        Ok(Some(SessionMeta {
            agent: ID.to_string(),
            id: src.id.clone(),
            cwd,
            title,
            last_prompt: None,
            branch: None,
            model: None,
            started_at,
            last_active: last_active.max(started_at),
            messages: 0,
            usage: Usage::default(),
            cost_usd: None,
            buckets: Vec::new(),
            cost_partial: false,
            source: src.path.clone(),
        }))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["cursor-agent".into()] }
    }

    /// El CLI busca el chat en `chats/<md5(cwd)>/<id>`: hay que lanzarlo
    /// desde la misma carpeta.
    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["cursor-agent".into(), "--resume".into(), session.id.clone()],
        }
    }

    // `cursor-agent` es un script bash que hace `exec -a "$0" node index.js`:
    // `comm` queda en "node" y argv[0] es la ruta del script, que el
    // `matches_process` por defecto ya reconoce.
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const CWD: &str = "/p/mi.proyecto";

    fn write_chat(root: &Path, bucket: &str, id: &str, meta: Option<Value>) -> PathBuf {
        let dir = root.join("chats").join(bucket).join(id);
        fs::create_dir_all(&dir).unwrap();
        // Esquema mínimo del CLI; el adaptador no lo abre.
        fs::write(dir.join("store.db"), b"SQLite format 3\0").unwrap();
        if let Some(m) = meta {
            fs::write(dir.join("meta.json"), m.to_string()).unwrap();
        }
        dir
    }

    fn meta(cwd: Option<&str>, conversation: bool) -> Value {
        let mut m = json!({"schemaVersion": 1, "createdAtMs": 1_700_000_000_000i64,
            "updatedAtMs": 1_700_000_500_000i64, "hasConversation": conversation,
            "title": "Arreglar\nel   login", "extra": 1});
        if let Some(c) = cwd {
            m["cwd"] = json!(c);
        }
        m
    }

    fn parse_all(root: &Path) -> Vec<Option<SessionMeta>> {
        let a = CursorAdapter::with_root(root);
        a.list_sources().unwrap().iter().map(|s| a.parse(s).unwrap()).collect()
    }

    #[test]
    fn parses_a_chat() {
        let tmp = tempfile::tempdir().unwrap();
        write_chat(tmp.path(), "abc123", "chat-1", Some(meta(Some(CWD), true)));
        let all = parse_all(tmp.path());
        let s = all[0].as_ref().unwrap();
        assert_eq!((s.agent.as_str(), s.id.as_str()), ("cursor", "chat-1"));
        assert_eq!(s.cwd, PathBuf::from(CWD));
        assert_eq!(s.title, "Arreglar el login");
        assert_eq!((s.started_at, s.last_active), (1_700_000_000_000, 1_700_000_500_000));
        assert!(s.usage.is_zero() && s.cost_usd.is_none() && s.model.is_none());
    }

    #[test]
    fn chats_without_conversation_or_folder_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        write_chat(tmp.path(), "b", "vacio", Some(meta(Some(CWD), false)));
        write_chat(tmp.path(), "b", "sin-carpeta", Some(meta(None, true)));
        write_chat(tmp.path(), "b", "sin-meta", None);
        write_chat(tmp.path(), "b", "roto", None);
        fs::write(tmp.path().join("chats/b/roto/meta.json"), "{roto").unwrap();
        let mut sub = meta(Some(CWD), true);
        sub["isSubagent"] = json!(true);
        write_chat(tmp.path(), "b", "subagente", Some(sub));
        let all = parse_all(tmp.path());
        assert_eq!(all.len(), 5);
        assert!(all.iter().all(Option::is_none));
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let a = CursorAdapter::with_root(tmp.path().join("no-existe"));
        assert!(a.list_sources().unwrap().is_empty());
    }

    #[test]
    fn wal_and_sidecar_change_the_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_chat(tmp.path(), "b", "c", Some(meta(Some(CWD), true)));
        let a = CursorAdapter::with_root(tmp.path());
        let before = a.list_sources().unwrap()[0].fingerprint.clone();
        fs::write(dir.join("store.db-wal"), b"x").unwrap();
        let after = a.list_sources().unwrap()[0].fingerprint.clone();
        assert_ne!(before, after);
    }

    #[test]
    fn resume_runs_in_the_chat_folder() {
        let tmp = tempfile::tempdir().unwrap();
        write_chat(tmp.path(), "b", "chat-1", Some(meta(Some(CWD), true)));
        let a = CursorAdapter::with_root(tmp.path());
        let s = parse_all(tmp.path()).remove(0).unwrap();
        let cmd = a.resume_command(&s);
        assert_eq!(cmd.cwd, PathBuf::from(CWD));
        assert_eq!(cmd.argv, ["cursor-agent", "--resume", "chat-1"]);
    }

    #[test]
    fn recognizes_the_launcher_process() {
        let a = CursorAdapter::with_root("/x");
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // `exec -a "$0" node index.js`: argv[0] es la ruta del script.
        assert!(a.matches_process(
            "node",
            &argv(&["/home/u/.local/bin/cursor-agent", "/v/index.js", "--resume", "x"])
        ));
        assert!(!a.matches_process("node", &argv(&["node", "/v/index.js"])));
    }

    /// Lee el almacén real de esta máquina. Solo imprime conteos.
    /// `cargo test -p mando-adapters --features cursor -- --ignored --nocapture real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = CursorAdapter::new();
        let started = std::time::Instant::now();
        let sources = adapter.list_sources().unwrap();
        let listed = started.elapsed();
        let (mut ok, mut skipped, mut failed) = (0, 0, 0);
        for src in &sources {
            match adapter.parse(src) {
                Ok(Some(_)) => ok += 1,
                Ok(None) => skipped += 1,
                Err(_) => failed += 1,
            }
        }
        println!(
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} listar={listed:?} total={:?} vivas={}",
            sources.len(),
            started.elapsed(),
            adapter.live().len()
        );
        assert_eq!(failed, 0);
    }
}
