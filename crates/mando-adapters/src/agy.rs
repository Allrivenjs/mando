//! Antigravity CLI (`agy`).
//!
//! En disco, bajo `~/.gemini/antigravity-cli` (la misma `.gemini` de Gemini
//! CLI), todo SQLite en modo WAL que agy puede tener abierto: aquí solo se
//! lee y nunca se escribe.
//! - `conversation_summaries.db`, tabla `conversation_summaries`: una fila
//!   por conversación con título, `workspace_uris` (un arreglo JSON de
//!   `file://…`), `step_count` y `last_modified_time`. Trae también las
//!   conversaciones del editor Antigravity, que no tienen archivo aquí y no
//!   se listan.
//! - `conversations/<id>.db`, tabla `steps`: un paso por fila, con
//!   `step_type` y dos mensajes protobuf, `metadata` y `step_payload`. No
//!   hay esquema publicado: se leen por número de campo, y solo estos, vistos
//!   en las conversaciones de la versión 1.5.11:
//!   - `metadata.1`: cuándo se creó el paso (`{1: segundos, 2: nanos}`).
//!   - `metadata.9`, en los pasos del modelo (tipo 15): su consumo.
//!     `{1: modelo (número), 2: entrada sin caché, 3: salida, 5: leído de
//!     caché}`. La salida ya incluye el razonamiento (`9` + `10` = `3`).
//!   - `step_payload.19.2`, en los pasos de la persona (tipo 14): lo que
//!     escribió.
//! - `conversations/<id>.db`, tabla `gen_metadata`: una fila por llamada al
//!   modelo. De ahí sale el nombre del modelo: `data.1.3` es el mismo número
//!   y `data.1.19` su nombre (`gemini-3.8-flash`).
//!
//! agy no anota costo: el consumo queda en tokens.
//!
//! En los datos con que se probó, cada conversación trae un solo paso de la
//! persona. Que los mensajes siguientes lleguen también como tipo 14 es lo
//! esperable, pero no se ha visto.

use crate::common::{Buckets, plain_name, title_from_prompt};
use anyhow::{Context, Result};
use mando_core::adapter::{AgentAdapter, AgentCommand, SourceRef};
use mando_core::model::{SessionMeta, Usage};
use mando_core::util::{home, parse_ts};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ID: &str = "agy";

const DIR: &str = "antigravity-cli";
const SUMMARIES: &str = "conversation_summaries.db";
const CONVERSATIONS: &str = "conversations";
/// Paso escrito por la persona.
const STEP_USER: i64 = 14;
/// Paso del modelo: el que trae consumo.
const STEP_MODEL: i64 = 15;
/// Cuánto texto de un mensaje se conserva.
const CLIP_CHARS: usize = 400;
/// Las filas de `gen_metadata` traen a veces la petición entera. El nombre
/// del modelo se busca de la más chica a la más grande y nunca en una mayor
/// que esto.
const GEN_MAX_BYTES: i64 = 4 * 1024 * 1024;
const UNKNOWN_MODEL: &str = "unknown";

pub struct AgyAdapter {
    root: PathBuf,
}

impl AgyAdapter {
    pub fn new() -> Self {
        // Cuelga de la `.gemini` de Gemini CLI, que se mueve con
        // `$GEMINI_CLI_HOME`. Que agy también lo respete no está
        // comprobado; sin esa variable es `~/.gemini`, que sí.
        let base = std::env::var_os("GEMINI_CLI_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(home);
        Self::with_root(base.join(".gemini").join(DIR))
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        AgyAdapter { root: root.into() }
    }

    fn summaries(&self) -> PathBuf {
        self.root.join(SUMMARIES)
    }
}

impl Default for AgyAdapter {
    fn default() -> Self {
        Self::new()
    }
}

// ---- SQLite -----------------------------------------------------------------

/// La ruta como la pide SQLite en una URI: `file:` y lo demás escapado.
fn sqlite_uri(path: &Path, query: &str) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file:");
    // `C:/…` necesita una barra delante para no leerse como un servidor.
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' | b':' => {
                uri.push(char::from(byte))
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri.push_str(query);
    uri
}

