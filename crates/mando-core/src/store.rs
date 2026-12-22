//! Estado en SQLite.
//!
//! Dos clases de tablas: caché (`sessions`, `usage_daily`), que se puede
//! borrar y se reconstruye leyendo los agentes, y datos propios (grupos
//! asignados, fijadas, ocultas, qué estaba abierto), que solo viven aquí.

use crate::host::WindowRef;
use crate::model::{SessionMeta, Usage, UsageBucket};
use crate::nudge::{Nudge, State, When};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Subir este número descarta la caché y fuerza a releer las sesiones.
const CACHE_VERSION: i64 = 2;

const CACHE_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
  agent TEXT NOT NULL, id TEXT NOT NULL, fingerprint TEXT NOT NULL,
  empty INTEGER NOT NULL DEFAULT 0,
  cwd TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '', last_prompt TEXT,
  branch TEXT, model TEXT,
  started_at INTEGER NOT NULL DEFAULT 0, last_active INTEGER NOT NULL DEFAULT 0,
  messages INTEGER NOT NULL DEFAULT 0,
  input INTEGER NOT NULL DEFAULT 0, output INTEGER NOT NULL DEFAULT 0,
  cache_read INTEGER NOT NULL DEFAULT 0, cache_write INTEGER NOT NULL DEFAULT 0,
  cost_usd REAL, cost_partial INTEGER NOT NULL DEFAULT 0, source TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (agent, id));
CREATE INDEX IF NOT EXISTS sessions_recent ON sessions (last_active DESC);
CREATE TABLE IF NOT EXISTS usage_daily (
  agent TEXT NOT NULL, id TEXT NOT NULL, day TEXT NOT NULL, model TEXT NOT NULL,
  input INTEGER NOT NULL, output INTEGER NOT NULL,
  cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, cost_usd REAL,
  PRIMARY KEY (agent, id, day, model));
"#;

