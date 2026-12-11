//! Codex CLI (OpenAI).
//!
//! En disco, bajo `~/.codex` (o `$CODEX_HOME`):
//! - `sessions/AAAA/MM/DD/rollout-<fecha>-<uuid>.jsonl`: una sesión por
//!   archivo, una línea JSON por evento `{timestamp, type, payload}`. El uuid
//!   es lo que acepta `codex resume`.
//! - `state_5.sqlite` (tabla `threads`) y `logs_2.sqlite` (tabla `logs`, con
//!   `process_uuid = "pid:<pid>:<uuid>"` y `thread_id`): dan el cruce
//!   proceso → sesión cuando el proceso escribe sus propios logs.
//!
//! Los rollouts de `codex exec` (automatizaciones) y los de subagentes
//! (`source` objeto `{"subagent": …}`) no son conversaciones de la persona y se
//! omiten. El uso de los subagentes no se suma a su sesión madre.

use crate::common::{
    Buckets, Clipped, file_fingerprint, file_name, mtime_ms, title_from_prompt, track_tail,
};
use anyhow::{Context, Result};
use mando_core::activity::{Activity, SubAgent, ToolCall, ToolKind, Tracker};
use mando_core::adapter::{AgentAdapter, AgentCommand, LiveSession, SourceRef};
use mando_core::limits::{LimitWindow, Limits};
use mando_core::model::{SessionMeta, Usage};
use mando_core::proc;
use mando_core::util::{home, now_ms, parse_ts};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const ID: &str = "codex";

pub struct CodexAdapter {
    root: PathBuf,
}

impl CodexAdapter {
    pub fn new() -> Self {
        let root = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".codex"));
        Self::with_root(root)
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        CodexAdapter { root: root.into() }
    }
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

// ---- almacén ----------------------------------------------------------------

/// Uuid de la sesión a partir de `rollout-<fecha>-<uuid>.jsonl`.
fn id_from_file_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let stem = stem.strip_prefix("rollout-")?;
    // Un uuid ocupa 36 caracteres ASCII al final del nombre.
    let start = stem.len().checked_sub(36)?;
    let id = stem.get(start..)?;
    (id.matches('-').count() == 4).then(|| id.to_string())
}

fn collect_rollouts(dir: &Path, depth: u32, out: &mut Vec<SourceRef>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            // sessions/AAAA/MM/DD: más hondo no hay nada.
            if depth < 3 {
                collect_rollouts(&path, depth + 1, out);
            }
            continue;
        }
        if path.extension().is_none_or(|x| x != "jsonl") {
            continue;
        }
        let (Some(id), Some(fingerprint)) = (id_from_file_name(&path), file_fingerprint(&path))
        else {
            continue;
        };
        out.push(SourceRef { id, path, fingerprint });
    }
}

// ---- formato de línea -------------------------------------------------------

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<Payload>,
}

/// Unión de los campos que interesan de todos los tipos de payload; el resto
/// (salidas de herramientas, razonamiento…) se salta sin materializarse.
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    // session_meta
    timestamp: Option<String>,
    cwd: Option<String>,
    source: Option<Value>,
    git: Option<Git>,
    // turn_context
    model: Option<String>,
    // event_msg / user_message
    message: Option<Clipped>,
    // event_msg / token_count
    info: Option<TokenInfo>,
    // event_msg / thread_name_updated
    thread_name: Option<Clipped>,
    // response_item / message
    role: Option<String>,
    content: Option<FirstText>,
}

#[derive(Deserialize)]
struct Git {
    branch: Option<String>,
}

#[derive(Deserialize)]
struct TokenInfo {
    total_token_usage: Option<RawUsage>,
}

/// Acumulado de la sesión hasta ese evento. `input_tokens` incluye los
/// cacheados y `output_tokens` incluye el razonamiento.
#[derive(Deserialize, Clone, Copy)]
struct RawUsage {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl RawUsage {
    fn totals(&self) -> [u64; 4] {
        [
            self.input_tokens.unwrap_or(0),
            self.cached_input_tokens.unwrap_or(0),
            self.cache_write_input_tokens.unwrap_or(0),
            self.output_tokens.unwrap_or(0),
        ]
    }
}

/// Primer texto de una lista de bloques `input_text`/`output_text`.
#[derive(Default)]
struct FirstText(Option<String>);

#[derive(Deserialize)]
struct Block {
    text: Option<Clipped>,
}

impl<'de> Deserialize<'de> for FirstText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FirstText;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("lista de bloques")
            }
            fn visit_unit<E>(self) -> Result<FirstText, E> {
                Ok(FirstText(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FirstText, A::Error> {
                let mut out = None;
                while let Some(block) = seq.next_element::<Block>()? {
                    if out.is_none() {
                        out = block.text.map(|c| c.0);
                    }
                }
                Ok(FirstText(out))
            }
        }
        d.deserialize_any(V)
    }
}

/// Marcas de las líneas que se leen; el resto no se deserializa. Todas
/// aparecen en los primeros bytes de la línea.
const HEAD: usize = 250;
const WANTED: [&[u8]; 5] = [
    br#""type":"session_meta""#,
    br#""type":"turn_context""#,
    br#""type":"token_count""#,
    br#""type":"user_message""#,
    br#""type":"thread_name_updated""#,
];

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// ¿Vale la pena deserializar esta línea?
fn is_wanted(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(HEAD)];
    if WANTED.iter().any(|n| contains(head, n)) {
        return true;
    }
    // Mensajes de la persona en formato antiguo (sin `user_message`): el rol
    // llega después del contenido, así que se busca en toda la línea.
    contains(head, br#""type":"message""#) && contains(bytes, br#""role":"user""#)
}

