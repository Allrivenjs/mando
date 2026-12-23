//! opencode.
//!
//! En disco, bajo `$XDG_DATA_HOME/opencode` (o `~/.local/share/opencode`), una
//! base SQLite en modo WAL, `opencode.db`, que opencode puede tener abierta:
//! aquí solo se abre en lectura y nunca se escribe.
//! - `session_v2`: una fila por sesión. Trae carpeta (`directory`), título,
//!   modelo (JSON), marcas de tiempo en ms y `parent_id` si es un subagente.
//! - `session_message`: una fila por mensaje, con `type` (`user`, `assistant`,
//!   `system`…) y `data` en JSON. Los de la persona traen `text`; los del
//!   asistente `model.id`, `cost` y `tokens` (`input`, `output`, `reasoning`,
//!   `cache.read`, `cache.write`).
//!
//! Las versiones anteriores de opencode guardaban un árbol de JSON en
//! `storage/`; la instalada ya no lo escribe y aquí no se lee.

use crate::common::title_from_prompt;
use anyhow::{Context, Result};
use mando_core::adapter::{AgentAdapter, AgentCommand, SourceRef};
use mando_core::model::{SessionMeta, Usage, UsageBucket};
use mando_core::util::{home, local_day};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ID: &str = "opencode";

const DB_FILE: &str = "opencode.db";
/// Cuánto texto de un mensaje se trae de la base.
const CLIP_CHARS: usize = 400;

pub struct OpencodeAdapter {
    root: PathBuf,
}

impl OpencodeAdapter {
    pub fn new() -> Self {
        let root = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local").join("share"))
            .join("opencode");
        Self::with_root(root)
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        OpencodeAdapter { root: root.into() }
    }

    fn db_path(&self) -> PathBuf {
        self.root.join(DB_FILE)
    }
}