const OWN_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS project_group (cwd TEXT PRIMARY KEY, grp TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS project_agent (cwd TEXT PRIMARY KEY, agent TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS session_user (
  agent TEXT NOT NULL, id TEXT NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0, hidden INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (agent, id));
CREATE TABLE IF NOT EXISTS live (
  agent TEXT NOT NULL, id TEXT NOT NULL, pid INTEGER NOT NULL, cwd TEXT NOT NULL,
  status TEXT NOT NULL, host_pid INTEGER, host_window INTEGER,
  last_seen INTEGER NOT NULL,
  PRIMARY KEY (agent, id));
CREATE TABLE IF NOT EXISTS restore_set (
  agent TEXT NOT NULL, id TEXT NOT NULL, cwd TEXT NOT NULL, closed_at INTEGER NOT NULL,
  PRIMARY KEY (agent, id));
CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS usage_kept (
  agent TEXT NOT NULL, id TEXT NOT NULL, cwd TEXT NOT NULL DEFAULT '',
  day TEXT NOT NULL, model TEXT NOT NULL,
  input INTEGER NOT NULL, output INTEGER NOT NULL,
  cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, cost_usd REAL,
  cost_partial INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (agent, id, day, model));
CREATE TABLE IF NOT EXISTS nudges (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  agent TEXT NOT NULL, session TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
  text TEXT NOT NULL, at INTEGER NOT NULL, quota_minutes INTEGER,
  host_pid INTEGER, host_window INTEGER,
  created_at INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'pending',
  done_at INTEGER, note TEXT);
"#;

pub struct Store {
    conn: Connection,
}

/// Sesión indexada más las marcas propias de mando.
#[derive(Debug, Clone)]
pub struct SessionRow {
    /// Sin `buckets`; el uso por día se consulta con [`Store::usage_rows`].
    pub meta: SessionMeta,
    pub pinned: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveRow {
    pub agent: String,
    pub id: String,
    pub pid: u32,
    pub cwd: PathBuf,
    pub status: String,
    pub window: Option<WindowRef>,
    pub last_seen: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoreRow {
    pub agent: String,
    pub id: String,
    pub cwd: PathBuf,
    pub closed_at: i64,
}

#[derive(Debug, Clone)]
pub struct UsageRow {
    pub agent: String,
    pub id: String,
    pub cwd: PathBuf,
    pub day: String,
    pub model: String,
    pub usage: Usage,
    pub cost_usd: Option<f64>,
    /// El costo de la sesión de la que sale esta fila está incompleto.
    pub cost_partial: bool,
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Copia el consumo de una sesión a `usage_kept`: lo gastado se sigue
/// contando aunque la sesión deje de estar en disco.
fn keep_usage_of(conn: &Connection, agent: &str, id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT OR REPLACE INTO usage_kept
           (agent, id, cwd, day, model, input, output, cache_read, cache_write, cost_usd, cost_partial)
         SELECT d.agent, d.id, s.cwd, d.day, d.model,
                d.input, d.output, d.cache_read, d.cache_write, d.cost_usd, s.cost_partial
         FROM usage_daily d
         JOIN sessions s ON s.agent = d.agent AND s.id = d.id
         WHERE d.agent = ?1 AND d.id = ?2",
        params![agent, id],
    )
}

fn usage_at(row: &Row, first: usize) -> rusqlite::Result<Usage> {
    Ok(Usage {
        input: row.get::<_, i64>(first)? as u64,
        output: row.get::<_, i64>(first + 1)? as u64,
        cache_read: row.get::<_, i64>(first + 2)? as u64,
        cache_write: row.get::<_, i64>(first + 3)? as u64,
    })
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("no se pudo crear {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("no se pudo abrir {}", path.display()))?;
        Self::init(conn)
    }

    pub fn in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Store> {
        // El vigilante y la TUI escriben a la vez: WAL y espera en vez de error.
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != CACHE_VERSION {
            conn.execute_batch("DROP TABLE IF EXISTS sessions; DROP TABLE IF EXISTS usage_daily;")?;
            conn.execute_batch(&format!("PRAGMA user_version = {CACHE_VERSION};"))?;
        }
        conn.execute_batch(CACHE_TABLES)?;
        conn.execute_batch(OWN_TABLES)?;
        Ok(Store { conn })
    }

    // ---- caché de sesiones -------------------------------------------------

    /// Huella guardada de cada sesión de un agente, incluidas las vacías.
    pub fn fingerprints(&self, agent: &str) -> Result<HashMap<String, String>> {
        let mut stmt =
            self.conn.prepare("SELECT id, fingerprint FROM sessions WHERE agent = ?1")?;
        let rows = stmt.query_map([agent], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Por fuente de un agente: su huella y si la caché la tiene por vacía
    /// (leída, pero sin conversación que mostrar).
    pub fn index_state(&self, agent: &str) -> Result<HashMap<String, (String, bool)>> {
        let mut stmt =
            self.conn.prepare("SELECT id, fingerprint, empty FROM sessions WHERE agent = ?1")?;
        let rows =
            stmt.query_map([agent], |r| Ok((r.get(0)?, (r.get(1)?, r.get::<_, i64>(2)? != 0))))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Aplica el resultado de un reindexado en una sola transacción.
    /// `parsed` trae `None` para las fuentes que no son una conversación: se
    /// recuerda su huella para no releerlas. De las que ya no están
    /// (`removed`) se va la sesión y se queda su consumo.
    pub fn apply_index(
        &self,
        agent: &str,
        parsed: &[(String, String, Option<SessionMeta>)],
        removed: &[String],
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (id, fingerprint, meta) in parsed {
            tx.execute("DELETE FROM usage_daily WHERE agent = ?1 AND id = ?2", params![agent, id])?;
            match meta {
                None => {
                    tx.execute(
                        "INSERT OR REPLACE INTO sessions (agent, id, fingerprint, empty) VALUES (?1, ?2, ?3, 1)",
                        params![agent, id, fingerprint],
                    )?;
                }
                Some(m) => {
                    // Volvió a estar en disco: su consumo se cuenta de ahí.
                    tx.execute(
                        "DELETE FROM usage_kept WHERE agent = ?1 AND id = ?2",
                        params![agent, id],
                    )?;
                    tx.execute(
                        "INSERT OR REPLACE INTO sessions (agent, id, fingerprint, empty, cwd, title,
                           last_prompt, branch, model, started_at, last_active, messages,
                           input, output, cache_read, cache_write, cost_usd, source, cost_partial)
                         VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                        params![
                            agent,
                            id,
                            fingerprint,
                            text(&m.cwd),
                            m.title,
                            m.last_prompt,
                            m.branch,
                            m.model,
                            m.started_at,
                            m.last_active,
                            m.messages,
                            m.usage.input as i64,
                            m.usage.output as i64,
                            m.usage.cache_read as i64,
                            m.usage.cache_write as i64,
                            m.cost_usd,
                            text(&m.source),
                            m.cost_partial,
                        ],
                    )?;
                    for b in &m.buckets {
                        tx.execute(
                            "INSERT OR REPLACE INTO usage_daily
                               (agent, id, day, model, input, output, cache_read, cache_write, cost_usd)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                            params![
                                agent,
                                id,
                                b.day,
                                b.model,
                                b.usage.input as i64,
                                b.usage.output as i64,
                                b.usage.cache_read as i64,
                                b.usage.cache_write as i64,
                                b.cost_usd,
                            ],
                        )?;
                    }
                }
            }
        }
        for id in removed {
            keep_usage_of(&tx, agent, id)?;
            tx.execute("DELETE FROM sessions WHERE agent = ?1 AND id = ?2", params![agent, id])?;
            tx.execute("DELETE FROM usage_daily WHERE agent = ?1 AND id = ?2", params![agent, id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Guarda aparte el consumo de esas sesiones antes de borrarlas del
    /// disco: así no depende de quién note primero que ya no están.
    pub fn keep_usage(&self, agent: &str, ids: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for id in ids {
            keep_usage_of(&tx, agent, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Todas las sesiones reales, de la más reciente a la más antigua.
    pub fn sessions(&self) -> Result<Vec<SessionRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.agent, s.id, s.cwd, s.title, s.last_prompt, s.branch, s.model,
                    s.started_at, s.last_active, s.messages,
                    s.input, s.output, s.cache_read, s.cache_write, s.cost_usd, s.source,
                    COALESCE(u.pinned, 0), COALESCE(u.hidden, 0), s.cost_partial
             FROM sessions s
             LEFT JOIN session_user u ON u.agent = s.agent AND u.id = s.id
             WHERE s.empty = 0
             ORDER BY s.last_active DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionRow {
                meta: SessionMeta {
                    agent: r.get(0)?,
                    id: r.get(1)?,
                    cwd: PathBuf::from(r.get::<_, String>(2)?),
                    title: r.get(3)?,
                    last_prompt: r.get(4)?,
                    branch: r.get(5)?,
                    model: r.get(6)?,
                    started_at: r.get(7)?,
                    last_active: r.get(8)?,
                    messages: r.get(9)?,
                    usage: usage_at(r, 10)?,
                    cost_usd: r.get(14)?,
                    cost_partial: r.get::<_, i64>(18)? != 0,
                    buckets: Vec::new(),
                    source: PathBuf::from(r.get::<_, String>(15)?),
                },
                pinned: r.get::<_, i64>(16)? != 0,
                hidden: r.get::<_, i64>(17)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Carpeta de una sesión indexada.
    pub fn session_cwd(&self, agent: &str, id: &str) -> Result<Option<PathBuf>> {
        let cwd: Option<String> = self
            .conn
            .query_row(
                "SELECT cwd FROM sessions WHERE agent = ?1 AND id = ?2 AND empty = 0",
                params![agent, id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(cwd.map(PathBuf::from))
    }

    /// Ids de las sesiones de un agente en una carpeta, la más reciente primero.
    pub fn latest_in(&self, agent: &str, cwd: &Path) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM sessions WHERE agent = ?1 AND cwd = ?2 AND empty = 0
             ORDER BY last_active DESC",
        )?;
        let rows = stmt.query_map(params![agent, text(cwd)], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Uso por sesión, día y modelo desde `since_day` (`AAAA-MM-DD`) inclusive.
    /// Incluye el de las sesiones que ya no están en disco.
    pub fn usage_rows(&self, since_day: Option<&str>) -> Result<Vec<UsageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.agent, d.id, s.cwd, d.day, d.model,
                    d.input, d.output, d.cache_read, d.cache_write, d.cost_usd, s.cost_partial
             FROM usage_daily d
             JOIN sessions s ON s.agent = d.agent AND s.id = d.id
             WHERE d.day >= ?1
             UNION ALL
             SELECT k.agent, k.id, k.cwd, k.day, k.model,
                    k.input, k.output, k.cache_read, k.cache_write, k.cost_usd, k.cost_partial
             FROM usage_kept k
             WHERE k.day >= ?1
               AND NOT EXISTS (SELECT 1 FROM sessions s
                               WHERE s.agent = k.agent AND s.id = k.id AND s.empty = 0)",
        )?;
        let rows = stmt.query_map([since_day.unwrap_or("")], |r| {
            Ok(UsageRow {
                agent: r.get(0)?,
                id: r.get(1)?,
                cwd: PathBuf::from(r.get::<_, String>(2)?),
                day: r.get(3)?,
                model: r.get(4)?,
                usage: usage_at(r, 5)?,
                cost_usd: r.get(9)?,
                cost_partial: r.get::<_, i64>(10)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- datos propios -----------------------------------------------------

    pub fn group_overrides(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut stmt = self.conn.prepare("SELECT cwd, grp FROM project_group")?;
        let rows =
            stmt.query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Asigna una carpeta a un grupo; `None` quita la asignación.
    pub fn set_group_override(&self, cwd: &Path, group: Option<&str>) -> Result<()> {
        match group {
            Some(g) => self.conn.execute(
                "INSERT OR REPLACE INTO project_group (cwd, grp) VALUES (?1, ?2)",
                params![text(cwd), g],
            )?,
            None => self.conn.execute("DELETE FROM project_group WHERE cwd = ?1", [text(cwd)])?,
        };
        Ok(())
    }

    /// El agente con que se abre lo nuevo en cada carpeta que tiene uno
    /// asignado.
    pub fn agent_defaults(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut stmt = self.conn.prepare("SELECT cwd, agent FROM project_agent ORDER BY cwd")?;
        let rows =
            stmt.query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Asigna un agente a una carpeta; `None` quita la asignación.
    pub fn set_agent_default(&self, cwd: &Path, agent: Option<&str>) -> Result<()> {
        match agent {
            Some(a) => self.conn.execute(
                "INSERT OR REPLACE INTO project_agent (cwd, agent) VALUES (?1, ?2)",
                params![text(cwd), a],
            )?,
            None => self.conn.execute("DELETE FROM project_agent WHERE cwd = ?1", [text(cwd)])?,
        };
        Ok(())
    }

    pub fn set_pinned(&self, agent: &str, id: &str, pinned: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_user (agent, id, pinned) VALUES (?1, ?2, ?3)
             ON CONFLICT (agent, id) DO UPDATE SET pinned = excluded.pinned",
            params![agent, id, pinned],
        )?;
        Ok(())
    }

    pub fn set_hidden(&self, agent: &str, id: &str, hidden: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_user (agent, id, hidden) VALUES (?1, ?2, ?3)
             ON CONFLICT (agent, id) DO UPDATE SET hidden = excluded.hidden",
            params![agent, id, hidden],
        )?;
        Ok(())
    }

    // ---- sesiones vivas y conjunto a restaurar -----------------------------

    pub fn live_rows(&self) -> Result<Vec<LiveRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT agent, id, pid, cwd, status, host_pid, host_window, last_seen FROM live",
        )?;
        let rows = stmt.query_map([], |r| {
            let host_pid: Option<u32> = r.get(5)?;
            let host_window: Option<i64> = r.get(6)?;
            Ok(LiveRow {
                agent: r.get(0)?,
                id: r.get(1)?,
                pid: r.get(2)?,
                cwd: PathBuf::from(r.get::<_, String>(3)?),
                status: r.get(4)?,
                window: host_pid
                    .zip(host_window)
                    .map(|(host_pid, w)| WindowRef { host_pid, window_id: w as u64 }),
                last_seen: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn upsert_live(&self, row: &LiveRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO live (agent, id, pid, cwd, status, host_pid, host_window, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.agent,
                row.id,
                row.pid,
                text(&row.cwd),
                row.status,
                row.window.map(|w| w.host_pid),
                row.window.map(|w| w.window_id as i64),
                row.last_seen,
            ],
        )?;
        Ok(())
    }

    pub fn prune_live(&self, older_than: i64) -> Result<()> {
        self.conn.execute("DELETE FROM live WHERE last_seen < ?1", [older_than])?;
        Ok(())
    }

    pub fn clear_live(&self) -> Result<()> {
        self.conn.execute("DELETE FROM live", [])?;
        Ok(())
    }

    pub fn restore_set(&self) -> Result<Vec<RestoreRow>> {
        let mut stmt = self.conn.prepare("SELECT agent, id, cwd, closed_at FROM restore_set")?;
        let rows = stmt.query_map([], |r| {
            Ok(RestoreRow {
                agent: r.get(0)?,
                id: r.get(1)?,
                cwd: PathBuf::from(r.get::<_, String>(2)?),
                closed_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn replace_restore_set(&self, rows: &[RestoreRow]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM restore_set", [])?;
        for r in rows {
            tx.execute(
                "INSERT OR REPLACE INTO restore_set (agent, id, cwd, closed_at) VALUES (?1, ?2, ?3, ?4)",
                params![r.agent, r.id, text(&r.cwd), r.closed_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_from_restore_set(&self, agent: &str, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM restore_set WHERE agent = ?1 AND id = ?2", params![agent, id])?;
        Ok(())
    }

    // ---- textos programados («continúa») -----------------------------------

    /// Guarda un texto programado y devuelve su id. Una sesión tiene uno
    /// pendiente como mucho: el nuevo reemplaza al que hubiera.
    pub fn add_nudge(&self, nudge: &Nudge) -> Result<i64> {
        let (at, minutes) = match nudge.when {
            When::At(at) => (at, None),
            When::Quota { minutes, reset } => (reset, Some(minutes)),
        };
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE nudges SET state = 'cancelled', done_at = ?3, note = 'reemplazado por otro'
             WHERE agent = ?1 AND session = ?2 AND state = 'pending'",
            params![nudge.agent, nudge.session, nudge.created_at],
        )?;
        tx.execute(
            "INSERT INTO nudges
               (agent, session, title, text, at, quota_minutes, host_pid, host_window, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                nudge.agent,
                nudge.session,
                nudge.title,
                nudge.text,
                at,
                minutes,
                nudge.window.map(|w| w.host_pid),
                nudge.window.map(|w| w.window_id as i64),
                nudge.created_at,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Los que faltan por escribir y los que terminaron de `done_since` en
    /// adelante, del más viejo al más nuevo.
    pub fn nudges(&self, done_since: i64) -> Result<Vec<Nudge>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, agent, session, title, text, at, quota_minutes, host_pid, host_window,
                    created_at, state, done_at, note
             FROM nudges
             WHERE state IN ('pending', 'sending') OR done_at >= ?1
             ORDER BY id",
        )?;
        let rows = stmt.query_map([done_since], |r| {
            let at: i64 = r.get(5)?;
            let host_pid: Option<u32> = r.get(7)?;
            let host_window: Option<i64> = r.get(8)?;
            Ok(Nudge {
                id: r.get(0)?,
                agent: r.get(1)?,
                session: r.get(2)?,
                title: r.get(3)?,
                text: r.get(4)?,
                when: match r.get::<_, Option<u32>>(6)? {
                    Some(minutes) => When::Quota { minutes, reset: at },
                    None => When::At(at),
                },
                window: host_pid
                    .zip(host_window)
                    .map(|(host_pid, w)| WindowRef { host_pid, window_id: w as u64 }),
                created_at: r.get(9)?,
                state: State::parse(&r.get::<_, String>(10)?),
                done_at: r.get(11)?,
                note: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Lo toma para escribirlo. El panel y el vigilante miran lo mismo: solo
    /// uno recibe `true`, y solo ese escribe.
    pub fn claim_nudge(&self, id: i64) -> Result<bool> {
        let taken = self.conn.execute(
            "UPDATE nudges SET state = 'sending' WHERE id = ?1 AND state = 'pending'",
            [id],
        )?;
        Ok(taken == 1)
    }

    pub fn finish_nudge(&self, id: i64, state: State, note: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE nudges SET state = ?2, note = ?3, done_at = ?4 WHERE id = ?1",
            params![id, state.as_str(), note, now],
        )?;
        Ok(())
    }

    /// Quita el pendiente de una sesión. Dice si había alguno.
    pub fn cancel_nudge(&self, agent: &str, session: &str, now: i64) -> Result<bool> {
        let gone = self.conn.execute(
            "UPDATE nudges SET state = 'cancelled', done_at = ?3
             WHERE agent = ?1 AND session = ?2 AND state = 'pending'",
            params![agent, session, now],
        )?;
        Ok(gone > 0)
    }

    /// Olvida los que terminaron antes de `done_before`.
    pub fn prune_nudges(&self, done_before: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM nudges WHERE state NOT IN ('pending', 'sending') AND done_at < ?1",
            [done_before],
        )?;
        Ok(())
    }

    // ---- clave/valor -------------------------------------------------------

    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT v FROM kv WHERE k = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute("INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)", params![key, value])?;
        Ok(())
    }
}

/// Sesión mínima para pruebas de este crate y de los que dependen de él.
pub fn sample_session(agent: &str, id: &str, cwd: &str, last_active: i64) -> SessionMeta {
    SessionMeta {
        agent: agent.into(),
        id: id.into(),
        cwd: cwd.into(),
        title: format!("sesión {id}"),
        last_prompt: None,
        branch: Some("main".into()),
        model: Some("modelo".into()),
        started_at: last_active - 1000,
        last_active,
        messages: 2,
        usage: Usage { input: 10, output: 20, cache_read: 30, cache_write: 40 },
        cost_usd: Some(1.5),
        cost_partial: false,
        buckets: vec![UsageBucket {
            day: "2026-12-01".into(),
            model: "modelo".into(),
            usage: Usage { input: 10, output: 20, cache_read: 30, cache_write: 40 },
            cost_usd: Some(1.5),
        }],
        source: format!("/store/{id}").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed(store: &Store, id: &str, cwd: &str, at: i64) {
        let s = sample_session("claude", id, cwd, at);
        store.apply_index("claude", &[(id.into(), "fp1".into(), Some(s))], &[]).unwrap();
    }

    fn nudge(session: &str, when: When, created_at: i64) -> Nudge {
        Nudge {
            id: 0,
            agent: "codex".into(),
            session: session.into(),
            title: "Importador".into(),
            text: "continua".into(),
            when,
            window: Some(WindowRef { host_pid: 7, window_id: 3 }),
            created_at,
            state: State::Pending,
            done_at: None,
            note: None,
        }
    }

    #[test]
    fn a_scheduled_text_is_kept_claimed_once_and_closed() {
        let store = Store::in_memory().unwrap();
        let first = store.add_nudge(&nudge("a", When::At(500), 10)).unwrap();
        let quota = When::Quota { minutes: 300, reset: 900 };
        let other = store.add_nudge(&nudge("b", quota, 11)).unwrap();

        let kept = store.nudges(i64::MAX).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0], Nudge { id: first, ..nudge("a", When::At(500), 10) });
        assert_eq!(kept[1].when, quota);

        // Otro para la misma sesión reemplaza al pendiente.
        let second = store.add_nudge(&nudge("a", When::At(700), 20)).unwrap();
        let pending: Vec<i64> = store.nudges(i64::MAX).unwrap().iter().map(|n| n.id).collect();
        assert_eq!(pending, [other, second]);

        // Dos lo ven vencido a la vez: lo toma uno solo.
        assert!(store.claim_nudge(second).unwrap());
        assert!(!store.claim_nudge(second).unwrap());
        store.finish_nudge(second, State::Sent, "ventana 3", 800).unwrap();
        assert!(!store.claim_nudge(second).unwrap(), "lo ya enviado no se vuelve a tomar");

        assert!(store.cancel_nudge("codex", "b", 810).unwrap());
        assert!(!store.cancel_nudge("codex", "b", 811).unwrap(), "ya no había pendiente");

        // Lo terminado se ve mientras sea reciente, y después se olvida.
        let states = |since| -> Vec<(i64, State)> {
            store.nudges(since).unwrap().iter().map(|n| (n.id, n.state)).collect()
        };
        assert_eq!(
            states(0),
            [(first, State::Cancelled), (other, State::Cancelled), (second, State::Sent)]
        );
        assert_eq!(states(805), [(other, State::Cancelled)]);
        store.prune_nudges(805).unwrap();
        assert_eq!(states(0), [(other, State::Cancelled)]);
    }

    #[test]
    fn index_roundtrip_and_removal() {
        let store = Store::in_memory().unwrap();
        indexed(&store, "a", "/p/x", 100);
        indexed(&store, "b", "/p/x", 200);
        store.apply_index("claude", &[("vacía".into(), "fp9".into(), None)], &[]).unwrap();

        let rows = store.sessions().unwrap();
        assert_eq!(rows.iter().map(|r| r.meta.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(rows[0].meta.usage.total(), 100);
        assert_eq!(rows[0].meta.cost_usd, Some(1.5));
        // Las vacías no se listan, pero su huella se recuerda.
        assert_eq!(store.fingerprints("claude").unwrap().len(), 3);
        assert_eq!(store.latest_in("claude", Path::new("/p/x")).unwrap(), ["b", "a"]);
        assert_eq!(store.session_cwd("claude", "a").unwrap(), Some(PathBuf::from("/p/x")));
        assert_eq!(store.session_cwd("claude", "vacía").unwrap(), None);
        assert_eq!(store.session_cwd("codex", "a").unwrap(), None);

        assert_eq!(store.usage_rows(None).unwrap().len(), 2);
        assert_eq!(store.usage_rows(Some("2026-12-02")).unwrap().len(), 0);

        store.apply_index("claude", &[], &["a".into()]).unwrap();
        assert_eq!(store.sessions().unwrap().len(), 1);
        assert_eq!(store.fingerprints("claude").unwrap().len(), 2);
    }

    #[test]
    fn usage_outlives_the_session_it_came_from() {
        let total = |store: &Store| -> u64 {
            store.usage_rows(None).unwrap().iter().map(|row| row.usage.total()).sum()
        };
        let store = Store::in_memory().unwrap();
        indexed(&store, "a", "/p/x", 100);
        indexed(&store, "b", "/p/y", 200);
        let before = total(&store);

        // Se borra del disco: la sesión se va, lo que gastó se sigue contando.
        store.apply_index("claude", &[], &["a".into()]).unwrap();
        assert_eq!(store.sessions().unwrap().len(), 1);
        let rows = store.usage_rows(None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(total(&store), before);
        let kept = rows.iter().find(|row| row.id == "a").unwrap();
        assert_eq!((kept.cwd.as_path(), kept.day.as_str()), (Path::new("/p/x"), "2026-12-01"));
        assert_eq!(store.usage_rows(Some("2026-12-02")).unwrap().len(), 0);

        // Guardarlo antes de borrar no lo cuenta dos veces…
        store.keep_usage("claude", &["b".into()]).unwrap();
        assert_eq!(total(&store), before);
        // …ni que la sesión vuelva a aparecer en disco.
        indexed(&store, "a", "/p/x", 100);
        assert_eq!(store.usage_rows(None).unwrap().len(), 2);
        assert_eq!(total(&store), before);
    }

    #[test]
    fn reindexing_a_session_replaces_its_buckets() {
        let store = Store::in_memory().unwrap();
        indexed(&store, "a", "/p/x", 100);
        let mut again = sample_session("claude", "a", "/p/x", 300);
        again.buckets[0].day = "2026-12-05".into();
        store.apply_index("claude", &[("a".into(), "fp2".into(), Some(again))], &[]).unwrap();
        let usage = store.usage_rows(None).unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].day, "2026-12-05");
    }

    #[test]
    fn user_marks_survive_reindex() {
        let store = Store::in_memory().unwrap();
        indexed(&store, "a", "/p/x", 100);
        store.set_pinned("claude", "a", true).unwrap();
        store.set_hidden("claude", "a", true).unwrap();
        store.set_pinned("claude", "a", false).unwrap();
        indexed(&store, "a", "/p/x", 500);
        let row = &store.sessions().unwrap()[0];
        assert!(!row.pinned);
        assert!(row.hidden);
    }

    #[test]
    fn overrides_live_restore_and_kv() {
        let store = Store::in_memory().unwrap();
        store.set_group_override(Path::new("/p/x"), Some("andes")).unwrap();
        assert_eq!(
            store.group_overrides().unwrap(),
            [(PathBuf::from("/p/x"), "andes".to_string())]
        );
        store.set_group_override(Path::new("/p/x"), None).unwrap();
        assert!(store.group_overrides().unwrap().is_empty());

        store.set_agent_default(Path::new("/p/x"), Some("codex")).unwrap();
        store.set_agent_default(Path::new("/p/x"), Some("agy")).unwrap();
        assert_eq!(store.agent_defaults().unwrap(), [(PathBuf::from("/p/x"), "agy".to_string())]);
        store.set_agent_default(Path::new("/p/x"), None).unwrap();
        assert!(store.agent_defaults().unwrap().is_empty());

        let live = LiveRow {
            agent: "claude".into(),
            id: "a".into(),
            pid: 7,
            cwd: "/p/x".into(),
            status: "idle".into(),
            window: Some(WindowRef { host_pid: 99, window_id: 3 }),
            last_seen: 1000,
        };
        store.upsert_live(&live).unwrap();
        assert_eq!(store.live_rows().unwrap(), std::slice::from_ref(&live));
        store.prune_live(1001).unwrap();
        assert!(store.live_rows().unwrap().is_empty());

        let r =
            RestoreRow { agent: "claude".into(), id: "a".into(), cwd: "/p/x".into(), closed_at: 5 };
        store.replace_restore_set(std::slice::from_ref(&r)).unwrap();
        assert_eq!(store.restore_set().unwrap(), [r]);
        store.remove_from_restore_set("claude", "a").unwrap();
        assert!(store.restore_set().unwrap().is_empty());

        assert_eq!(store.kv_get("k").unwrap(), None);
        store.kv_set("k", "v").unwrap();
        assert_eq!(store.kv_get("k").unwrap().as_deref(), Some("v"));
    }
}