/// Marca de tiempo del comienzo de la línea, sin deserializarla.
fn leading_timestamp(bytes: &[u8]) -> Option<i64> {
    let rest = bytes.strip_prefix(br#"{"timestamp":""#)?;
    let end = rest.iter().position(|b| *b == b'"')?;
    parse_ts(std::str::from_utf8(&rest[..end]).ok()?)
}

/// Texto de un mensaje de la persona, sin lo que inyecta la herramienta
/// (contexto de entorno, AGENTS.md, comandos de shell, avisos).
fn human_text(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let generated = text.is_empty() || text.starts_with('<') || text.starts_with("# AGENTS");
    (!generated).then_some(text)
}

// ---- acumulador -------------------------------------------------------------

struct Acc {
    fallback_ts: i64,
    seen_meta: bool,
    /// `codex exec` o subagente: no se lee más.
    skip: bool,
    cwd: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    started: Option<i64>,
    last: Option<i64>,
    /// Mensajes según los eventos `user_message`.
    events: u32,
    first_event: Option<String>,
    last_event: Option<String>,
    /// Mensajes según los `response_item` del rol user; solo se usan si no hay
    /// eventos (sesiones antiguas).
    legacy: u32,
    first_legacy: Option<String>,
    last_legacy: Option<String>,
    thread_name: Option<String>,
    /// Acumulado anterior; el uso de cada evento es la diferencia.
    prev: Option<[u64; 4]>,
    buckets: Buckets,
}

impl Acc {
    fn new(fallback_ts: i64) -> Self {
        Acc {
            fallback_ts,
            seen_meta: false,
            skip: false,
            cwd: None,
            branch: None,
            model: None,
            started: None,
            last: None,
            events: 0,
            first_event: None,
            last_event: None,
            legacy: 0,
            first_legacy: None,
            last_legacy: None,
            thread_name: None,
            prev: None,
            buckets: Buckets::default(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let ts = leading_timestamp(bytes);
        if let Some(ts) = ts {
            self.started = Some(self.started.map_or(ts, |s| s.min(ts)));
            self.last = Some(self.last.map_or(ts, |l| l.max(ts)));
        }
        if !is_wanted(bytes) {
            return;
        }
        // Una línea ilegible (por ejemplo la última, a medio escribir) se salta.
        let Ok(line) = serde_json::from_slice::<Line>(bytes) else { return };
        let (Some(kind), Some(p)) = (line.kind.as_deref(), line.payload) else { return };
        match kind {
            "session_meta" => self.session_meta(p),
            "turn_context" => {
                if let Some(model) = p.model.filter(|m| !m.is_empty()) {
                    self.model = Some(model);
                }
            }
            "event_msg" => match p.kind.as_deref() {
                Some("user_message") => {
                    if let Some(text) = p.message.as_ref().and_then(|m| human_text(&m.0)) {
                        self.events += 1;
                        self.first_event.get_or_insert_with(|| text.to_string());
                        self.last_event = Some(text.to_string());
                    }
                }
                Some("token_count") => {
                    if let Some(total) = p.info.and_then(|i| i.total_token_usage) {
                        self.take_usage(total.totals(), ts);
                    }
                }
                Some("thread_name_updated") => {
                    self.thread_name = p.thread_name.map(|c| c.0).filter(|n| !n.trim().is_empty());
                }
                _ => {}
            },
            "response_item" => {
                if p.kind.as_deref() == Some("message")
                    && p.role.as_deref() == Some("user")
                    && let Some(text) = p.content.as_ref().and_then(|c| c.0.as_deref())
                    && let Some(text) = human_text(text)
                {
                    self.legacy += 1;
                    self.first_legacy.get_or_insert_with(|| text.to_string());
                    self.last_legacy = Some(text.to_string());
                }
            }
            _ => {}
        }
    }

    /// Solo cuenta la primera: un rollout de subagente trae después la de su
    /// madre.
    fn session_meta(&mut self, p: Payload) {
        if self.seen_meta {
            return;
        }
        self.seen_meta = true;
        let interactive = matches!(&p.source, None | Some(Value::String(_)))
            && p.source.as_ref().and_then(Value::as_str) != Some("exec");
        if !interactive {
            self.skip = true;
            return;
        }
        self.cwd = p.cwd.filter(|c| !c.is_empty());
        self.branch = p.git.and_then(|g| g.branch).filter(|b| !b.is_empty());
        if let Some(ts) = p.timestamp.as_deref().and_then(parse_ts) {
            self.started = Some(self.started.map_or(ts, |s| s.min(ts)));
        }
    }

    /// `total` es acumulado de la sesión y se repite entre eventos: se cuenta
    /// solo lo que crece. Si algún campo baja, el contador se reinició (nuevo
    /// proceso sobre la misma sesión) y el valor ya es el incremento.
    fn take_usage(&mut self, total: [u64; 4], ts: Option<i64>) {
        let delta = match self.prev {
            Some(prev) if total.iter().zip(prev).all(|(t, p)| *t >= p) => {
                [total[0] - prev[0], total[1] - prev[1], total[2] - prev[2], total[3] - prev[3]]
            }
            _ => total,
        };
        self.prev = Some(total);
        let [input, cached, write, output] = delta;
        let usage = Usage {
            input: input.saturating_sub(cached + write),
            output,
            cache_read: cached,
            cache_write: write,
        };
        let ts = ts.or(self.last).unwrap_or(self.fallback_ts);
        let model = self.model.as_deref().unwrap_or("desconocido");
        self.buckets.add(ts, model, &usage);
    }

    fn finish(self, id: &str, source: &Path) -> Option<SessionMeta> {
        if self.skip {
            return None;
        }
        // Sin carpeta no hay dónde reanudarla.
        let cwd = self.cwd?;
        let (messages, first, last) = if self.events > 0 {
            (self.events, self.first_event, self.last_event)
        } else {
            (self.legacy, self.first_legacy, self.last_legacy)
        };
        let usage = self.buckets.total();
        if messages == 0 && usage.is_zero() {
            return None;
        }
        let title = self
            .thread_name
            .as_deref()
            .map(title_from_prompt)
            .or(first.as_deref().map(title_from_prompt))
            .unwrap_or_else(|| "(sin título)".to_string());
        Some(SessionMeta {
            agent: ID.to_string(),
            id: id.to_string(),
            cwd: PathBuf::from(cwd),
            title,
            last_prompt: last.as_deref().map(title_from_prompt),
            branch: self.branch,
            model: self.model,
            started_at: self.started.unwrap_or(self.fallback_ts),
            last_active: self.last.unwrap_or(self.fallback_ts),
            messages,
            usage,
            // Codex no guarda costo en dólares.
            cost_usd: None,
            buckets: self.buckets.into_vec(),
            cost_partial: false,
            source: source.to_path_buf(),
        })
    }
}

// ---- procesos vivos ---------------------------------------------------------

/// Subcomandos que no son una sesión interactiva (servidor, ejecución sin
/// terminal, administración…). `resume` y `fork` sí lo son.
const NON_INTERACTIVE: [&str; 24] = [
    "app-server",
    "exec",
    "e",
    "review",
    "login",
    "logout",
    "mcp",
    "mcp-server",
    "plugin",
    "completion",
    "update",
    "doctor",
    "sandbox",
    "debug",
    "apply",
    "a",
    "queue",
    "archive",
    "delete",
    "unarchive",
    "cloud",
    "exec-server",
    "remote-control",
    "features",
];

/// Sesión que corre un proceso, según los logs de Codex. Si el proceso usa el
/// servidor compartido, los logs llevan el pid del servidor y no hay cruce:
/// devuelve `None`.
fn thread_of_pid(root: &Path, pid: u32, cwd: &Path) -> Option<String> {
    let open = |name: &str| {
        Connection::open_with_flags(
            root.join(name),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
    };
    let logs = open("logs_2.sqlite")?;
    let state = open("state_5.sqlite")?;
    let mut stmt = logs
        .prepare(
            "SELECT thread_id FROM logs WHERE process_uuid LIKE ?1 AND thread_id IS NOT NULL \
             GROUP BY thread_id ORDER BY MAX(ts) DESC, MAX(ts_nanos) DESC LIMIT 20",
        )
        .ok()?;
    let threads: Vec<String> = stmt
        .query_map([format!("pid:{pid}:%")], |r| r.get::<_, String>(0))
        .ok()?
        .flatten()
        .collect();
    // El pid puede haberse reutilizado: la sesión debe ser de la carpeta del
    // proceso y no un subagente.
    threads.into_iter().find(|id| {
        state
            .query_row("SELECT cwd, source FROM threads WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .is_ok_and(|(thread_cwd, source)| {
                Path::new(&thread_cwd) == cwd && !source.starts_with('{') && source != "exec"
            })
    })
}

// ---- contrato ---------------------------------------------------------------

/// Si el proceso es Codex: `Some(true)` cuando lo lanza un intérprete
/// (`node …/codex.js`), `Some(false)` si es el binario directo.
fn invocation(bin: &str, comm: &str, argv: &[String]) -> Option<bool> {
    mando_core::adapter::invocation(bin, &[], comm, argv)
        .map(|how| how == mando_core::adapter::Invocation::Launcher)
}

/// Cuántas sesiones recientes se miran para dar con la última lectura de
/// los cupos.
const LIMIT_FILES: usize = 4;
/// Cuánto del final de cada una se lee: Codex anota los cupos con cada
/// respuesta, así que la última lectura está cerca del final.
const LIMIT_TAIL: u64 = 256 * 1024;

/// Una ventana de `rate_limits`. `fallback_minutes` vale si no dice cuánto dura.
fn limit_window(v: &Value, fallback_minutes: u32, at: i64) -> Option<LimitWindow> {
    let used_percent = v.get("used_percent")?.as_f64()?;
    let minutes = v
        .get("window_minutes")
        .and_then(Value::as_u64)
        .and_then(|m| u32::try_from(m).ok())
        .unwrap_or(fallback_minutes);
    // Las versiones nuevas dan la hora en segundos; las viejas, cuánto falta.
    let resets_at = v
        .get("resets_at")
        .and_then(Value::as_i64)
        .map(|secs| secs * 1000)
        .or_else(|| Some(at + v.get("resets_in_seconds")?.as_i64()? * 1000));
    Some(LimitWindow::new(minutes, used_percent, resets_at))
}

/// Los cupos que trae una línea `token_count`, si trae alguna ventana.
fn limits_in_line(line: &str) -> Option<Limits> {
    let value: Value = serde_json::from_str(line).ok()?;
    let at = value.get("timestamp")?.as_str().and_then(parse_ts)?;
    let rate = value.get("payload")?.get("rate_limits")?;
    let windows = [("primary", 300), ("secondary", 7 * 24 * 60)]
        .into_iter()
        .filter_map(|(key, minutes)| limit_window(rate.get(key)?, minutes, at))
        .collect();
    Limits::new("codex", windows, at)
}

/// La última lectura de cupos anotada en el final de una sesión.
fn limits_in_tail(path: &Path) -> Option<Limits> {
    let mut file = fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(LIMIT_TAIL))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // Si se empezó a mitad de archivo la primera línea viene cortada: no
    // pasa nada, no se deja leer como JSON.
    text.lines().rev().filter(|line| line.contains("\"rate_limits\"")).find_map(limits_in_line)
}

// ---- qué está usando --------------------------------------------------------

/// Un subagente cuyo turno quedó abierto hace más que esto es un resto de
/// una sesión que se cortó.
const SUBAGENT_BUSY_MS: i64 = 30 * 60 * 1000;
/// Hasta cuántos niveles de subagentes de subagentes se siguen.
const SUBAGENT_DEPTH: u32 = 3;

/// Una línea del rollout, con lo justo para seguir las herramientas. La
/// salida de cada una, que es lo que pesa, se salta sin guardarse.
#[derive(Deserialize)]
struct CallLine {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<CallPayload>,
}

#[derive(Deserialize)]
struct CallPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    call_id: Option<String>,
    /// `custom_tool_call`: el programa que escribió el agente.
    input: Option<Value>,
    /// `function_call`: los argumentos, como texto JSON.
    arguments: Option<Value>,
    /// `local_shell_call`.
    action: Option<Value>,
}

/// Lee una cadena de JavaScript que empieza en `text` (con su comilla).
fn js_string(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next().filter(|q| matches!(q, '"' | '\'' | '`'))?;
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            c if c == quote => return Some(out),
            c => out.push(c),
        }
    }
    None
}