/// Abre una base solo para leer, sin dejar nada al lado. Una base en modo
/// WAL abierta de la forma normal crea sus archivos `-wal` y `-shm` aunque
/// solo se lea: con cientos de conversaciones serían cientos de archivos
/// que agy no puso. Si no hay nada pendiente en el WAL, todo está en el
/// archivo principal y se abre como inmutable, que no crea ninguno. Si lo
/// hay (agy la está usando o no alcanzó a cerrar), se abre normal para ver
/// también eso, y los dos archivos ya existen.
fn open_ro(path: &Path) -> Result<Connection> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let pending = Path::new(&wal).metadata().is_ok_and(|meta| meta.len() > 0);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if pending {
        Connection::open_with_flags(path, flags)
    } else {
        Connection::open_with_flags(
            sqlite_uri(path, "?immutable=1"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    }
    .with_context(|| format!("abrir {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

// ---- protobuf ---------------------------------------------------------------

enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// Los campos de un mensaje protobuf, en el orden en que vienen. Ante algo
/// que no cuadra deja de dar campos: no se inventa nada con medio mensaje.
struct Fields<'a> {
    buf: &'a [u8],
}

fn fields(buf: &[u8]) -> Fields<'_> {
    Fields { buf }
}

impl<'a> Fields<'a> {
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for (index, byte) in self.buf.iter().copied().enumerate().take(10) {
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                self.buf = &self.buf[index + 1..];
                return Some(value);
            }
        }
        None
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.buf.len() {
            return None;
        }
        let (head, rest) = self.buf.split_at(len);
        self.buf = rest;
        Some(head)
    }

    fn field(&mut self) -> Option<(u64, Option<Value<'a>>)> {
        let key = self.varint()?;
        let value = match key & 7 {
            0 => Some(Value::Number(self.varint()?)),
            2 => {
                let len = usize::try_from(self.varint()?).ok()?;
                Some(Value::Bytes(self.take(len)?))
            }
            // Números de ancho fijo: aquí no se usa ninguno.
            1 => self.take(8).map(|_| None)?,
            5 => self.take(4).map(|_| None)?,
            _ => return None,
        };
        Some((key >> 3, value))
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        while !self.buf.is_empty() {
            match self.field() {
                Some((number, Some(value))) => return Some((number, value)),
                Some((_, None)) => {}
                None => self.buf = &[],
            }
        }
        None
    }
}

/// El primer campo `number` que sea un mensaje o un texto.
fn bytes_of(buf: &[u8], number: u64) -> Option<&[u8]> {
    fields(buf).find_map(|(n, value)| match value {
        Value::Bytes(bytes) if n == number => Some(bytes),
        _ => None,
    })
}

fn number_of(buf: &[u8], number: u64) -> Option<u64> {
    fields(buf).find_map(|(n, value)| match value {
        Value::Number(v) if n == number => Some(v),
        _ => None,
    })
}

/// `{1: segundos, 2: nanos}` a milisegundos.
fn timestamp_ms(buf: &[u8]) -> Option<i64> {
    let secs = i64::try_from(number_of(buf, 1)?).ok()?;
    let nanos = i64::try_from(number_of(buf, 2).unwrap_or(0)).ok()?;
    (secs > 0).then(|| secs.saturating_mul(1000).saturating_add(nanos / 1_000_000))
}

/// Consumo de un paso del modelo y el número de su modelo.
fn usage_of(buf: &[u8]) -> (Option<u64>, Usage) {
    let mut model = None;
    let mut usage = Usage::default();
    for (number, value) in fields(buf) {
        let Value::Number(v) = value else { continue };
        match number {
            1 => model = Some(v),
            2 => usage.input = v,
            3 => usage.output = v,
            5 => usage.cache_read = v,
            _ => {}
        }
    }
    (model, usage)
}

// ---- carpetas y fechas ------------------------------------------------------