impl Default for OpencodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// Abre la base solo para leer. No cambia el modo de journal ni escribe.
fn open_ro(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("abrir {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// `{"id": "...", "providerID": "..."}` -> `id`.
fn model_id(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.get("id")?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn to_u64(v: Option<i64>) -> u64 {
    v.unwrap_or(0).max(0) as u64
}

/// Tokens de un mensaje del asistente. opencode reporta `input` sin la
/// caché y `reasoning` aparte de `output`; el razonamiento se factura como
/// salida, así que se suma a `output`.
fn usage_of(input: u64, output: u64, reasoning: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage { input, output: output + reasoning, cache_read, cache_write }
}

struct SessionRow {
    cwd: String,
    title: String,
    model: Option<String>,
    started_at: i64,
}

#[derive(Default)]
struct Bucket {
    usage: Usage,
    cost: Option<f64>,
}

impl AgentAdapter for OpencodeAdapter {
    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "opencode"
    }

    fn binary(&self) -> &'static str {
        "opencode"
    }

    /// Una fuente por sesión raíz. Las sesiones hijas (subagentes, con
    /// `parent_id`) no se listan: su uso se suma a la raíz. La huella une la
    /// última actualización de toda la rama, así que cambia si un subagente
    /// trabaja aunque la raíz no se toque.
    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let path = self.db_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let conn = open_ro(&path)?;
        let mut stmt =
            conn.prepare("SELECT id, parent_id, time_updated, time_archived FROM session_v2")?;
        struct Row {
            id: String,
            parent: Option<String>,
            updated: i64,
            archived: bool,
        }
        let rows: Vec<Row> = stmt
            .query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    parent: r.get(1)?,
                    updated: r.get(2)?,
                    archived: r.get::<_, Option<i64>>(3)?.is_some(),
                })
            })?
            .filter_map(|r| r.ok())
            .collect();

        let parent_of: HashMap<&str, &str> = rows
            .iter()
            .filter_map(|r| Some((r.id.as_str(), r.parent.as_deref()?)))
            .filter(|(_, p)| rows.iter().any(|r| r.id == *p))
            .collect();
        let root_of = |id: &str| {
            let mut cur = id;
            // Tope de profundidad por si hubiera un ciclo.
            for _ in 0..64 {
                match parent_of.get(cur) {
                    Some(p) => cur = p,
                    None => break,
                }
            }
            cur.to_string()
        };

        // raíz -> (última actualización de la rama, sesiones en la rama)
        let mut tree: HashMap<String, (i64, u32)> = HashMap::new();
        for r in &rows {
            let e = tree.entry(root_of(&r.id)).or_default();
            e.0 = e.0.max(r.updated);
            e.1 += 1;
        }
        Ok(rows
            .iter()
            .filter(|r| !parent_of.contains_key(r.id.as_str()) && !r.archived)
            .map(|r| {
                let (updated, n) = tree.get(&r.id).copied().unwrap_or((r.updated, 1));
                SourceRef {
                    id: r.id.clone(),
                    path: path.clone(),
                    fingerprint: format!("{updated}:{n}"),
                }
            })
            .collect())
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let conn = open_ro(&src.path)?;
        let row = conn
            .query_row(
                "SELECT directory, title, model, time_created FROM session_v2 WHERE id = ?1",
                [&src.id],
                |r| {
                    Ok(SessionRow {
                        cwd: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        title: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        model: r.get::<_, Option<String>>(2)?.as_deref().and_then(model_id),
                        started_at: r.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else { return Ok(None) };
        if row.cwd.is_empty() {
            return Ok(None);
        }

        // Rama completa: la raíz y sus descendientes. De `data` solo se sacan
        // los campos necesarios; el contenido de los mensajes no se carga.
        let mut stmt = conn.prepare(
            "WITH RECURSIVE tree(id) AS (
                 SELECT ?1
                 UNION
                 SELECT s.id FROM session_v2 s JOIN tree ON s.parent_id = tree.id
             )
             SELECT m.session_id = ?1, m.type, m.time_created,
                    CASE WHEN m.type = 'user' THEN substr(json_extract(m.data, '$.text'), 1, ?2) END,
                    json_extract(m.data, '$.model.id'),
                    json_extract(m.data, '$.cost'),
                    json_extract(m.data, '$.tokens.input'),
                    json_extract(m.data, '$.tokens.output'),
                    json_extract(m.data, '$.tokens.reasoning'),
                    json_extract(m.data, '$.tokens.cache.read'),
                    json_extract(m.data, '$.tokens.cache.write')
             FROM session_message m
             WHERE m.session_id IN (SELECT id FROM tree) AND m.type IN ('user', 'assistant')
             ORDER BY m.time_created, m.seq",
        )?;
        let mut rows = stmt.query(rusqlite::params![src.id, CLIP_CHARS as i64])?;

        let fallback_model = row.model.clone().unwrap_or_else(|| "unknown".to_string());
        let mut messages = 0u32;
        let mut first_prompt: Option<String> = None;
        let mut last_prompt: Option<String> = None;
        let mut last_model: Option<String> = None;
        let mut last_active = 0i64;
        let mut buckets: BTreeMap<(String, String), Bucket> = BTreeMap::new();
        let mut usage = Usage::default();
        let mut cost: Option<f64> = None;

        // Un registro ilegible se salta.
        while let Ok(Some(r)) = rows.next() {
            let Ok(is_root) = r.get::<_, bool>(0) else { continue };
            let Ok(kind) = r.get::<_, String>(1) else { continue };
            let ts: i64 = r.get(2).unwrap_or(0);
            last_active = last_active.max(ts);

            if kind == "user" {
                // Los "user" de una sesión hija son los encargos del agente
                // a su subagente, no mensajes de la persona.
                let text: Option<String> = r.get(3).unwrap_or(None);
                let text = text.unwrap_or_default();
                if !is_root || text.trim().is_empty() {
                    continue;
                }
                messages += 1;
                first_prompt.get_or_insert_with(|| text.clone());
                last_prompt = Some(text);
                continue;
            }

            let model: Option<String> = r.get(4).unwrap_or(None);
            let msg_cost: Option<f64> = r.get(5).unwrap_or(None);
            let u = usage_of(
                to_u64(r.get(6).unwrap_or(None)),
                to_u64(r.get(7).unwrap_or(None)),
                to_u64(r.get(8).unwrap_or(None)),
                to_u64(r.get(9).unwrap_or(None)),
                to_u64(r.get(10).unwrap_or(None)),
            );
            if is_root && model.is_some() {
                last_model = model.clone();
            }
            if u.is_zero() && msg_cost.unwrap_or(0.0) == 0.0 {
                continue;
            }
            let model = model.unwrap_or_else(|| fallback_model.clone());
            let b = buckets.entry((local_day(ts), model)).or_default();
            b.usage.add(&u);
            usage.add(&u);
            if let Some(c) = msg_cost {
                *b.cost.get_or_insert(0.0) += c;
                *cost.get_or_insert(0.0) += c;
            }
        }

        let Some(first) = first_prompt else { return Ok(None) };
        let title = if row.title.trim().is_empty() {
            title_from_prompt(&first)
        } else {
            title_from_prompt(&row.title)
        };
        let updated: i64 = conn
            .query_row(
                "WITH RECURSIVE tree(id) AS (
                     SELECT ?1 UNION SELECT s.id FROM session_v2 s JOIN tree ON s.parent_id = tree.id
                 ) SELECT max(time_updated) FROM session_v2 WHERE id IN (SELECT id FROM tree)",
                [&src.id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .unwrap_or(0);

        Ok(Some(SessionMeta {
            agent: ID.to_string(),
            id: src.id.clone(),
            cwd: PathBuf::from(row.cwd),
            title,
            last_prompt: last_prompt.map(|p| title_from_prompt(&p)),
            branch: None,
            model: last_model.or(row.model),
            started_at: row.started_at,
            last_active: updated.max(last_active).max(row.started_at),
            messages,
            usage,
            cost_usd: cost,
            buckets: buckets
                .into_iter()
                .map(|((day, model), b)| UsageBucket {
                    day,
                    model,
                    usage: b.usage,
                    cost_usd: b.cost,
                })
                .collect(),
            cost_partial: false,
            source: src.path.clone(),
        }))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["opencode".into()] }
    }

    /// El argumento suelto de opencode es la carpeta, no el mensaje.
    fn prompt_args(&self, prompt: &str) -> Vec<String> {
        vec!["--prompt".into(), prompt.to_string()]
    }

    /// Su `--help` no trae cómo elegir el modelo al abrir la interfaz.
    fn model_args(&self, _model: &str) -> Vec<String> {
        Vec::new()
    }

    /// `opencode --session <id>`: "Session ID to continue". Es el id `ses_…`
    /// de `session_v2.id`.
    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["opencode".into(), "--session".into(), session.id.clone()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY1: i64 = 1_796_000_000_000;

    /// Base con el esquema mínimo que lee el adaptador.
    fn make_db(root: &Path) -> Connection {
        std::fs::create_dir_all(root).unwrap();
        let conn = Connection::open(root.join(DB_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (
                 id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, title TEXT,
                 model TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                 time_archived INTEGER);
             CREATE TABLE session_message (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                 seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                 data TEXT NOT NULL);",
        )
        .unwrap();
        conn
    }

    fn session(
        conn: &Connection,
        id: &str,
        parent: Option<&str>,
        title: Option<&str>,
        updated: i64,
    ) {
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, title, model, time_created, time_updated)
             VALUES (?1, ?2, '/p/proyecto', ?3, ?4, ?5, ?6)",
            rusqlite::params![
                id,
                parent,
                title,
                json!({"id": "modelo-base", "providerID": "x"}).to_string(),
                DAY1,
                updated
            ],
        )
        .unwrap();
    }

    fn message(
        conn: &Connection,
        session: &str,
        seq: i64,
        kind: &str,
        ts: i64,
        data: serde_json::Value,
    ) {
        conn.execute(
            "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            rusqlite::params![format!("{session}-{seq}"), session, kind, seq, ts, data.to_string()],
        )
        .unwrap();
    }

    fn user(conn: &Connection, session: &str, seq: i64, ts: i64, text: &str) {
        message(conn, session, seq, "user", ts, json!({"text": text, "time": {"created": ts}}));
    }

    fn assistant(
        conn: &Connection,
        session: &str,
        seq: i64,
        ts: i64,
        model: &str,
        t: [i64; 5],
        cost: f64,
    ) {
        message(
            conn,
            session,
            seq,
            "assistant",
            ts,
            json!({
                "model": {"id": model, "providerID": "x"},
                "cost": cost,
                "tokens": {"input": t[0], "output": t[1], "reasoning": t[2], "cache": {"read": t[3], "write": t[4]}},
                "content": [{"type": "text", "text": "respuesta"}],
            }),
        );
    }

    fn parse_first(root: &Path) -> Option<SessionMeta> {
        let adapter = OpencodeAdapter::with_root(root);
        let src = adapter.list_sources().unwrap().into_iter().next()?;
        adapter.parse(&src).unwrap()
    }

    #[test]
    fn parses_a_normal_session() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_1", None, Some("Mi título"), DAY1 + 60_000);
        user(&conn, "ses_1", 1, DAY1 + 1_000, "primer mensaje");
        assistant(&conn, "ses_1", 2, DAY1 + 2_000, "modelo-a", [10, 20, 5, 100, 7], 0.5);
        user(&conn, "ses_1", 3, DAY1 + 3_000, "segundo\nmensaje");
        assistant(&conn, "ses_1", 4, DAY1 + 4_000, "modelo-b", [1, 2, 0, 3, 4], 0.25);
        message(&conn, "ses_1", 5, "system", DAY1 + 5_000, json!({"text": "ruido"}));
        drop(conn);

        let s = parse_first(tmp.path()).unwrap();
        assert_eq!(s.agent, "opencode");
        assert_eq!(s.id, "ses_1");
        assert_eq!(s.cwd, PathBuf::from("/p/proyecto"));
        assert_eq!(s.title, "Mi título");
        assert_eq!(s.last_prompt.as_deref(), Some("segundo mensaje"));
        assert_eq!(s.messages, 2);
        assert_eq!(s.model.as_deref(), Some("modelo-b"));
        assert_eq!(s.started_at, DAY1);
        assert_eq!(s.last_active, DAY1 + 60_000);
        // El razonamiento se suma a la salida.
        assert_eq!(s.usage, Usage { input: 11, output: 27, cache_read: 103, cache_write: 11 });
        assert_eq!(s.cost_usd, Some(0.75));
        assert_eq!(s.buckets.len(), 2);
        let a = s.buckets.iter().find(|b| b.model == "modelo-a").unwrap();
        assert_eq!(a.usage.output, 25);
        assert_eq!(a.cost_usd, Some(0.5));
        assert_eq!(s.buckets.iter().map(|b| b.cost_usd.unwrap()).sum::<f64>(), 0.75);
    }

    #[test]
    fn title_falls_back_to_the_first_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_1", None, None, DAY1 + 1);
        user(&conn, "ses_1", 1, DAY1, "arregla\n  el bug");
        drop(conn);
        assert_eq!(parse_first(tmp.path()).unwrap().title, "arregla el bug");
    }

    #[test]
    fn sessions_without_a_conversation_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_1", None, None, DAY1);
        assistant(&conn, "ses_1", 1, DAY1, "m", [1, 1, 1, 1, 1], 0.1);
        message(&conn, "ses_1", 2, "user", DAY1, json!({"text": "  "}));
        drop(conn);
        assert!(parse_first(tmp.path()).is_none());
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = OpencodeAdapter::with_root(tmp.path().join("no-existe"));
        assert!(adapter.list_sources().unwrap().is_empty());
    }

    #[test]
    fn child_sessions_add_up_to_the_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_1", None, Some("padre"), DAY1 + 10);
        user(&conn, "ses_1", 1, DAY1, "hola");
        assistant(&conn, "ses_1", 2, DAY1 + 1, "m", [1, 1, 0, 0, 0], 0.1);
        drop(conn);
        let adapter = OpencodeAdapter::with_root(tmp.path());
        let before = adapter.list_sources().unwrap();
        assert_eq!(before.len(), 1);

        let conn = open_rw(tmp.path());
        session(&conn, "ses_2", Some("ses_1"), Some("hijo"), DAY1 + 20);
        user(&conn, "ses_2", 1, DAY1 + 2, "encargo al subagente");
        assistant(&conn, "ses_2", 2, DAY1 + 3, "m", [10, 10, 0, 0, 0], 0.2);
        drop(conn);

        let after = adapter.list_sources().unwrap();
        assert_eq!(after.len(), 1, "la hija no aparece sola");
        assert_ne!(after[0].fingerprint, before[0].fingerprint);
        let s = adapter.parse(&after[0]).unwrap().unwrap();
        assert_eq!(s.usage.total(), 22);
        assert_eq!(s.messages, 1);
        assert_eq!(s.cost_usd.map(|c| (c * 100.0).round()), Some(30.0));
        assert_eq!(s.last_active, DAY1 + 20);
    }

    #[test]
    fn archived_sessions_are_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_1", None, None, DAY1);
        conn.execute("UPDATE session_v2 SET time_archived = 1", []).unwrap();
        drop(conn);
        assert!(OpencodeAdapter::with_root(tmp.path()).list_sources().unwrap().is_empty());
    }

    fn open_rw(root: &Path) -> Connection {
        Connection::open(root.join(DB_FILE)).unwrap()
    }

    #[test]
    fn resume_uses_the_session_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = make_db(tmp.path());
        session(&conn, "ses_abc", None, None, DAY1);
        user(&conn, "ses_abc", 1, DAY1, "hola");
        drop(conn);
        let s = parse_first(tmp.path()).unwrap();
        let cmd = OpencodeAdapter::with_root(tmp.path()).resume_command(&s);
        assert_eq!(cmd.cwd, PathBuf::from("/p/proyecto"));
        assert_eq!(cmd.argv, ["opencode", "--session", "ses_abc"]);
    }

    #[test]
    fn recognizes_its_process() {
        let a = OpencodeAdapter::with_root("/x");
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(a.matches_process("opencode", &argv(&["opencode", "-s", "ses_1"])));
        assert!(a.matches_process("bun", &argv(&["bun", "/opt/opencode"])));
        assert!(!a.matches_process("zsh", &argv(&["zsh"])));
    }

    /// Lee el almacén real de esta máquina. Solo imprime conteos.
    /// `cargo test -p mando-adapters --features opencode -- --ignored --nocapture real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = OpencodeAdapter::new();
        let started = std::time::Instant::now();
        let sources = adapter.list_sources().unwrap();
        let listed = started.elapsed();
        let (mut ok, mut skipped, mut failed, mut tokens, mut cost) = (0, 0, 0, 0u64, 0.0);
        for src in &sources {
            match adapter.parse(src) {
                Ok(Some(s)) => {
                    ok += 1;
                    tokens += s.usage.total();
                    cost += s.cost_usd.unwrap_or(0.0);
                }
                Ok(None) => skipped += 1,
                Err(_) => failed += 1,
            }
        }
        println!(
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} tokens={tokens} costo={cost:.2} listar={listed:?} total={:?} vivas={}",
            sources.len(),
            started.elapsed(),
            adapter.live().len()
        );
        assert_eq!(failed, 0);
    }
}