/// El valor de `clave: "…"` dentro de los argumentos de una llamada.
fn js_value(args: &str, key: &str) -> Option<String> {
    let mut from = 0;
    while let Some(found) = args[from..].find(key) {
        let at = from + found;
        from = at + key.len();
        let word_start =
            !args[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = args[from..].trim_start_matches(['"', '\'']).trim_start();
        if !word_start {
            continue;
        }
        if let Some(value) = after.strip_prefix(':').and_then(|v| js_string(v.trim_start())) {
            return Some(value);
        }
    }
    None
}

/// El primer archivo que toca un parche de `apply_patch`.
fn patched_file(text: &str) -> String {
    ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
        .iter()
        .filter_map(|mark| text.find(mark).map(|at| (at, &text[at + mark.len()..])))
        .min_by_key(|(at, _)| *at)
        .map(|(_, rest)| {
            // El fin de línea viene tal cual o escrito como `\n`.
            let end = rest.find(['\n', '\\', '"', '`']).unwrap_or(rest.len());
            file_name(rest[..end].trim())
        })
        .unwrap_or_default()
}

/// Una herramienta de las que Codex llama desde sus programas (`tools.x(…)`).
fn code_call(name: &str, args: &str, script: &str, since: i64) -> ToolCall {
    match name {
        "exec_command" => match js_value(args, "cmd") {
            Some(command) => ToolCall::shell(&command, since),
            None => ToolCall::new(ToolKind::Shell, "terminal", since),
        },
        // Habla con un comando que dejó corriendo.
        "write_stdin" => ToolCall::new(ToolKind::Shell, "terminal", since),
        "apply_patch" => {
            let file = Some(patched_file(args)).filter(|f| !f.is_empty());
            ToolCall::new(ToolKind::Edit, file.unwrap_or_else(|| patched_file(script)), since)
        }
        "view_image" => ToolCall::new(ToolKind::Read, "imagen", since),
        "web__run" => ToolCall::new(ToolKind::Web, "", since),
        other => ToolCall::mcp(other, since)
            .unwrap_or_else(|| ToolCall::new(ToolKind::Other, other, since)),
    }
}

/// Las herramientas que llama un programa de Codex, en orden.
fn code_calls(script: &str, since: i64) -> Vec<ToolCall> {
    const MARK: &str = "tools.";
    let mut calls = Vec::new();
    let mut rest = script;
    while let Some(at) = rest.find(MARK) {
        let after = &rest[at + MARK.len()..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(after.len());
        let (name, tail) = after.split_at(name_len);
        if !name.is_empty()
            && let Some(args) = tail.trim_start().strip_prefix('(')
        {
            // Sus argumentos llegan, como mucho, hasta la llamada siguiente.
            let end = args.find(MARK).unwrap_or(args.len());
            calls.push(code_call(name, &args[..end], script, since));
        }
        rest = tail;
    }
    calls
}

/// El comando de una llamada de terminal con argumentos JSON: una cadena o
/// una lista (`["bash", "-lc", "…"]`).
fn shell_command(args: &Value) -> Option<String> {
    match args.get("command").or_else(|| args.get("cmd"))? {
        Value::String(command) => Some(command.clone()),
        Value::Array(words) => {
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            (!words.is_empty()).then(|| words.join(" ")).map(|joined| {
                // `bash -lc "guion"`: el guion ya es un comando entero.
                match words.as_slice() {
                    [shell, flag, script]
                        if matches!(file_name(shell).as_str(), "bash" | "sh" | "zsh")
                            && flag.starts_with('-')
                            && flag.contains('c') =>
                    {
                        (*script).to_string()
                    }
                    _ => joined,
                }
            })
        }
        _ => None,
    }
}

/// Las herramientas que pide una línea `response_item`.
fn calls_in(payload: &CallPayload, since: i64) -> Vec<ToolCall> {
    let name = payload.name.as_deref().unwrap_or_default();
    // Los argumentos de `function_call` vienen como texto JSON.
    let arguments = match &payload.arguments {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        other => other.clone(),
    };
    let shell = |args: Option<&Value>| match args.and_then(shell_command) {
        Some(command) => ToolCall::shell(&command, since),
        None => ToolCall::new(ToolKind::Shell, "terminal", since),
    };
    match payload.kind.as_deref() {
        Some("custom_tool_call") => {
            let input = payload.input.as_ref().and_then(Value::as_str).unwrap_or_default();
            match name {
                // Un programa que llama a varias herramientas.
                "exec" => {
                    let calls = code_calls(input, since);
                    if calls.is_empty() {
                        vec![ToolCall::new(ToolKind::Other, "exec", since)]
                    } else {
                        calls
                    }
                }
                "apply_patch" => vec![ToolCall::new(ToolKind::Edit, patched_file(input), since)],
                other => vec![ToolCall::new(ToolKind::Other, other, since)],
            }
        }
        Some("local_shell_call") => vec![shell(payload.action.as_ref())],
        Some("function_call") => vec![match name {
            "shell" | "shell_command" | "exec_command" | "local_shell" | "container.exec" => {
                shell(arguments.as_ref())
            }
            "apply_patch" => {
                let patch = arguments
                    .as_ref()
                    .and_then(|a| a.get("input").or_else(|| a.get("patch")))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                ToolCall::new(ToolKind::Edit, patched_file(patch), since)
            }
            "spawn_agent" | "wait_agent" => ToolCall::new(ToolKind::Agent, "", since),
            "request_user_input" | "request_user_input_async" => {
                ToolCall::new(ToolKind::Ask, "", since)
            }
            other => ToolCall::mcp(other, since)
                .unwrap_or_else(|| ToolCall::new(ToolKind::Other, other, since)),
        }],
        _ => Vec::new(),
    }
}

/// Lo que se saca de un trozo de rollout.
struct Tracked {
    tracker: Tracker,
    events: usize,
    /// El último turno empezó y no terminó: el agente está trabajando.
    /// `None` si el trozo no trae ningún comienzo ni fin de turno.
    turn_open: Option<bool>,
}

/// Sigue las herramientas pedidas y respondidas en un trozo de rollout.
fn track(text: &str) -> Tracked {
    let mut out = Tracked { tracker: Tracker::default(), events: 0, turn_open: None };
    for raw in text.lines() {
        // El tipo va al comienzo de la línea: con eso se saltan las que
        // pesan (estado del mundo, resúmenes) sin leerlas como JSON.
        let bytes = raw.as_bytes();
        let head = &bytes[..bytes.len().min(HEAD)];
        let wanted = contains(head, b"\"response_item\"")
            || contains(head, b"\"event_msg\"")
            || contains(head, b"\"session_meta\"");
        if !wanted {
            continue;
        }
        let Ok(line) = serde_json::from_str::<CallLine>(raw) else {
            continue;
        };
        let since = line.timestamp.as_deref().and_then(parse_ts).unwrap_or(0);
        let kind = line.kind.as_deref().unwrap_or_default();
        let payload_kind =
            line.payload.as_ref().and_then(|p| p.kind.as_deref()).unwrap_or_default();
        match (kind, payload_kind) {
            // Al reanudar se vuelve a anotar la sesión: lo de antes no corre.
            ("session_meta", _) => out.tracker.turn_boundary(),
            ("event_msg", "task_started") => {
                out.tracker.turn_boundary();
                out.turn_open = Some(true);
            }
            ("event_msg", "task_complete" | "turn_aborted") => {
                out.tracker.turn_boundary();
                out.turn_open = Some(false);
            }
            ("response_item", "custom_tool_call" | "function_call" | "local_shell_call") => {
                let Some(payload) = &line.payload else { continue };
                let Some(id) = payload.call_id.as_deref() else { continue };
                for call in calls_in(payload, since) {
                    out.tracker.start(id, call);
                }
            }
            ("response_item", kind) if kind.ends_with("_call_output") => {
                if let Some(id) = line.payload.as_ref().and_then(|p| p.call_id.as_deref()) {
                    out.tracker.finish(id);
                }
            }
            _ => continue,
        }
        out.events += 1;
    }
    out
}

/// Qué está usando la sesión de un rollout y si su turno sigue abierto.
fn rollout_activity(path: &Path) -> Option<(Activity, Option<bool>)> {
    let turn_open = std::cell::Cell::new(None);
    let tracker = track_tail(path, |text| {
        let tracked = track(text);
        turn_open.set(tracked.turn_open);
        (tracked.tracker, tracked.events)
    })?;
    Some((tracker.into_activity(), turn_open.get()))
}

/// Subagentes de una sesión que están trabajando, según el registro de
/// hilos de Codex. Sin ese registro (versiones viejas) no hay ninguno.
fn running_subagents(root: &Path, parent: &str, now: i64) -> Vec<SubAgent> {
    let Ok(state) = Connection::open_with_flags(
        root.join("state_5.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut level = vec![parent.to_string()];
    for depth in 1..=SUBAGENT_DEPTH {
        let mut next = Vec::new();
        for parent in &level {
            let Ok(mut stmt) = state.prepare(
                "SELECT t.id, t.rollout_path, COALESCE(t.agent_nickname, ''), \
                        COALESCE(t.agent_role, '') \
                 FROM thread_spawn_edges e JOIN threads t ON t.id = e.child_thread_id \
                 WHERE e.parent_thread_id = ?1 ORDER BY t.created_at_ms, t.id",
            ) else {
                return found;
            };
            let children: Vec<(String, String, String, String)> = stmt
                .query_map([parent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default();
            for (id, rollout, nickname, role) in children {
                next.push(id.clone());
                let rollout = PathBuf::from(rollout);
                let Some(last_active) = mtime_ms(&rollout) else { continue };
                if now - last_active > SUBAGENT_BUSY_MS {
                    continue;
                }
                let Some((activity, turn_open)) = rollout_activity(&rollout) else { continue };
                if turn_open != Some(true) {
                    continue;
                }
                found.push(SubAgent {
                    id,
                    role,
                    title: nickname,
                    depth,
                    last_active,
                    running: activity.running,
                });
            }
        }
        if next.is_empty() {
            break;
        }
        level = next;
    }
    found
}

impl AgentAdapter for CodexAdapter {
    fn activity(&self, source: &Path) -> Option<Activity> {
        let (mut activity, _) = rollout_activity(source)?;
        if let Some(id) = id_from_file_name(source) {
            activity.agents = running_subagents(&self.root, &id, now_ms());
        }
        Some(activity)
    }

    fn limits(&self) -> Option<Limits> {
        let mut files: Vec<(i64, PathBuf)> = self
            .list_sources()
            .ok()?
            .into_iter()
            .filter_map(|source| Some((mtime_ms(&source.path)?, source.path)))
            .collect();
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        files
            .iter()
            .take(LIMIT_FILES)
            .filter_map(|(_, path)| limits_in_tail(path))
            .max_by_key(|limits| limits.at)
    }

    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn binary(&self) -> &'static str {
        "codex"
    }

    /// Solo el rollout. El índice de Codex (`state_5.sqlite`) no se toca: al
    /// listar, Codex salta las filas cuyo archivo ya no está.
    fn owned_paths(&self, src: &SourceRef) -> Option<Vec<PathBuf>> {
        Some(vec![src.path.clone()])
    }

    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let mut out = Vec::new();
        collect_rollouts(&self.root.join("sessions"), 0, &mut out);
        Ok(out)
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let file = fs::File::open(&src.path)
            .with_context(|| format!("no se pudo abrir {}", src.path.display()))?;
        let mut acc = Acc::new(mtime_ms(&src.path).unwrap_or(0));
        let mut reader = BufReader::with_capacity(1 << 20, file);
        let mut buf = Vec::with_capacity(1 << 16);
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 || acc.skip {
                break;
            }
            acc.feed(&buf);
        }
        Ok(acc.finish(&src.id, &src.path))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["codex".into()] }
    }

    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["codex".into(), "resume".into(), session.id.clone()],
        }
    }

    /// Como el por defecto, pero sin los procesos que no son una sesión
    /// interactiva (el servidor compartido hereda la ventana de kitty de
    /// quien lo arrancó).
    fn matches_process(&self, comm: &str, argv: &[String]) -> bool {
        let Some(launcher) = invocation(self.binary(), comm, argv) else {
            return false;
        };
        let args = argv.iter().skip(if launcher { 2 } else { 1 });
        let subcommand = args.into_iter().find(|a| !a.starts_with('-'));
        !subcommand.is_some_and(|s| NON_INTERACTIVE.contains(&s.as_str()))
    }

    /// También los subcomandos sin terminal: desde la 0.1xx las sesiones
    /// hablan con un `codex app-server` de fondo, que es quien más ocupa.
    fn owns_process(&self, comm: &str, argv: &[String]) -> bool {
        invocation(self.binary(), comm, argv).is_some()
    }

    fn live(&self) -> Vec<LiveSession> {
        proc::scan(&|comm, argv| self.matches_process(comm, argv))
            .iter()
            .map(|p| {
                let mut live = LiveSession::from_proc(ID, p);
                live.session_id = thread_of_pid(&self.root, p.pid, &p.cwd);
                live
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mando_core::util::local_day;
    use serde_json::json;
    use std::io::Write;

    const UUID: &str = "01900000-0000-7000-8000-000000000001";

    fn rollout_path(root: &Path, uuid: &str) -> PathBuf {
        let dir = root.join("sessions/2026/05/27");
        fs::create_dir_all(&dir).unwrap();
        dir.join(format!("rollout-2026-05-27T15-36-13-{uuid}.jsonl"))
    }

    fn write_lines(path: &Path, lines: &[String]) {
        let mut f = fs::File::create(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    /// Con el orden de claves de Codex: `timestamp` primero y `type` al
    /// comienzo del payload (el lector confía en ello para saltar líneas).
    fn line(ts: &str, kind: &str, mut payload: Value) -> String {
        let inner = match payload.as_object_mut().and_then(|o| o.remove("type")) {
            Some(t) => {
                let rest = payload.to_string();
                let rest = rest.trim_start_matches('{');
                let sep = if rest == "}" { "" } else { "," };
                format!(r#"{{"type":{t}{sep}{rest}"#)
            }
            None => payload.to_string(),
        };
        format!(r#"{{"timestamp":"{ts}","type":"{kind}","payload":{inner}}}"#)
    }

    fn meta(source: Value) -> String {
        line(
            "2026-05-27T20:36:13.500Z",
            "session_meta",
            json!({"id": UUID, "timestamp": "2026-05-27T20:36:13.000Z", "cwd": "/work/app",
                   "source": source, "git": {"branch": "feat/x", "commit_hash": "abc"},
                   "base_instructions": {"text": "x".repeat(500)}}),
        )
    }

    fn user(ts: &str, text: &str) -> String {
        line(ts, "event_msg", json!({"type": "user_message", "message": text, "images": []}))
    }

    fn tokens(ts: &str, input: u64, cached: u64, output: u64) -> String {
        let total = json!({"input_tokens": input, "cached_input_tokens": cached,
                           "cache_write_input_tokens": 0, "output_tokens": output,
                           "total_tokens": input + output});
        line(
            ts,
            "event_msg",
            json!({"type": "token_count", "info": {"total_token_usage": total,
                   "last_token_usage": total}, "rate_limits": {}}),
        )
    }

    fn turn(ts: &str, model: &str) -> String {
        line(ts, "turn_context", json!({"cwd": "/work/app", "model": model}))
    }

    fn rate(ts: &str, limits: Value) -> String {
        line(ts, "event_msg", json!({"type": "token_count", "info": null, "rate_limits": limits}))
    }

    #[test]
    fn limits_are_the_last_reading_that_has_windows() {
        let windows = |five: f64, week: f64| {
            json!({"limit_id": "codex",
                   "primary": {"used_percent": five, "window_minutes": 300, "resets_at": 1_796_881_776},
                   "secondary": {"used_percent": week, "window_minutes": 10080, "resets_at": 1_796_907_713},
                   "plan_type": "plus"})
        };
        let (_dir, adapter) = adapter_with(&[
            meta(json!("cli")),
            rate("2026-12-10T01:07:36.136Z", windows(93.0, 73.0)),
            rate("2026-12-10T01:08:52.807Z", windows(100.0, 74.0)),
            // Otra familia de cupos, sin ventanas: no tapa la lectura buena.
            rate(
                "2026-12-10T01:08:53.308Z",
                json!({"limit_id": "premium", "primary": null, "secondary": null}),
            ),
            tokens("2026-12-10T01:09:00.000Z", 10, 0, 5),
        ]);
        let limits = adapter.limits().unwrap();
        assert_eq!(limits.at, parse_ts("2026-12-10T01:08:52.807Z").unwrap());
        assert_eq!(
            limits.windows,
            [
                LimitWindow::five_hours(100.0, Some(1_796_881_776_000)),
                LimitWindow::week(74.0, Some(1_796_907_713_000)),
            ]
        );
    }

    #[test]
    fn older_codex_reports_how_long_until_the_reset() {
        let line = rate(
            "2026-12-10T01:00:00.000Z",
            json!({"primary": {"used_percent": 12.5, "resets_in_seconds": 3600}}),
        );
        let limits = limits_in_line(&line).unwrap();
        let at = parse_ts("2026-12-10T01:00:00.000Z").unwrap();
        assert_eq!(limits.windows, [LimitWindow::five_hours(12.5, Some(at + 3_600_000))]);
        assert_eq!(limits_in_line(&tokens("2026-12-10T01:00:00.000Z", 1, 0, 1)), None);
    }

    fn adapter_with(lines: &[String]) -> (tempfile::TempDir, CodexAdapter) {
        let tmp = tempfile::tempdir().unwrap();
        write_lines(&rollout_path(tmp.path(), UUID), lines);
        let adapter = CodexAdapter::with_root(tmp.path());
        (tmp, adapter)
    }

    fn parse_only(adapter: &CodexAdapter) -> Option<SessionMeta> {
        let sources = adapter.list_sources().unwrap();
        assert_eq!(sources.len(), 1);
        adapter.parse(&sources[0]).unwrap()
    }

    #[test]
    fn parses_a_normal_session() {
        let (_tmp, adapter) = adapter_with(&[
            meta(json!("cli")),
            line("2026-05-27T20:36:14.000Z", "event_msg", json!({"type": "task_started"})),
            // Contexto inyectado por la herramienta: no es de la persona.
            line(
                "2026-05-27T20:36:14.100Z",
                "response_item",
                json!({"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "<environment_context>"}]}),
            ),
            turn("2026-05-27T20:36:15.000Z", "gpt-5"),
            user("2026-05-27T20:36:16.000Z", "arregla\n  el login"),
            "esto no es json".to_string(),
            tokens("2026-05-27T20:36:20.000Z", 1000, 400, 50),
            // Mismo acumulado repetido: no cuenta otra vez.
            tokens("2026-05-27T20:36:20.100Z", 1000, 400, 50),
            user("2026-05-27T20:36:30.000Z", "ahora los tests"),
            tokens("2026-05-27T20:36:40.000Z", 2500, 1500, 120),
            // Reinicio del contador: el valor nuevo es el incremento.
            tokens("2026-05-27T20:37:00.000Z", 300, 0, 10),
            line(
                "2026-05-27T20:37:01.000Z",
                "event_msg",
                json!({"type": "token_count", "info": null}),
            ),
        ]);
        let s = parse_only(&adapter).expect("sesión");
        assert_eq!(s.agent, "codex");
        assert_eq!(s.id, UUID);
        assert_eq!(s.cwd, PathBuf::from("/work/app"));
        assert_eq!(s.title, "arregla el login");
        assert_eq!(s.last_prompt.as_deref(), Some("ahora los tests"));
        assert_eq!(s.branch.as_deref(), Some("feat/x"));
        assert_eq!(s.model.as_deref(), Some("gpt-5"));
        assert_eq!(s.messages, 2);
        assert_eq!(s.started_at, parse_ts("2026-05-27T20:36:13.000Z").unwrap());
        assert_eq!(s.last_active, parse_ts("2026-05-27T20:37:01.000Z").unwrap());
        // 2500 + 300 de entrada, 1500 de ellas en caché; 120 + 10 de salida.
        assert_eq!(s.usage, Usage { input: 1300, output: 130, cache_read: 1500, cache_write: 0 });
        assert_eq!(s.cost_usd, None);
        assert_eq!(s.buckets.len(), 1);
        assert_eq!(s.buckets[0].model, "gpt-5");
        assert_eq!(s.buckets[0].day, local_day(parse_ts("2026-05-27T20:36:20.000Z").unwrap()));
        assert_eq!(s.buckets[0].usage, s.usage);
    }

    #[test]
    fn old_sessions_count_user_response_items() {
        let msg = |role: &str, text: &str| {
            line(
                "2026-05-27T20:36:16.000Z",
                "response_item",
                json!({"type": "message", "role": role, "content": [{"type": "input_text", "text": text}]}),
            )
        };
        let (_tmp, adapter) = adapter_with(&[
            meta(json!("cli")),
            msg("user", "# AGENTS.md instructions"),
            msg("user", "hola mundo"),
            msg("assistant", "respuesta"),
        ]);
        let s = parse_only(&adapter).expect("sesión");
        assert_eq!(s.messages, 1);
        assert_eq!(s.title, "hola mundo");
    }

    #[test]
    fn renamed_thread_wins_as_title() {
        let (_tmp, adapter) = adapter_with(&[
            meta(json!("cli")),
            user("2026-05-27T20:36:16.000Z", "primer mensaje"),
            line(
                "2026-05-27T20:36:17.000Z",
                "event_msg",
                json!({"type": "thread_name_updated", "thread_id": UUID, "thread_name": "Mi nombre"}),
            ),
        ]);
        assert_eq!(parse_only(&adapter).unwrap().title, "Mi nombre");
    }

    #[test]
    fn sessions_without_conversation_are_skipped() {
        let (_tmp, adapter) = adapter_with(&[
            meta(json!("vscode")),
            line("2026-05-27T20:36:14.000Z", "event_msg", json!({"type": "task_started"})),
        ]);
        assert!(parse_only(&adapter).is_none());
    }

    #[test]
    fn a_session_owns_only_its_rollout() {
        let (_dir, adapter) = adapter_with(&[meta(json!("cli"))]);
        let sources = adapter.list_sources().unwrap();
        assert_eq!(adapter.owned_paths(&sources[0]), Some(vec![sources[0].path.clone()]));
    }

    #[test]
    fn exec_and_subagent_rollouts_are_skipped() {
        for source in
            [json!("exec"), json!({"subagent": {"thread_spawn": {"parent_thread_id": "x"}}})]
        {
            let (_tmp, adapter) =
                adapter_with(&[meta(source), user("2026-05-27T20:36:16.000Z", "hola")]);
            assert!(parse_only(&adapter).is_none());
        }
    }

    #[test]
    fn session_without_cwd_is_skipped() {
        let no_cwd =
            line("2026-05-27T20:36:13.500Z", "session_meta", json!({"id": UUID, "source": "cli"}));
        let (_tmp, adapter) = adapter_with(&[no_cwd, user("2026-05-27T20:36:16.000Z", "hola")]);
        assert!(parse_only(&adapter).is_none());
    }

    #[test]
    fn missing_store_lists_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = CodexAdapter::with_root(tmp.path().join("no-existe"));
        assert!(adapter.list_sources().unwrap().is_empty());
    }

    #[test]
    fn fingerprint_changes_with_the_file() {
        let (tmp, adapter) = adapter_with(&[meta(json!("cli"))]);
        let before = adapter.list_sources().unwrap();
        assert_eq!(before[0].id, UUID);
        let mut f =
            fs::OpenOptions::new().append(true).open(rollout_path(tmp.path(), UUID)).unwrap();
        writeln!(f, "{}", user("2026-05-27T20:40:00.000Z", "más")).unwrap();
        let after = adapter.list_sources().unwrap();
        assert_ne!(before[0].fingerprint, after[0].fingerprint);
    }

    #[test]
    fn ignores_files_that_are_not_rollouts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions/2026/05/27");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notas.jsonl"), "{}").unwrap();
        fs::write(dir.join("rollout-2026-05-27T15-36-13-corto.jsonl"), "{}").unwrap();
        assert!(CodexAdapter::with_root(tmp.path()).list_sources().unwrap().is_empty());
    }

    #[test]
    fn resume_uses_the_session_id_in_its_folder() {
        let (_tmp, adapter) =
            adapter_with(&[meta(json!("cli")), user("2026-05-27T20:36:16.000Z", "hola")]);
        let s = parse_only(&adapter).unwrap();
        let cmd = adapter.resume_command(&s);
        assert_eq!(cmd.cwd, PathBuf::from("/work/app"));
        assert_eq!(cmd.argv, ["codex", "resume", UUID]);
        assert_eq!(adapter.new_command(Path::new("/x")).argv, ["codex"]);
        assert_eq!((adapter.id(), adapter.binary()), ("codex", "codex"));
    }

    #[test]
    fn process_matching_skips_servers() {
        let a = CodexAdapter::with_root("/x");
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(a.matches_process("codex", &argv(&["codex"])));
        assert!(a.matches_process("codex", &argv(&["codex", "resume", "abc"])));
        assert!(a.matches_process("codex", &argv(&["codex", "--search", "hola"])));
        assert!(a.matches_process("node", &argv(&["node", "/opt/bin/codex.js"])));
        // En Windows: el lanzador de npm y el binario nativo que arranca.
        let npm = r"C:\Users\u\AppData\Roaming\npm\node_modules\@openai\codex";
        let node = argv(&[r"C:\nodejs\node.exe", &format!(r"{npm}\bin\codex.js"), "resume", "x"]);
        assert!(a.matches_process("node", &node));
        assert!(a.matches_process("codex", &argv(&[&format!(r"{npm}\vendor\codex.exe")])));
        let server = argv(&[r"C:\nodejs\node.exe", &format!(r"{npm}\bin\codex.js"), "app-server"]);
        assert!(!a.matches_process("node", &server));
        assert!(!a.matches_process(
            "codex",
            &argv(&["/pkg/bin/codex", "app-server", "--listen", "unix://"])
        ));
        assert!(!a.matches_process("codex", &argv(&["codex", "exec", "haz algo"])));
        assert!(!a.matches_process("codex-code-mode", &argv(&["/pkg/bin/codex-code-mode-host"])));
        assert!(!a.matches_process("zsh", &argv(&["zsh"])));
    }

    #[test]
    fn the_background_service_is_codex_too_but_not_a_session() {
        let a = CodexAdapter::with_root("/nonexistent");
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let daemon = argv(&["/pkg/bin/codex", "app-server", "--listen", "unix://"]);
        assert!(a.owns_process("codex", &daemon));
        assert!(!a.matches_process("codex", &daemon));
        assert!(a.owns_process("codex", &argv(&["codex"])));
        assert!(a.owns_process("node", &argv(&["node", "/opt/bin/codex.js", "exec", "x"])));
        assert!(!a.owns_process("zsh", &argv(&["zsh"])));
        assert!(!a.owns_process("node", &argv(&["node", "/opt/otra-cosa.js"])));
    }

    #[test]
    fn maps_a_process_to_its_thread_through_the_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let logs = Connection::open(tmp.path().join("logs_2.sqlite")).unwrap();
        logs.execute_batch(
            "CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, process_uuid TEXT, thread_id TEXT);
             INSERT INTO logs (ts, ts_nanos, process_uuid, thread_id) VALUES
               (10, 0, 'pid:7:aaa', 'old'), (20, 0, 'pid:7:aaa', 'sub'), (15, 0, 'pid:7:aaa', 'new'),
               (30, 0, 'pid:7:aaa', NULL), (40, 0, 'pid:8:bbb', 'other-folder');",
        )
        .unwrap();
        let state = Connection::open(tmp.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (id TEXT, cwd TEXT, source TEXT);
                 INSERT INTO threads VALUES
                   ('old', '/work/app', 'cli'), ('new', '/work/app', 'cli'),
                   ('sub', '/work/app', '{\"subagent\":{}}'), ('other-folder', '/otra', 'cli');",
            )
            .unwrap();
        let cwd = Path::new("/work/app");
        // 'sub' es lo más reciente pero es un subagente.
        assert_eq!(thread_of_pid(tmp.path(), 7, cwd).as_deref(), Some("new"));
        assert_eq!(thread_of_pid(tmp.path(), 8, cwd), None);
        assert_eq!(thread_of_pid(tmp.path(), 99, cwd), None);
        assert_eq!(thread_of_pid(&tmp.path().join("nada"), 7, cwd), None);
    }

    fn whats(calls: &[ToolCall]) -> Vec<(ToolKind, &str)> {
        calls.iter().map(|c| (c.kind, c.what.as_str())).collect()
    }

    const T0: &str = "2026-05-27T15:00:00.000Z";

    fn program(call_id: &str, script: &str) -> String {
        line(
            T0,
            "response_item",
            json!({"type": "custom_tool_call", "name": "exec", "call_id": call_id,
                   "status": "completed", "input": script}),
        )
    }

    fn output(call_id: &str) -> String {
        line(
            T0,
            "response_item",
            json!({"type": "custom_tool_call_output", "call_id": call_id, "output": "x".repeat(500)}),
        )
    }

    fn turn_event(kind: &str) -> String {
        line(T0, "event_msg", json!({"type": kind}))
    }

    #[test]
    fn a_program_is_read_as_the_tools_it_calls() {
        let calls = |script: &str| {
            code_calls(script, 0).into_iter().map(|c| (c.kind, c.what)).collect::<Vec<_>>()
        };
        let is = |kind: ToolKind, what: &str| (kind, what.to_string());
        assert_eq!(
            calls(
                r#"text(await tools.exec_command({cmd:"cd api && gcloud run deploy api --region us","max_output_tokens":3300}))"#
            ),
            [is(ToolKind::Shell, "gcloud run deploy")]
        );
        // Con la carpeta primero y el comando entre acentos graves.
        assert_eq!(
            calls(
                "const r = await tools.exec_command({workdir:\"/repo\", cmd:`vercel deploy --prod`}); text(r);"
            ),
            [is(ToolKind::Shell, "vercel deploy")]
        );
        // Comillas escapadas dentro del comando.
        assert_eq!(
            calls(r#"text(await tools.exec_command({cmd:"gh api \"repos/x/y\" | jq ."}))"#),
            [is(ToolKind::Shell, "gh api")]
        );
        // Varias a la vez, cada una con lo suyo.
        assert_eq!(
            calls(
                "const out=await Promise.all([\n tools.mcp__cortex__graph_query({q:\"x\"}),\n \
                 tools.exec_command({cmd:\"git status\"})]);\ntext(await tools.view_image({path:\"a.png\"}))"
            ),
            [
                is(ToolKind::Mcp, "cortex · graph_query"),
                is(ToolKind::Shell, "git status"),
                is(ToolKind::Read, "imagen"),
            ]
        );
        assert_eq!(
            calls(
                r#"text(await tools.apply_patch("*** Begin Patch\n*** Update File: core/internal/mapview.go\n@@\n"))"#
            ),
            [is(ToolKind::Edit, "mapview.go")]
        );
        // El parche en una variable: se busca en todo el programa.
        assert_eq!(
            calls(
                "const patch = `*** Begin Patch\n*** Add File: docs/nota.md\n+hola`;\ntext(await tools.apply_patch(patch))"
            ),
            [is(ToolKind::Edit, "nota.md")]
        );
        // Un comando que no es un texto fijo.
        assert_eq!(
            calls("text(await tools.exec_command({cmd: c}))"),
            [is(ToolKind::Shell, "terminal")]
        );
        assert_eq!(
            calls("text(await tools.update_goal({status:\"blocked\"}))"),
            [is(ToolKind::Other, "update_goal")]
        );
        assert!(calls("text(ALL_TOOLS.filter(x=>x.name))").is_empty());
    }

    #[test]
    fn the_call_in_flight_is_the_one_without_output() {
        let lines = [
            turn_event("task_started"),
            program("c1", r#"text(await tools.exec_command({cmd:"gh pr list"}))"#),
            output("c1"),
            program(
                "c2",
                r#"text(await tools.exec_command({cmd:"terraform apply -auto-approve"}))"#,
            ),
        ];
        let tracked = track(&lines.join("\n"));
        assert_eq!(tracked.events, 4);
        assert_eq!(tracked.turn_open, Some(true));
        let activity = tracked.tracker.into_activity();
        assert_eq!(whats(&activity.running), [(ToolKind::Shell, "terraform apply")]);
        assert_eq!(activity.running[0].since, parse_ts(T0).unwrap());
        assert_eq!(activity.recent, ["terraform", "gh"]);

        // Si el turno se corta, lo que quedó abierto ya no corre.
        for end in ["turn_aborted", "task_complete"] {
            let text = format!("{}\n{}", lines.join("\n"), turn_event(end));
            let tracked = track(&text);
            assert_eq!(tracked.turn_open, Some(false));
            assert!(tracked.tracker.into_activity().running.is_empty(), "{end}");
        }
    }

    #[test]
    fn older_call_formats_are_understood_too() {
        let call = |payload: Value| {
            let text = line(T0, "response_item", payload);
            let activity = track(&text).tracker.into_activity();
            activity.running.into_iter().map(|c| (c.kind, c.what)).collect::<Vec<_>>()
        };
        let is = |kind: ToolKind, what: &str| vec![(kind, what.to_string())];
        assert_eq!(
            call(json!({"type": "function_call", "name": "shell", "call_id": "a",
                        "arguments": r#"{"command":["bash","-lc","cd web && npm run build"]}"#})),
            is(ToolKind::Shell, "npm run build")
        );
        assert_eq!(
            call(json!({"type": "function_call", "name": "exec_command", "call_id": "a",
                        "arguments": r#"{"cmd":"kubectl -n prod get pods"}"#})),
            is(ToolKind::Shell, "kubectl get pods")
        );
        assert_eq!(
            call(json!({"type": "local_shell_call", "call_id": "a",
                        "action": {"command": ["docker", "compose", "up", "-d"]}})),
            is(ToolKind::Shell, "docker compose up")
        );
        assert_eq!(
            call(json!({"type": "function_call", "name": "spawn_agent", "call_id": "a",
                        "arguments": "{}"})),
            is(ToolKind::Agent, "")
        );
        assert_eq!(
            call(json!({"type": "function_call", "name": "request_user_input_async",
                        "call_id": "a", "arguments": "{}"})),
            is(ToolKind::Ask, "")
        );
    }

    #[test]
    fn subagents_show_while_their_turn_is_open() {
        let tmp = tempfile::tempdir().unwrap();
        let rollout = |name: &str, lines: &[String]| {
            let path = tmp.path().join(format!("{name}.jsonl"));
            write_lines(&path, lines);
            path.to_string_lossy().into_owned()
        };
        let working = rollout(
            "working",
            &[
                turn_event("task_started"),
                program("c1", r#"text(await tools.exec_command({cmd:"rg -n login src"}))"#),
            ],
        );
        let done = rollout("done", &[turn_event("task_started"), turn_event("task_complete")]);
        let grandchild = rollout("grandchild", &[turn_event("task_started")]);
        let state = Connection::open(tmp.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (id TEXT, rollout_path TEXT, agent_nickname TEXT,
                                       agent_role TEXT, created_at_ms INTEGER);
                 CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT,
                                                  status TEXT);",
            )
            .unwrap();
        for (id, path, nickname, role, parent) in [
            ("w", working.as_str(), "Hypatia", "explorer", "madre"),
            ("d", done.as_str(), "Hume", "worker", "madre"),
            ("g", grandchild.as_str(), "Newton", "explorer", "w"),
            ("otra", done.as_str(), "Ajeno", "worker", "otra-madre"),
        ] {
            state
                .execute(
                    "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, 0)",
                    [id, path, nickname, role],
                )
                .unwrap();
            state
                .execute("INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')", [parent, id])
                .unwrap();
        }
        let now = now_ms();
        let agents = running_subagents(tmp.path(), "madre", now);
        let seen: Vec<(&str, &str, &str, u32)> = agents
            .iter()
            .map(|a| (a.id.as_str(), a.title.as_str(), a.role.as_str(), a.depth))
            .collect();
        assert_eq!(seen, [("w", "Hypatia", "explorer", 1), ("g", "Newton", "explorer", 2)]);
        assert_eq!(whats(&agents[0].running), [(ToolKind::Shell, "rg")]);
        // Un turno que quedó abierto hace mucho es un resto, no un subagente.
        assert!(running_subagents(tmp.path(), "madre", now + SUBAGENT_BUSY_MS + 60_000).is_empty());
        // Sin el registro de hilos no hay nada que listar.
        assert!(running_subagents(&tmp.path().join("nada"), "madre", now).is_empty());
    }

    /// Lee el almacén real e imprime solo conteos.
    /// `cargo test --release -p mando-adapters --no-default-features --features codex -- --ignored --nocapture real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = CodexAdapter::new();
        let started = std::time::Instant::now();
        let sources = adapter.list_sources().unwrap();
        let listed = started.elapsed();
        let (mut ok, mut skipped, mut failed, mut tokens, mut messages) = (0, 0, 0, 0u64, 0u64);
        for src in &sources {
            match adapter.parse(src) {
                Ok(Some(s)) => {
                    ok += 1;
                    tokens += s.usage.total();
                    messages += s.messages as u64;
                }
                Ok(None) => skipped += 1,
                Err(_) => failed += 1,
            }
        }
        let live = adapter.live();
        let with_id = live.iter().filter(|l| l.session_id.is_some()).count();
        let known = live
            .iter()
            .filter_map(|l| l.session_id.as_ref())
            .filter(|id| sources.iter().any(|s| &s.id == *id))
            .count();
        println!(
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} mensajes={messages} tokens={tokens} listar={listed:?} total={:?} vivas={} con_id={with_id} id_en_disco={known}",
            sources.len(),
            started.elapsed(),
            live.len()
        );
        assert_eq!(failed, 0);
    }
}