/// `file:///home/ana/mi%20proyecto` a su ruta. En Windows las URI vienen
/// como `file:///c%3A/Users/ana`: la barra de delante sobra.
fn path_of_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw = rest.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut at = 0;
    while at < raw.len() {
        let hex = (raw[at] == b'%')
            .then(|| rest.get(at + 1..at + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) => {
                bytes.push(byte);
                at += 3;
            }
            None => {
                bytes.push(raw[at]);
                at += 1;
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let drive = text.as_bytes();
    let windows = drive.len() > 2 && drive[0] == b'/' && drive[2] == b':';
    let text = if windows && drive[1].is_ascii_alphabetic() { &text[1..] } else { &text[..] };
    (!text.is_empty()).then(|| PathBuf::from(text))
}

/// La carpeta de trabajo: la primera de `workspace_uris`.
fn workspace(uris: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    uris.first().and_then(|uri| path_of_uri(uri))
}

/// `2026-10-23 21:15:29.908488751+00:00`, como lo guarda agy. Una fecha sin
/// poner (`0001-01-01…`) no cuenta.
fn summary_ms(text: &str) -> Option<i64> {
    parse_ts(&text.trim().replacen(' ', "T", 1)).filter(|ms| *ms > 0)
}

struct Summary {
    title: String,
    uris: String,
    modified: Option<i64>,
}

// ---- adaptador --------------------------------------------------------------

impl AgentAdapter for AgyAdapter {
    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "Antigravity"
    }

    fn binary(&self) -> &'static str {
        "agy"
    }

    /// Una fuente por conversación con archivo propio. La huella sale de su
    /// fila de resumen y no de la fecha del archivo: con WAL, el archivo
    /// principal no cambia hasta que agy vuelca lo pendiente.
    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let summaries = self.summaries();
        if !summaries.is_file() {
            return Ok(Vec::new());
        }
        let dir = self.root.join(CONVERSATIONS);
        let on_disk: HashSet<String> = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter_map(|name| name.strip_suffix(".db").map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let conn = open_ro(&summaries)?;
        let mut stmt = conn.prepare(
            "SELECT conversation_id, last_modified_time, step_count, title
             FROM conversation_summaries",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            ))
        })?;
        Ok(rows
            .filter_map(|row| row.ok())
            .filter(|(id, ..)| plain_name(id) && on_disk.contains(id))
            .map(|(id, modified, steps, title)| SourceRef {
                path: dir.join(format!("{id}.db")),
                fingerprint: format!("{modified}:{steps}:{title}"),
                id,
            })
            .collect())
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let summary = open_ro(&self.summaries())?
            .query_row(
                "SELECT title, workspace_uris, last_modified_time
                 FROM conversation_summaries WHERE conversation_id = ?1",
                [&src.id],
                |r| {
                    Ok(Summary {
                        title: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        uris: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        modified: r.get::<_, Option<String>>(2)?.as_deref().and_then(summary_ms),
                    })
                },
            )
            .optional()?;
        let Some(summary) = summary else { return Ok(None) };
        // Sin carpeta no hay dónde reanudarla.
        let Some(cwd) = workspace(&summary.uris) else { return Ok(None) };

        let conn = open_ro(&src.path)?;
        // El contenido de un paso solo se trae si es de la persona: los
        // demás pesan y de ellos basta `metadata`.
        let mut stmt = conn.prepare(
            "SELECT step_type, metadata, CASE WHEN step_type = ?1 THEN step_payload END
             FROM steps ORDER BY idx",
        )?;
        let mut rows = stmt.query([STEP_USER])?;

        let mut messages = 0u32;
        let mut first_prompt: Option<String> = None;
        let mut last_prompt: Option<String> = None;
        let mut started_at: Option<i64> = None;
        let mut last_step = 0i64;
        let mut last_model: Option<u64> = None;
        // (cuándo, modelo, consumo) de cada paso del modelo.
        let mut spent: Vec<(i64, Option<u64>, Usage)> = Vec::new();

        // Un paso ilegible se salta.
        while let Ok(Some(r)) = rows.next() {
            let Ok(kind) = r.get::<_, i64>(0) else { continue };
            let metadata: Vec<u8> =
                r.get::<_, Option<Vec<u8>>>(1).ok().flatten().unwrap_or_default();
            let at = bytes_of(&metadata, 1).and_then(timestamp_ms);
            if let Some(at) = at {
                started_at.get_or_insert(at);
                last_step = last_step.max(at);
            }
            if kind == STEP_USER {
                let payload: Vec<u8> =
                    r.get::<_, Option<Vec<u8>>>(2).ok().flatten().unwrap_or_default();
                let text: String = bytes_of(&payload, 19)
                    .and_then(|input| bytes_of(input, 2))
                    .map(|text| String::from_utf8_lossy(text).chars().take(CLIP_CHARS).collect())
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    continue;
                }
                messages += 1;
                first_prompt.get_or_insert_with(|| text.clone());
                last_prompt = Some(text);
            } else if kind == STEP_MODEL
                && let Some(stats) = bytes_of(&metadata, 9)
            {
                let (model, usage) = usage_of(stats);
                last_model = model.or(last_model);
                if !usage.is_zero() {
                    spent.push((at.unwrap_or(last_step), model, usage));
                }
            }
        }
        drop(rows);
        drop(stmt);

        let Some(first) = first_prompt else { return Ok(None) };
        let wanted: HashSet<u64> =
            spent.iter().filter_map(|(_, model, _)| *model).chain(last_model).collect();
        let names = model_names(&conn, wanted);
        let name_of = |model: Option<u64>| {
            model.and_then(|m| names.get(&m)).map_or(UNKNOWN_MODEL, String::as_str)
        };

        let mut buckets = Buckets::default();
        for (at, model, usage) in &spent {
            buckets.add(*at, name_of(*model), usage);
        }
        let title = match summary.title.trim() {
            "" => title_from_prompt(&first),
            title => title_from_prompt(title),
        };
        let started_at = started_at.or(summary.modified).unwrap_or(0);
        Ok(Some(SessionMeta {
            agent: ID.to_string(),
            id: src.id.clone(),
            cwd,
            title,
            last_prompt: last_prompt.map(|p| title_from_prompt(&p)),
            branch: None,
            model: last_model.map(|m| name_of(Some(m)).to_string()),
            started_at,
            last_active: summary.modified.unwrap_or(0).max(last_step).max(started_at),
            messages,
            usage: buckets.total(),
            cost_usd: None,
            cost_partial: false,
            buckets: buckets.into_vec(),
            source: src.path.clone(),
        }))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["agy".into()] }
    }

    /// `--prompt-interactive`: "Run an initial prompt interactively and
    /// continue the session".
    fn prompt_args(&self, prompt: &str) -> Vec<String> {
        vec!["--prompt-interactive".into(), prompt.to_string()]
    }

    /// `agy --conversation <id>`: "Resume a previous conversation by ID".
    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["agy".into(), "--conversation".into(), session.id.clone()],
        }
    }
}

/// El nombre de cada modelo de `wanted`, sacado de `gen_metadata`. Se leen
/// las filas de la más chica a la más grande y se para al tenerlos todos:
/// lo normal es que baste con la primera.
fn model_names(conn: &Connection, mut wanted: HashSet<u64>) -> HashMap<u64, String> {
    let mut names = HashMap::new();
    if wanted.is_empty() {
        return names;
    }
    let Ok(mut stmt) = conn
        .prepare("SELECT data FROM gen_metadata WHERE length(data) <= ?1 ORDER BY length(data)")
    else {
        return names;
    };
    let Ok(mut rows) = stmt.query([GEN_MAX_BYTES]) else { return names };
    while !wanted.is_empty()
        && let Ok(Some(r)) = rows.next()
    {
        let Ok(Some(data)) = r.get::<_, Option<Vec<u8>>>(0) else { continue };
        let Some(call) = bytes_of(&data, 1) else { continue };
        let (Some(model), Some(name)) = (number_of(call, 3), bytes_of(call, 19)) else { continue };
        let Ok(name) = std::str::from_utf8(name) else { continue };
        if !name.is_empty() && wanted.remove(&model) {
            names.insert(model, name.to_string());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-01 12:00:00 UTC, en segundos.
    const T0: u64 = 1_790_856_000;

    // -- protobuf de prueba --

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push((value & 0x7f) as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn number(field: u64, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3, &mut out);
        varint(value, &mut out);
        out
    }

    fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3 | 2, &mut out);
        varint(value.len() as u64, &mut out);
        out.extend_from_slice(value);
        out
    }

    fn stamp(secs: u64) -> Vec<u8> {
        [number(1, secs), number(2, 500_000_000)].concat()
    }

    // -- almacén de prueba --

    fn make_store(root: &Path) -> Connection {
        std::fs::create_dir_all(root.join(CONVERSATIONS)).unwrap();
        let conn = Connection::open(root.join(SUMMARIES)).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                 conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '',
                 step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL,
                 workspace_uris text NOT NULL);",
        )
        .unwrap();
        conn
    }

    fn summary(conn: &Connection, id: &str, title: &str, uris: &str, modified: &str) {
        conn.execute(
            "INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, 3, ?3, ?4)",
            rusqlite::params![id, title, modified, uris],
        )
        .unwrap();
    }

    fn conversation(root: &Path, id: &str) -> Connection {
        let conn = Connection::open(root.join(CONVERSATIONS).join(format!("{id}.db"))).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer NOT NULL DEFAULT 0,
                 metadata blob, step_payload blob);
             CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob,
                 size integer NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn
    }

    fn step(conn: &Connection, idx: i64, kind: i64, metadata: Vec<u8>, payload: Vec<u8>) {
        conn.execute(
            "INSERT INTO steps VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![idx, kind, metadata, payload],
        )
        .unwrap();
    }

    fn user(conn: &Connection, idx: i64, secs: u64, text: &str) {
        let input = [bytes(2, text.as_bytes()), bytes(3, b"otra forma del mismo texto")].concat();
        let payload = [number(1, 14), bytes(19, &input)].concat();
        step(conn, idx, STEP_USER, bytes(1, &stamp(secs)), payload);
    }

    /// `tokens`: entrada, salida, leído de caché.
    fn model(conn: &Connection, idx: i64, secs: u64, model: u64, tokens: [u64; 3]) {
        let mut stats = [number(1, model), number(2, tokens[0]), number(3, tokens[1])].concat();
        if tokens[2] > 0 {
            stats.extend(number(5, tokens[2]));
        }
        // Razonamiento y respuesta: ya van dentro de la salida.
        stats.extend([number(9, 1), number(10, tokens[1].saturating_sub(1))].concat());
        let metadata = [bytes(1, &stamp(secs)), bytes(9, &stats), number(11, model)].concat();
        step(conn, idx, STEP_MODEL, metadata, b"respuesta que no se lee".to_vec());
    }

    fn generation(conn: &Connection, idx: i64, model: u64, name: &str, padding: usize) {
        let call = [number(3, model), bytes(19, name.as_bytes())].concat();
        let data = [bytes(4, b"id"), bytes(8, &vec![7u8; padding]), bytes(1, &call)].concat();
        conn.execute("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)", (idx, data)).unwrap();
    }

    fn parse_first(root: &Path) -> Option<SessionMeta> {
        let adapter = AgyAdapter::with_root(root);
        let src = adapter.list_sources().unwrap().into_iter().next()?;
        adapter.parse(&src).unwrap()
    }

    #[test]
    fn parses_a_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        summary(
            &store,
            "c-1",
            "Mapa de rutas",
            r#"["file:///p/mi%20proyecto"]"#,
            "2026-10-01 12:05:00.908488751+00:00",
        );
        drop(store);
        let conn = conversation(tmp.path(), "c-1");
        user(&conn, 0, T0, "arma el mapa");
        model(&conn, 1, T0 + 1, 1318, [1000, 50, 0]);
        step(&conn, 2, 132, bytes(1, &stamp(T0 + 2)), b"una herramienta".to_vec());
        model(&conn, 3, T0 + 3, 1035, [200, 30, 4000]);
        user(&conn, 4, T0 + 4, "ahora\n  las aristas");
        model(&conn, 5, T0 + 5, 1318, [10, 5, 5000]);
        generation(&conn, 0, 1318, "modelo-rapido", 10);
        generation(&conn, 1, 1035, "modelo-fino", 2000);
        generation(&conn, 2, 1318, "modelo-rapido-n", 5000);
        drop(conn);

        let s = parse_first(tmp.path()).unwrap();
        assert_eq!(s.agent, "agy");
        assert_eq!(s.id, "c-1");
        assert_eq!(s.cwd, PathBuf::from("/p/mi proyecto"));
        assert_eq!(s.title, "Mapa de rutas");
        assert_eq!(s.last_prompt.as_deref(), Some("ahora las aristas"));
        assert_eq!(s.messages, 2);
        assert_eq!(s.model.as_deref(), Some("modelo-rapido"));
        assert_eq!(s.started_at, T0 as i64 * 1000 + 500);
        // Lo último es la fecha del resumen, posterior al último paso.
        assert_eq!(s.last_active, parse_ts("2026-10-01T12:05:00.908Z").unwrap());
        // La salida no suma otra vez el razonamiento.
        assert_eq!(s.usage, Usage { input: 1210, output: 85, cache_read: 9000, cache_write: 0 });
        assert_eq!(s.cost_usd, None);
        assert_eq!(s.buckets.len(), 2);
        let fine = s.buckets.iter().find(|b| b.model == "modelo-fino").unwrap();
        assert_eq!(fine.usage, Usage { input: 200, output: 30, cache_read: 4000, cache_write: 0 });
        assert_eq!(s.source, tmp.path().join(CONVERSATIONS).join("c-1.db"));
    }

    #[test]
    fn only_conversations_with_their_own_file_and_a_folder_are_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        // Del editor: fila sin archivo aquí.
        summary(&store, "del-editor", "x", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        // Sin carpeta.
        summary(&store, "sin-carpeta", "x", "", "2026-10-01 12:00:00+00:00");
        // Con un id que no sirve de nombre de archivo.
        summary(&store, "../fuera", "x", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        // Con archivo y carpeta, pero sin nada escrito por la persona.
        summary(&store, "vacia", "x", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        drop(store);
        user(&conversation(tmp.path(), "sin-carpeta"), 0, T0, "hola");
        model(&conversation(tmp.path(), "vacia"), 0, T0, 1, [1, 1, 0]);

        let adapter = AgyAdapter::with_root(tmp.path());
        let mut sources = adapter.list_sources().unwrap();
        sources.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            sources.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["sin-carpeta", "vacia"]
        );
        for src in &sources {
            assert!(adapter.parse(src).unwrap().is_none(), "{}", src.id);
        }
    }

    #[test]
    fn the_fingerprint_follows_the_summary_and_the_title_falls_back_to_the_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        summary(&store, "c-1", "", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        user(&conversation(tmp.path(), "c-1"), 0, T0, "arregla\n  el bug");
        let adapter = AgyAdapter::with_root(tmp.path());
        let before = adapter.list_sources().unwrap();
        assert_eq!(adapter.parse(&before[0]).unwrap().unwrap().title, "arregla el bug");

        summary(&store, "c-1", "", r#"["file:///p/a"]"#, "2026-10-01 12:00:09+00:00");
        let after = adapter.list_sources().unwrap();
        assert_ne!(after[0].fingerprint, before[0].fingerprint);
        // Sin consumo ni modelo anotado, no se inventa ninguno.
        let s = adapter.parse(&after[0]).unwrap().unwrap();
        assert_eq!((s.model, s.usage.total(), s.buckets.len()), (None, 0, 0));
    }

    #[test]
    fn a_model_without_a_name_counts_as_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        summary(&store, "c-1", "t", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        drop(store);
        let conn = conversation(tmp.path(), "c-1");
        user(&conn, 0, T0, "hola");
        model(&conn, 1, T0, 77, [5, 5, 0]);
        // Un bloque roto no tumba la lectura.
        conn.execute("INSERT INTO gen_metadata (idx, data) VALUES (0, x'0AFF01')", []).unwrap();
        drop(conn);
        let s = parse_first(tmp.path()).unwrap();
        assert_eq!(s.model.as_deref(), Some(UNKNOWN_MODEL));
        assert_eq!(s.buckets[0].model, UNKNOWN_MODEL);
        assert_eq!(s.usage.total(), 10);
    }

    #[test]
    fn reading_leaves_nothing_next_to_the_databases() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        store.pragma_update(None, "journal_mode", "WAL").unwrap();
        summary(&store, "c-1", "t", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        drop(store);
        let conn = conversation(tmp.path(), "c-1");
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        user(&conn, 0, T0, "hola");
        drop(conn);

        assert!(parse_first(tmp.path()).is_some());
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(tmp.path()), [SUMMARIES, CONVERSATIONS]);
        assert_eq!(names(&tmp.path().join(CONVERSATIONS)), ["c-1.db"]);
    }

    #[test]
    fn what_is_still_in_the_wal_is_read_too() {
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        store.pragma_update(None, "journal_mode", "WAL").unwrap();
        summary(&store, "c-1", "t", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        let conn = conversation(tmp.path(), "c-1");
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        user(&conn, 0, T0, "hola");
        // Las dos siguen abiertas, como con agy corriendo: nada se volcó.
        let s = parse_first(tmp.path()).unwrap();
        assert_eq!(s.messages, 1);
        drop((store, conn));
    }

    #[test]
    fn workspace_uris_become_paths() {
        assert_eq!(path_of_uri("file:///home/ana/a%20b"), Some(PathBuf::from("/home/ana/a b")));
        assert_eq!(
            path_of_uri("file:///home/ana/ni%C3%B1o"),
            Some(PathBuf::from("/home/ana/niño"))
        );
        assert_eq!(path_of_uri("file:///c%3A/Users/ana"), Some(PathBuf::from("c:/Users/ana")));
        assert_eq!(path_of_uri("file:///C:/Users/ana"), Some(PathBuf::from("C:/Users/ana")));
        assert_eq!(path_of_uri("file:///p/100%"), Some(PathBuf::from("/p/100%")));
        assert_eq!(path_of_uri("https://ejemplo.test/x"), None);
        assert_eq!(workspace(r#"["file:///p/a","file:///p/b"]"#), Some(PathBuf::from("/p/a")));
        assert_eq!(workspace("[]"), None);
        assert_eq!(workspace(""), None);
    }

    #[test]
    fn summary_dates_are_read_and_an_unset_one_is_not_a_date() {
        assert_eq!(
            summary_ms("2026-10-23 21:15:29.908488751+00:00"),
            parse_ts("2026-10-23T21:15:29.908Z")
        );
        assert_eq!(summary_ms("0001-01-01 00:00:00+00:00"), None);
        assert_eq!(summary_ms(""), None);
    }

    #[test]
    fn a_broken_message_gives_no_made_up_fields() {
        let whole = [number(1, 7), bytes(2, b"hola"), number(3, 300)].concat();
        assert_eq!(number_of(&whole, 3), Some(300));
        assert_eq!(bytes_of(&whole, 2), Some(&b"hola"[..]));
        // Cortado a la mitad de un campo: lo anterior vale, lo demás no existe.
        let cut = &whole[..whole.len() - 1];
        assert_eq!(number_of(cut, 1), Some(7));
        assert_eq!(number_of(cut, 3), None);
        // Un largo que se sale del mensaje.
        assert_eq!(fields(&[0x12, 0x7f, 0x01]).count(), 0);
        // Los de ancho fijo se saltan sin perder el paso.
        let fixed =
            [vec![0x0d, 1, 2, 3, 4], vec![0x11, 1, 2, 3, 4, 5, 6, 7, 8], number(2, 9)].concat();
        assert_eq!(number_of(&fixed, 2), Some(9));
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = AgyAdapter::with_root(tmp.path().join("no-existe"));
        assert!(adapter.list_sources().unwrap().is_empty());
    }

    #[test]
    fn commands_and_process() {
        let a = AgyAdapter::with_root("/x");
        assert_eq!(a.new_command(Path::new("/p/a")).argv, ["agy"]);
        let tmp = tempfile::tempdir().unwrap();
        let store = make_store(tmp.path());
        summary(&store, "c-9", "t", r#"["file:///p/a"]"#, "2026-10-01 12:00:00+00:00");
        user(&conversation(tmp.path(), "c-9"), 0, T0, "hola");
        let cmd = a.resume_command(&parse_first(tmp.path()).unwrap());
        assert_eq!(cmd.cwd, PathBuf::from("/p/a"));
        assert_eq!(cmd.argv, ["agy", "--conversation", "c-9"]);
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(a.matches_process("agy", &argv(&["agy", "--conversation", "c-9"])));
        assert!(a.matches_process("agy.exe", &argv(&["C:\\bin\\agy.exe"])));
        assert!(!a.matches_process("zsh", &argv(&["zsh"])));
    }

    /// Lee el almacén real de esta máquina. Solo imprime conteos.
    /// `cargo test -p mando-adapters -- --ignored --nocapture agy::tests::real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = AgyAdapter::new();
        let started = std::time::Instant::now();
        let sources = adapter.list_sources().unwrap();
        let listed = started.elapsed();
        let (mut ok, mut skipped, mut failed, mut tokens) = (0, 0, 0, 0u64);
        let mut models: HashMap<String, u64> = HashMap::new();
        for src in &sources {
            match adapter.parse(src) {
                Ok(Some(s)) => {
                    ok += 1;
                    tokens += s.usage.total();
                    for b in &s.buckets {
                        *models.entry(b.model.clone()).or_default() += b.usage.total();
                    }
                }
                Ok(None) => skipped += 1,
                Err(_) => failed += 1,
            }
        }
        let beside = std::fs::read_dir(adapter.root.join(CONVERSATIONS))
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_none_or(|x| x != "db"))
                    .count()
            })
            .unwrap_or(0);
        println!(
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} tokens={tokens} modelos={models:?} listar={listed:?} total={:?} junto_a_las_bases={beside}",
            sources.len(),
            started.elapsed(),
        );
        assert_eq!(failed, 0);
    }
}
