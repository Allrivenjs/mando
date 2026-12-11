//! Claude Code.
//!
//! En disco, bajo `~/.claude` (o `$CLAUDE_CONFIG_DIR`):
//! - `projects/<carpeta-codificada>/<id>.jsonl`: una sesión por archivo, una
//!   línea JSON por evento. La carpeta codificada es la ruta de lanzamiento
//!   con todo lo que no sea letra o número ASCII cambiado por `-`.
//! - `projects/<carpeta-codificada>/<id>/subagents/agent-*.jsonl`: transcritos
//!   de subagentes. Su uso cuenta para la sesión.
//! - `sessions/<pid>.json`: un archivo por proceso vivo, con la sesión que
//!   corre y su estado. Da el cruce exacto proceso → sesión.

use crate::common::{
    Buckets, Clipped, activity_in_tail, file_fingerprint, file_name, mtime_ms, plain_name,
    title_from_prompt, track_tail,
};
use anyhow::{Context, Result};
use mando_core::activity::{Activity, SubAgent, ToolCall, ToolKind, Tracker};
use mando_core::adapter::{
    AgentAdapter, AgentCommand, LiveSession, STATUS_BUSY, STATUS_IDLE, STATUS_UNKNOWN,
    STATUS_WAITING, SourceRef, window_of,
};
use mando_core::limits::{LimitWindow, Limits};
use mando_core::model::{SessionMeta, Usage};
use mando_core::proc;
use mando_core::util::{base_name, home, now_ms, one_line, parse_ts, program_name, truncate};
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub const ID: &str = "claude";

pub struct ClaudeAdapter {
    root: PathBuf,
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        let root = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".claude"));
        Self::with_root(root)
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        ClaudeAdapter { root: root.into() }
    }
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// Carpetas donde Claude Code guarda, bajo el id de cada sesión, cosas que
/// son solo de ella: copias de los archivos que editó, su entorno y su lista
/// de tareas.
const SESSION_DIRS: [&str; 3] = ["file-history", "session-env", "tasks"];

/// Nombre de carpeta que Claude Code usa para una ruta de lanzamiento.
fn encode_cwd(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn subagent_files(session_file: &Path) -> Vec<PathBuf> {
    let dir = session_file.with_extension("").join("subagents");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
}

// ---- formato de línea -------------------------------------------------------

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
    message: Option<Message>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<Clipped>,
    #[serde(rename = "customTitle")]
    custom_title: Option<Clipped>,
    #[serde(rename = "agentName")]
    agent_name: Option<Clipped>,
    #[serde(rename = "lastPrompt")]
    last_prompt: Option<Clipped>,
    summary: Option<Clipped>,
    #[serde(rename = "totalCostUSD")]
    total_cost_usd: Option<f64>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<RawUsage>,
    #[serde(default)]
    content: Content,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

/// Del contenido de un mensaje solo interesa el primer texto y saber si trae
/// resultados de herramientas. Se lee sin materializar el resto.
#[derive(Default)]
struct Content {
    text: Option<String>,
    has_tool_result: bool,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<Clipped>,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ContentVisitor;
        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("texto o lista de bloques")
            }
            fn visit_str<E>(self, v: &str) -> Result<Content, E> {
                Ok(Content { text: Some(v.chars().take(400).collect()), has_tool_result: false })
            }
            fn visit_unit<E>(self) -> Result<Content, E> {
                Ok(Content::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut out = Content::default();
                while let Some(block) = seq.next_element::<Block>()? {
                    match block.kind.as_deref() {
                        Some("text") if out.text.is_none() => out.text = block.text.map(|c| c.0),
                        Some("tool_result") => out.has_tool_result = true,
                        _ => {}
                    }
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::default())
            }
        }
        d.deserialize_any(ContentVisitor)
    }
}

/// Mensaje escrito por la persona, sin los que genera la propia herramienta
/// (salidas de comandos, avisos del sistema, resultados de herramientas).
fn human_prompt(line: &Line) -> Option<&str> {
    if line.is_meta == Some(true)
        || line.is_sidechain == Some(true)
        || line.is_compact_summary == Some(true)
    {
        return None;
    }
    let content = &line.message.as_ref()?.content;
    if content.has_tool_result {
        return None;
    }
    let text = content.text.as_deref()?.trim_start();
    let generated = text.is_empty()
        || text.starts_with('<')
        || text.starts_with("[Request interrupted")
        || text.starts_with("Caveat:");
    (!generated).then_some(text)
}

// ---- acumulador -------------------------------------------------------------

#[derive(Default)]
struct Acc {
    project_dir: String,
    first_cwd: Option<String>,
    matching_cwd: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    started: Option<i64>,
    last: Option<i64>,
    prompts: u32,
    first_prompt: Option<String>,
    last_prompt: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    agent_name: Option<String>,
    summary: Option<String>,
    /// El costo acumulado puede reiniciarse dentro de un archivo; se suman
    /// los tramos ya cerrados más el valor vigente.
    cost_closed: f64,
    cost_last: Option<f64>,
    /// Hubo respuestas del modelo después del último costo anotado.
    usage_after_cost: bool,
    /// Por id de mensaje: una respuesta se escribe en varias líneas que
    /// repiten su uso, y solo debe contarse una vez (la última).
    usage: HashMap<String, (i64, String, Usage)>,
    anonymous: u64,
}

impl Acc {
    /// Procesa una línea. `main` es falso para los transcritos de subagentes,
    /// de los que solo se toma el uso.
    fn feed(&mut self, bytes: &[u8], main: bool) {
        // Líneas voluminosas que no aportan al índice.
        const SKIP: [&[u8]; 2] = [br#"{"type":"api-request"#, br#"{"type":"file-history"#];
        if SKIP.iter().any(|prefix| bytes.starts_with(prefix)) {
            return;
        }
        // Una línea ilegible (por ejemplo la última, a medio escribir) se salta.
        let Ok(line) = serde_json::from_slice::<Line>(bytes) else {
            return;
        };
        let ts = line.timestamp.as_deref().and_then(parse_ts);
        let kind = line.kind.as_deref().unwrap_or("");

        if kind == "assistant"
            && let Some(msg) = &line.message
        {
            self.take_usage(msg, ts);
            self.usage_after_cost |= main && msg.usage.is_some();
        }
        if !main {
            return;
        }
        match kind {
            "user" | "assistant" => {
                if let Some(ts) = ts {
                    self.started = Some(self.started.map_or(ts, |s| s.min(ts)));
                    self.last = Some(self.last.map_or(ts, |l| l.max(ts)));
                }
                if let Some(cwd) = &line.cwd {
                    if self.first_cwd.is_none() {
                        self.first_cwd = Some(cwd.clone());
                    }
                    if self.matching_cwd.is_none() && encode_cwd(cwd) == self.project_dir {
                        self.matching_cwd = Some(cwd.clone());
                    }
                }
                if let Some(branch) = line.git_branch.as_deref().filter(|b| !b.is_empty()) {
                    self.branch = Some(branch.to_string());
                }
                if kind == "user"
                    && let Some(text) = human_prompt(&line)
                {
                    self.prompts += 1;
                    if self.first_prompt.is_none() {
                        self.first_prompt = Some(text.to_string());
                    }
                }
            }
            "ai-title" => self.ai_title = line.ai_title.map(|c| c.0).or(self.ai_title.take()),
            "custom-title" => {
                self.custom_title = line.custom_title.map(|c| c.0).or(self.custom_title.take())
            }
            "agent-name" => {
                self.agent_name = line.agent_name.map(|c| c.0).or(self.agent_name.take())
            }
            "summary" => self.summary = line.summary.map(|c| c.0).or(self.summary.take()),
            "last-prompt" => {
                self.last_prompt = line.last_prompt.map(|c| c.0).or(self.last_prompt.take())
            }
            "cost-state" => {
                if let Some(cost) = line.total_cost_usd {
                    if let Some(prev) = self.cost_last
                        && cost < prev
                    {
                        self.cost_closed += prev;
                    }
                    self.cost_last = Some(cost);
                    self.usage_after_cost = false;
                }
            }
            _ => {}
        }
    }

    fn take_usage(&mut self, msg: &Message, ts: Option<i64>) {
        let Some(raw) = &msg.usage else { return };
        let model = msg.model.as_deref().unwrap_or("desconocido");
        // Respuestas que fabrica la propia herramienta, sin llamada al modelo.
        if model == "<synthetic>" {
            return;
        }
        if self.model.as_deref() != Some(model) {
            self.model = Some(model.to_string());
        }
        let usage = Usage {
            input: raw.input_tokens.unwrap_or(0),
            output: raw.output_tokens.unwrap_or(0),
            cache_read: raw.cache_read_input_tokens.unwrap_or(0),
            cache_write: raw.cache_creation_input_tokens.unwrap_or(0),
        };
        let key = match &msg.id {
            Some(id) => id.clone(),
            None => {
                self.anonymous += 1;
                format!("anon-{}", self.anonymous)
            }
        };
        let ts = ts.or(self.last).unwrap_or(0);
        self.usage.insert(key, (ts, model.to_string(), usage));
    }

    fn finish(self, id: &str, source: &Path) -> Option<SessionMeta> {
        // Sin carpeta no hay dónde reanudarla.
        let cwd = self.matching_cwd.or(self.first_cwd)?;
        let fallback_ts = mtime_ms(source).unwrap_or(0);
        let mut buckets = Buckets::default();
        for (ts, model, usage) in self.usage.into_values() {
            buckets.add(if ts > 0 { ts } else { fallback_ts }, &model, &usage);
        }
        let usage = buckets.total();
        if self.prompts == 0 && usage.is_zero() {
            return None;
        }
        let title = self
            .custom_title
            .or(self.ai_title)
            .or(self.agent_name)
            .or(self.summary)
            .or(self.first_prompt.as_deref().map(title_from_prompt))
            .or(self.last_prompt.as_deref().map(title_from_prompt))
            .unwrap_or_else(|| "(sin título)".to_string());
        let mut meta = SessionMeta {
            agent: ID.to_string(),
            id: id.to_string(),
            cwd: PathBuf::from(cwd),
            title,
            last_prompt: self.last_prompt.as_deref().map(title_from_prompt),
            branch: self.branch,
            model: self.model,
            started_at: self.started.unwrap_or(fallback_ts),
            last_active: self.last.unwrap_or(fallback_ts),
            messages: self.prompts,
            usage,
            cost_usd: self.cost_last.map(|last| self.cost_closed + last),
            cost_partial: self.cost_last.is_some() && self.usage_after_cost,
            buckets: buckets.into_vec(),
            source: source.to_path_buf(),
        };
        meta.prorate_cost();
        Some(meta)
    }
}

fn feed_file(acc: &mut Acc, path: &Path, main: bool) -> Result<()> {
    let file =
        fs::File::open(path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::with_capacity(1 << 16);
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        acc.feed(&buf, main);
    }
}

// ---- procesos vivos ---------------------------------------------------------

#[derive(Deserialize)]
struct PidFile {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: String,
    cwd: String,
    kind: Option<String>,
    status: Option<String>,
    /// En una sesión de fondo, el trabajo que es.
    #[serde(rename = "jobId")]
    job_id: Option<String>,
    /// En una sesión de terminal, el trabajo de fondo del que quedó de vista.
    #[serde(rename = "parkedJobId")]
    parked_job_id: Option<String>,
}

/// El trabajo de fondo que una sesión de terminal está mostrando. Claude
/// Code puede pasar la conversación a un proceso de fondo y dejar la terminal
/// como su vista: desde ahí el archivo de la terminal ya no cambia, y la
/// sesión y el estado de verdad son los del trabajo.
fn parked_job<'a>(files: &'a [PidFile], file: &PidFile) -> Option<&'a PidFile> {
    let job = file.parked_job_id.as_deref()?;
    files.iter().find(|f| f.pid != file.pid && f.job_id.as_deref() == Some(job))
}

/// El trabajo de fondo que una terminal muestra con `claude attach <trabajo>`.
/// Esa terminal no escribe archivo de sesión propio.
fn attached_job(argv: &[String]) -> Option<&str> {
    match (argv.get(1).map(String::as_str), argv.get(2)) {
        (Some("attach"), Some(job)) if !job.is_empty() && !job.starts_with('-') => Some(job),
        _ => None,
    }
}

/// El archivo del trabajo de fondo con ese nombre.
fn job_file<'a>(files: &'a [PidFile], job: &str) -> Option<&'a PidFile> {
    files.iter().find(|f| f.job_id.as_deref() == Some(job))
}

/// Si la línea de comando es la de ese binario aunque el proceso haya
/// cambiado su título: los trabajos de fondo de Claude Code dejan todo el
/// comando en un solo argumento (`claude bg-spare …`) y por nombre de proceso
/// el número de versión.
fn titled_as(argv: &[String], bin: &str) -> bool {
    argv.first()
        .and_then(|first| first.split_whitespace().next())
        .is_some_and(|word| program_name(base_name(word)) == bin)
}

fn read_pid_files(dir: &Path) -> Vec<PidFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| serde_json::from_slice(&fs::read(p).ok()?).ok())
        .collect()
}

fn normalize_status(status: Option<&str>) -> String {
    match status {
        Some("busy") => STATUS_BUSY.to_string(),
        Some("idle") => STATUS_IDLE.to_string(),
        Some("waiting") => STATUS_WAITING.to_string(),
        // Estados que no conocemos se muestran tal cual.
        Some(other) => other.to_string(),
        None => STATUS_UNKNOWN.to_string(),
    }
}

// ---- qué está usando --------------------------------------------------------

/// Cuánto se conserva de la explicación que el agente da de un comando.
const NOTE_MAX: usize = 120;
/// Y de un patrón de búsqueda o del encargo a un subagente.
const WHAT_MAX: usize = 48;
/// Un subagente sin marcar como terminado cuenta como en marcha si escribió
/// hace este tiempo o menos…
const SUBAGENT_FRESH_MS: i64 = 2 * 60 * 1000;
/// …o hace este, si tiene una herramienta esperando respuesta (un comando
/// largo no escribe nada mientras corre). Más viejo que esto es un resto de
/// una sesión que se cortó.
const SUBAGENT_BUSY_MS: i64 = 30 * 60 * 1000;

/// Una línea del transcrito, con lo justo para seguir las herramientas.
#[derive(Deserialize)]
struct TailLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    message: Option<TailMessage>,
}

#[derive(Deserialize)]
struct TailMessage {
    #[serde(default)]
    content: TailContent,
}

/// Los bloques de un mensaje que piden o responden una herramienta, y si el
/// mensaje trae texto. Lo demás (salidas, imágenes) se salta sin guardarse.
#[derive(Default)]
struct TailContent {
    blocks: Vec<TailBlock>,
    text: bool,
}

#[derive(Deserialize)]
struct TailBlock {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    name: Option<String>,
    input: Option<Value>,
    tool_use_id: Option<String>,
}

impl<'de> Deserialize<'de> for TailContent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct TailVisitor;
        impl<'de> Visitor<'de> for TailVisitor {
            type Value = TailContent;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("texto o lista de bloques")
            }
            fn visit_str<E>(self, v: &str) -> Result<TailContent, E> {
                Ok(TailContent { blocks: Vec::new(), text: !v.trim().is_empty() })
            }
            fn visit_unit<E>(self) -> Result<TailContent, E> {
                Ok(TailContent::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TailContent, A::Error> {
                let mut out = TailContent::default();
                while let Some(block) = seq.next_element::<TailBlock>()? {
                    match block.kind.as_deref() {
                        Some("tool_use" | "tool_result") => out.blocks.push(block),
                        Some("text") => out.text = true,
                        _ => {}
                    }
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TailContent, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(TailContent::default())
            }
        }
        d.deserialize_any(TailVisitor)
    }
}

/// El servidor de una dirección web, sin usuario ni ruta.
fn web_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit('@').next().unwrap_or(authority).to_string()
}

/// Traduce una llamada de Claude Code a lo que se muestra.
fn tool_call(name: &str, input: Option<&Value>, since: i64) -> ToolCall {
    let text = |key: &str| input.and_then(|i| i.get(key)).and_then(Value::as_str);
    let short = |key: &str| text(key).map(|t| truncate(&one_line(t), WHAT_MAX)).unwrap_or_default();
    let file = |key: &str| text(key).map(file_name).unwrap_or_default();
    match name {
        "Bash" => {
            let mut call = ToolCall::shell(text("command").unwrap_or_default(), since);
            call.note = text("description").map(|d| truncate(&one_line(d), NOTE_MAX));
            call
        }
        "Read" => ToolCall::new(ToolKind::Read, file("file_path"), since),
        "Edit" | "MultiEdit" => ToolCall::new(ToolKind::Edit, file("file_path"), since),
        "NotebookEdit" => ToolCall::new(ToolKind::Edit, file("notebook_path"), since),
        "Write" => ToolCall::new(ToolKind::Write, file("file_path"), since),
        "Grep" | "Glob" => ToolCall::new(ToolKind::Search, short("pattern"), since),
        "WebFetch" => {
            ToolCall::new(ToolKind::Web, text("url").map(web_host).unwrap_or_default(), since)
        }
        "WebSearch" => ToolCall::new(ToolKind::Web, short("query"), since),
        "Agent" | "Task" => {
            let mut call = ToolCall::new(ToolKind::Agent, short("subagent_type"), since);
            call.note = text("description").map(|d| truncate(&one_line(d), NOTE_MAX));
            call
        }
        "AskUserQuestion" | "ExitPlanMode" => ToolCall::new(ToolKind::Ask, "", since),
        "Skill" => ToolCall::new(ToolKind::Other, format!("skill {}", short("skill")), since),
        other => ToolCall::mcp(other, since)
            .unwrap_or_else(|| ToolCall::new(ToolKind::Other, other, since)),
    }
}

/// Sigue las herramientas pedidas y respondidas en un trozo de transcrito.
/// `sidechain` elige de quién: la conversación principal o un subagente.
/// Devuelve también cuántos mensajes reconoció.
fn track(text: &str, sidechain: bool) -> (Tracker, usize) {
    let mut tracker = Tracker::default();
    let mut events = 0;
    for raw in text.lines() {
        // Casi todo lo que pesa (peticiones al modelo, adjuntos) no lleva
        // ninguna de estas marcas y se salta sin leerlo como JSON.
        let wanted = raw.contains("\"tool_use\"")
            || raw.contains("\"tool_result\"")
            || raw.contains("\"type\":\"user\"");
        if !wanted {
            continue;
        }
        let Ok(line) = serde_json::from_str::<TailLine>(raw) else {
            continue;
        };
        if line.is_sidechain.unwrap_or(false) != sidechain {
            continue;
        }
        let assistant = match line.kind.as_deref() {
            Some("assistant") => true,
            Some("user") => false,
            _ => continue,
        };
        events += 1;
        let Some(message) = line.message else { continue };
        let since = line.timestamp.as_deref().and_then(parse_ts).unwrap_or(0);
        let mut answered = false;
        for block in &message.content.blocks {
            match (assistant, block.kind.as_deref()) {
                (true, Some("tool_use")) => {
                    if let (Some(id), Some(name)) = (&block.id, &block.name) {
                        tracker.start(id, tool_call(name, block.input.as_ref(), since));
                    }
                }
                (false, Some("tool_result")) => {
                    answered = true;
                    if let Some(id) = &block.tool_use_id {
                        tracker.finish(id);
                    }
                }
                _ => {}
            }
        }
        // Un mensaje de la persona (o una interrupción) abre otro turno: lo
        // que hubiera quedado sin respuesta ya no corre. Los que inserta la
        // propia herramienta a mitad de turno van marcados como `isMeta`.
        if !assistant && !answered && message.content.text && line.is_meta != Some(true) {
            tracker.turn_boundary();
        }
    }
    (tracker, events)
}

/// Lo que Claude Code anota de un subagente junto a su transcrito.
#[derive(Deserialize)]
struct AgentMeta {
    #[serde(rename = "agentType")]
    agent_type: Option<String>,
    description: Option<String>,
    #[serde(rename = "toolUseId")]
    tool_use_id: Option<String>,
    #[serde(rename = "spawnDepth")]
    spawn_depth: Option<u32>,
    finished: Option<bool>,
}

/// Subagentes de una sesión que siguen trabajando. `parent` es lo leído de
/// la conversación principal: dice cuáles está esperando ahora mismo.
fn running_subagents(session_file: &Path, parent: &Tracker, now: i64) -> Vec<SubAgent> {
    let mut found: Vec<(i64, SubAgent)> = Vec::new();
    for transcript in subagent_files(session_file) {
        let Some(last_active) = mtime_ms(&transcript) else { continue };
        if now - last_active > SUBAGENT_BUSY_MS {
            continue;
        }
        let meta: Option<AgentMeta> = fs::read(transcript.with_extension("meta.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(meta) = meta.filter(|m| m.finished != Some(true)) else {
            continue;
        };
        let own = activity_in_tail(&transcript, |text| track(text, true)).unwrap_or_default();
        let awaited = meta.tool_use_id.as_deref().is_some_and(|id| parent.is_open(id));
        let fresh = now - last_active <= SUBAGENT_FRESH_MS;
        if !(awaited || fresh || !own.running.is_empty()) {
            continue;
        }
        let id = transcript
            .file_stem()
            .map(|stem| stem.to_string_lossy().trim_start_matches("agent-").to_string())
            .unwrap_or_default();
        // Los archivos se crean al lanzarlo: su fecha de creación ordena.
        let born = transcript
            .metadata()
            .ok()
            .and_then(|m| m.created().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(last_active, |d| d.as_millis() as i64);
        found.push((
            born,
            SubAgent {
                id,
                role: meta.agent_type.unwrap_or_default(),
                title: meta
                    .description
                    .map(|d| truncate(&one_line(&d), NOTE_MAX))
                    .unwrap_or_default(),
                depth: meta.spawn_depth.unwrap_or(1).max(1),
                last_active,
                running: own.running,
            },
        ));
    }
    found.sort_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
    found.into_iter().map(|(_, agent)| agent).collect()
}

/// Qué está usando la sesión guardada en `session_file`, con sus subagentes.
fn session_activity(session_file: &Path, now: i64) -> Option<Activity> {
    let parent = track_tail(session_file, |text| track(text, false))?;
    // Antes de resumir: los subagentes se cruzan con lo que la conversación
    // está esperando ahora.
    let agents = running_subagents(session_file, &parent, now);
    let mut activity = parent.into_activity();
    activity.agents = agents;
    Some(activity)
}

// ---- contrato ---------------------------------------------------------------

/// Dónde guardan su estado los plugins de Claude Code, bajo la raíz.
const PLUGIN_STORE: &str = "plugins/store";
/// Claude Code no deja sus cupos en disco. Sí los anotan dos plugins, que los
/// reciben del propio Claude Code después de cada respuesta: Sub Meter
/// (`sub-meter@better-claude`), que guarda la ventana de 5 horas y la semanal,
/// y el de este proyecto (`claude/limits-keeper`), que guarda todas las que
/// lleguen. Cada uno deja su almacén con su nombre por delante.
const LIMIT_STORES: [&str; 2] = ["limits-keeper_", "sub-meter_"];

#[derive(Deserialize)]
struct MeterStore {
    #[serde(default)]
    limits: Vec<MeterLimit>,
    /// Cuándo se tomó la lectura, en milisegundos.
    #[serde(default)]
    at: f64,
}

#[derive(Deserialize)]
struct MeterLimit {
    kind: String,
    #[serde(rename = "percentUsed")]
    percent_used: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<String>,
    /// Cuándo se leyó esta ventana, si el plugin lo anota una por una: la de
    /// un modelo llega solo cuando se usa ese modelo.
    at: Option<f64>,
}

/// Las ventanas de un almacén, cada una con el momento de su lectura.
fn parse_limit_store(text: &str) -> Vec<(i64, LimitWindow)> {
    let Ok(store) = serde_json::from_str::<MeterStore>(text) else {
        return Vec::new();
    };
    store
        .limits
        .iter()
        .filter_map(|limit| {
            let used = limit.percent_used?;
            let resets_at = limit.resets_at.as_deref().and_then(parse_ts);
            let window = match limit.kind.as_str() {
                "five_hour" => LimitWindow::five_hours(used, resets_at),
                "seven_day" => LimitWindow::week(used, resets_at),
                // No es una ventana: dice si el excedente entra en la semana.
                "seven_day_overage_included" => return None,
                // La semana de un solo modelo o producto: `seven_day_opus`.
                other => {
                    let scope = other.strip_prefix("seven_day_").filter(|s| !s.is_empty())?;
                    LimitWindow::week(used, resets_at).scoped(&scope.replace('_', " "))
                }
            };
            Some((limit.at.unwrap_or(store.at) as i64, window))
        })
        .collect()
}

/// Margen para dar por iguales dos horas de renovación, en milisegundos.
const SAME_RESET_MS: i64 = 60_000;

/// Si `new` dice más que `old` sobre la misma ventana. La hora en que se
/// guardó una lectura no basta: una sesión puede guardar tarde una cifra que
/// tenía de antes. Lo que no engaña es la ventana misma: la que se renueva más
/// tarde es la vigente, y dentro de una misma ventana lo gastado solo crece,
/// así que la cifra más alta es la más reciente.
fn says_more(new: &(i64, LimitWindow), old: &(i64, LimitWindow)) -> bool {
    match (new.1.resets_at, old.1.resets_at) {
        (Some(a), Some(b)) if (a - b).abs() > SAME_RESET_MS => a > b,
        (Some(_), Some(_)) => (new.1.used_percent, new.0) > (old.1.used_percent, old.0),
        // Sin hora de renovación no hay con qué comparar: vale la más nueva.
        _ => new.0 > old.0,
    }
}

/// Una sola lectura con lo de todos los almacenes, ventana por ventana. La
/// hora de la lectura es la de la más nueva; una ventana que no vino en ella
/// conserva su última cifra.
fn merge_limits(readings: Vec<(i64, LimitWindow)>) -> Option<Limits> {
    let at = readings.iter().map(|(at, _)| *at).max()?;
    let mut best: Vec<(i64, LimitWindow)> = Vec::new();
    for reading in readings {
        let same = |kept: &(i64, LimitWindow)| {
            (kept.1.minutes, &kept.1.scope) == (reading.1.minutes, &reading.1.scope)
        };
        match best.iter().position(same) {
            Some(i) if says_more(&reading, &best[i]) => best[i] = reading,
            Some(_) => {}
            None => best.push(reading),
        }
    }
    Limits::new("claude", best.into_iter().map(|(_, window)| window).collect(), at)
}

impl AgentAdapter for ClaudeAdapter {
    fn limits(&self) -> Option<Limits> {
        let entries = fs::read_dir(self.root.join(PLUGIN_STORE)).ok()?;
        let readings = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                name.ends_with(".json") && LIMIT_STORES.iter().any(|store| name.starts_with(store))
            })
            // Puede haber más de uno por plugin (otra versión, otro origen).
            .filter_map(|path| fs::read_to_string(path).ok())
            .flat_map(|text| parse_limit_store(&text))
            .collect();
        merge_limits(readings)
    }

    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn binary(&self) -> &'static str {
        "claude"
    }

    fn packages(&self) -> &'static [&'static str] {
        &["claude-code"]
    }

    /// El transcrito, su carpeta gemela (subagentes, salidas de herramientas)
    /// y lo que Claude Code guarda aparte bajo el id de la sesión.
    fn owned_paths(&self, src: &SourceRef) -> Option<Vec<PathBuf>> {
        let mut paths = vec![src.path.clone(), src.path.with_extension("")];
        if plain_name(&src.id) {
            paths.extend(SESSION_DIRS.iter().map(|dir| self.root.join(dir).join(&src.id)));
        }
        Some(paths)
    }

    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let projects = self.root.join("projects");
        let mut out = Vec::new();
        let Ok(dirs) = fs::read_dir(&projects) else {
            return Ok(out);
        };
        for dir in dirs.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            let Ok(files) = fs::read_dir(&dir) else { continue };
            for path in files.flatten().map(|e| e.path()) {
                if path.extension().is_none_or(|x| x != "jsonl") {
                    continue;
                }
                let (Some(id), Some(main)) =
                    (path.file_stem().and_then(|s| s.to_str()), file_fingerprint(&path))
                else {
                    continue;
                };
                // Los subagentes escriben en archivos aparte: entran en la huella.
                let subs: Vec<String> =
                    subagent_files(&path).iter().filter_map(|p| file_fingerprint(p)).collect();
                let fingerprint = if subs.is_empty() {
                    main
                } else {
                    format!(
                        "{main}|{}|{}",
                        subs.len(),
                        subs.iter().max().cloned().unwrap_or_default()
                    )
                };
                out.push(SourceRef { id: id.to_string(), path, fingerprint });
            }
        }
        Ok(out)
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let mut acc = Acc {
            project_dir: src
                .path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ..Acc::default()
        };
        feed_file(&mut acc, &src.path, true)?;
        for sub in subagent_files(&src.path) {
            // Un subagente ilegible no invalida la sesión.
            let _ = feed_file(&mut acc, &sub, false);
        }
        Ok(acc.finish(&src.id, &src.path))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["claude".into()] }
    }

    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["claude".into(), "--resume".into(), session.id.clone()],
        }
    }

    fn activity(&self, source: &Path) -> Option<Activity> {
        session_activity(source, now_ms())
    }

    /// También los trabajos de fondo, que no se reconocen por su nombre:
    /// ahí corre la conversación cuando la terminal queda de vista.
    fn owns_process(&self, comm: &str, argv: &[String]) -> bool {
        self.matches_process(comm, argv) || titled_as(argv, self.binary())
    }

    /// Claude Code anota cada proceso suyo, también los de fondo, en
    /// `sessions/<pid>.json`.
    fn session_of_process(&self, pid: u32) -> Option<String> {
        let file = fs::read(self.root.join("sessions").join(format!("{pid}.json"))).ok()?;
        let file: PidFile = serde_json::from_slice(&file).ok()?;
        (file.pid == pid).then_some(file.session_id)
    }

    fn live(&self) -> Vec<LiveSession> {
        let mut out = Vec::new();
        let mut seen: HashSet<u32> = HashSet::new();
        let files = read_pid_files(&self.root.join("sessions"));
        // El archivo puede quedar de un arranque anterior con el pid ya
        // reutilizado por otro programa.
        let alive = |pid: u32| proc::info(pid).filter(|p| self.matches_process(&p.comm, &p.argv));
        let job_alive = |job: &PidFile| {
            proc::info(job.pid).is_some_and(|p| self.owns_process(&p.comm, &p.argv))
        };
        for file in &files {
            let Some(p) = alive(file.pid) else {
                continue;
            };
            seen.insert(p.pid);
            if file.kind.as_deref().is_some_and(|k| k != "interactive") {
                continue;
            }
            // Si la terminal es la vista de un trabajo de fondo que sigue
            // vivo, la sesión y el estado son los de ese trabajo; la ventana
            // y el proceso, los de la terminal.
            let told = parked_job(&files, file).filter(|job| job_alive(job)).unwrap_or(file);
            out.push(LiveSession {
                agent: ID.to_string(),
                session_id: Some(told.session_id.clone()),
                pid: p.pid,
                cwd: PathBuf::from(&file.cwd),
                status: normalize_status(told.status.as_deref()),
                window: window_of(&p),
            });
        }
        let has_files = self.root.join("sessions").is_dir();
        for p in proc::scan(&|comm, argv| self.matches_process(comm, argv)) {
            if seen.contains(&p.pid) {
                continue;
            }
            // Una terminal que muestra un trabajo de fondo (`claude attach`):
            // la sesión y el estado son los del trabajo; la ventana, la suya.
            let job = attached_job(&p.argv)
                .and_then(|job| job_file(&files, job))
                .filter(|job| job_alive(job));
            match job {
                // Dos terminales sobre el mismo trabajo cuentan una vez.
                Some(job)
                    if out.iter().any(|l| l.session_id.as_deref() == Some(&job.session_id)) => {}
                Some(job) => out.push(LiveSession {
                    agent: ID.to_string(),
                    session_id: Some(job.session_id.clone()),
                    pid: p.pid,
                    cwd: PathBuf::from(&job.cwd),
                    status: normalize_status(job.status.as_deref()),
                    window: window_of(&p),
                }),
                // Versiones que no escriben `sessions/`: procesos con terminal, sin id.
                None if !has_files => out.push(LiveSession::from_proc(ID, &p)),
                None => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;

    const CWD: &str = "/p/mi.proyecto";
    const DIR: &str = "-p-mi-proyecto";

    fn write_lines(path: &Path, lines: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn user(ts: &str, content: Value) -> Value {
        json!({"type": "user", "timestamp": ts, "cwd": CWD, "gitBranch": "main",
               "message": {"role": "user", "content": content}})
    }

    fn assistant(ts: &str, id: &str, model: &str, usage: [u64; 4]) -> Value {
        json!({"type": "assistant", "timestamp": ts, "cwd": CWD, "gitBranch": "feat/x",
               "message": {"id": id, "role": "assistant", "model": model,
                 "content": [{"type": "text", "text": "ok"}, {"type": "tool_use", "input": {"a": 1}}],
                 "usage": {"input_tokens": usage[0], "output_tokens": usage[1],
                           "cache_read_input_tokens": usage[2], "cache_creation_input_tokens": usage[3]}}})
    }

    #[test]
    fn a_session_owns_its_transcript_its_twin_folder_and_what_is_kept_under_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("projects").join("-work-app");
        fs::create_dir_all(project.join("abc").join("subagents")).unwrap();
        fs::write(project.join("abc.jsonl"), "{}").unwrap();
        fs::write(project.join("otra.jsonl"), "{}").unwrap();
        let adapter = ClaudeAdapter::with_root(root);
        let sources = adapter.list_sources().unwrap();
        let src = sources.iter().find(|s| s.id == "abc").unwrap();

        let owned = adapter.owned_paths(src).unwrap();
        assert_eq!(owned[0], project.join("abc.jsonl"), "la conversación va primero");
        assert!(owned.contains(&project.join("abc")));
        for name in SESSION_DIRS {
            assert!(owned.contains(&root.join(name).join("abc")), "{name}");
        }
        // Nada de otra sesión, ni una carpeta compartida entera.
        assert!(
            owned
                .iter()
                .all(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("abc")))
        );

        // Con un id que no es un nombre de una pieza no se arma ninguna ruta de fuera.
        let odd =
            SourceRef { id: "..".into(), path: project.join("abc.jsonl"), fingerprint: "x".into() };
        assert_eq!(adapter.owned_paths(&odd).unwrap().len(), 2);
    }

    #[test]
    fn limits_come_from_the_newest_sub_meter_reading() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_root(dir.path());
        assert_eq!(adapter.limits(), None, "sin el plugin no hay lectura");

        let store = dir.path().join(PLUGIN_STORE);
        fs::create_dir_all(&store).unwrap();
        let reading = |used: f64, at: i64| {
            json!({"limits": [
                {"kind": "seven_day", "percentUsed": 10, "resetsAt": "2026-12-16T07:00:00.000Z"},
                {"kind": "five_hour", "percentUsed": used, "resetsAt": "2026-12-10T04:50:00.000Z"},
                {"kind": "monthly", "percentUsed": 99},
                {"kind": "seven_day_overage_included", "percentUsed": 1},
                {"kind": "seven_day_fable", "percentUsed": 40},
                {"kind": "five_hour"}],
              "at": at})
            .to_string()
        };
        fs::write(store.join("sub-meter_better-claude-aaa.json"), reading(20.0, 1_000)).unwrap();
        fs::write(store.join("sub-meter_better-claude-bbb.json"), reading(58.5, 2_000)).unwrap();
        fs::write(store.join("otro-plugin.json"), reading(1.0, 9_000)).unwrap();
        fs::write(store.join("sub-meter_roto.json"), "{").unwrap();

        let limits = adapter.limits().unwrap();
        assert_eq!((limits.agent.as_str(), limits.at), ("claude", 2_000));
        // Ventanas conocidas, de la más corta a la más larga.
        assert_eq!(
            limits.windows,
            [
                LimitWindow::five_hours(58.5, parse_ts("2026-12-10T04:50:00.000Z")),
                LimitWindow::week(10.0, parse_ts("2026-12-16T07:00:00.000Z")),
                // La semana de un modelo, si alguien la deja anotada.
                LimitWindow::week(40.0, None).scoped("fable"),
            ]
        );
    }

    #[test]
    fn each_window_comes_from_whoever_read_it_last() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_root(dir.path());
        let store = dir.path().join(PLUGIN_STORE);
        fs::create_dir_all(&store).unwrap();
        let week = "2026-12-16T07:00:00.000Z";

        // El que guarda todas las ventanas: la del modelo se leyó antes que
        // las demás, cuando se usó ese modelo.
        let keeper = json!({"limits": [
            {"kind": "five_hour", "percentUsed": 30, "resetsAt": "2026-12-10T04:50:00.000Z", "at": 5_000},
            {"kind": "seven_day", "percentUsed": 21, "resetsAt": week, "at": 5_000},
            {"kind": "seven_day_fable", "percentUsed": 63.5, "resetsAt": week, "at": 3_000},
            {"kind": "seven_day_oauth_apps", "percentUsed": 2, "at": 3_000}],
          "kinds": {"five_hour": 5_000, "seven_day": 5_000, "seven_day_fable": 3_000},
          "at": 5_000});
        fs::write(store.join("limits-keeper_mando-abc.json"), keeper.to_string()).unwrap();
        assert_eq!(
            adapter.limits().map(|l| l.windows.iter().map(LimitWindow::label).collect::<Vec<_>>()),
            Some(vec!["5h".into(), "semana".into(), "sem fable".into(), "sem oauth apps".into()]),
            "alcanza con ese plugin solo"
        );

        // Sub Meter corre en todas las sesiones y leyó después las dos suyas.
        let meter = json!({"limits": [
            {"kind": "five_hour", "percentUsed": 44, "resetsAt": "2026-12-10T04:50:00.000Z"},
            {"kind": "seven_day", "percentUsed": 22, "resetsAt": week}],
          "at": 8_000});
        fs::write(store.join("sub-meter_better-claude-aaa.json"), meter.to_string()).unwrap();

        let limits = adapter.limits().unwrap();
        assert_eq!(limits.at, 8_000, "la hora es la de la lectura más nueva");
        assert_eq!(
            limits.windows,
            [
                LimitWindow::five_hours(44.0, parse_ts("2026-12-10T04:50:00.000Z")),
                LimitWindow::week(22.0, parse_ts(week)),
                // La que Sub Meter no guarda conserva su última cifra.
                LimitWindow::week(63.5, parse_ts(week)).scoped("fable"),
                LimitWindow::week(2.0, None).scoped("oauth apps"),
            ]
        );
    }

    #[test]
    fn a_late_copy_of_an_old_figure_does_not_lower_what_is_spent() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_root(dir.path());
        let store = dir.path().join(PLUGIN_STORE);
        fs::create_dir_all(&store).unwrap();
        let (five, week) = ("2026-12-10T04:50:00.000Z", "2026-12-16T07:00:00.000Z");

        // Pasó de verdad: una sesión guardó, medio segundo después que otra,
        // las cifras que tenía de antes. Misma ventana, menos gastado: es vieja.
        let meter = json!({"limits": [
            {"kind": "five_hour", "percentUsed": 89, "resetsAt": five},
            {"kind": "seven_day", "percentUsed": 22, "resetsAt": week}],
          "at": 1_796_875_414_043_i64});
        let late = json!({"limits": [
            {"kind": "five_hour", "percentUsed": 66, "resetsAt": five, "at": 1_796_875_414_646_i64},
            {"kind": "seven_day", "percentUsed": 18, "resetsAt": week, "at": 1_796_875_414_646_i64}],
          "at": 1_796_875_414_646_i64});
        fs::write(store.join("sub-meter_better-claude-aaa.json"), meter.to_string()).unwrap();
        fs::write(store.join("limits-keeper_mando-abc.json"), late.to_string()).unwrap();
        let limits = adapter.limits().unwrap();
        assert_eq!(
            limits.windows,
            [
                LimitWindow::five_hours(89.0, parse_ts(five)),
                LimitWindow::week(22.0, parse_ts(week)),
            ]
        );

        // Una ventana que se renueva más tarde es otra, la vigente: gana
        // aunque lleve menos gastado y se haya guardado antes.
        let renewed = json!({"limits": [
            {"kind": "five_hour", "percentUsed": 4, "resetsAt": "2026-12-10T09:50:00.000Z", "at": 5}],
          "at": 5});
        fs::write(store.join("limits-keeper_mando-def.json"), renewed.to_string()).unwrap();
        let limits = adapter.limits().unwrap();
        assert_eq!(
            limits.windows[0],
            LimitWindow::five_hours(4.0, parse_ts("2026-12-10T09:50:00.000Z"))
        );
        assert_eq!(limits.windows[1], LimitWindow::week(22.0, parse_ts(week)));
    }

    fn parse_one(root: &Path) -> Option<SessionMeta> {
        let adapter = ClaudeAdapter::with_root(root);
        let sources = adapter.list_sources().unwrap();
        assert_eq!(sources.len(), 1);
        adapter.parse(&sources[0]).unwrap()
    }

    #[test]
    fn encodes_launch_folder_like_claude_code() {
        assert_eq!(encode_cwd("/mnt/disco/proyectos/personal"), "-mnt-disco-proyectos-personal");
        assert_eq!(encode_cwd("/home/u/.cache/x_y"), "-home-u--cache-x-y");
    }

    #[test]
    fn parses_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("projects").join(DIR).join("abc.jsonl");
        write_lines(
            &file,
            &[
                json!({"type": "mode", "mode": "normal", "sessionId": "abc"}),
                user("2026-12-01T10:00:00Z", json!("<command-name>/clear</command-name>")),
                user("2026-12-01T10:00:05Z", json!("arregla el\nlogin")),
                assistant("2026-12-01T10:00:10Z", "m1", "claude-opus-5-5", [10, 5, 100, 20]),
                // La misma respuesta repetida con el uso final: cuenta una vez.
                assistant("2026-12-01T10:00:11Z", "m1", "claude-opus-5-5", [10, 50, 100, 20]),
                user("2026-12-01T10:00:12Z", json!([{"type": "tool_result", "content": "salida"}])),
                assistant("2026-12-01T10:00:20Z", "m2", "claude-opus-5-5", [1, 2, 3, 4]),
                assistant("2026-12-01T10:00:21Z", "m3", "<synthetic>", [9, 9, 9, 9]),
                user("2026-12-01T10:05:00Z", json!([{"type": "text", "text": "ahora los tests"}])),
                json!({"type": "ai-title", "aiTitle": "Arreglar login", "sessionId": "abc"}),
                json!({"type": "last-prompt", "lastPrompt": "ahora los tests", "sessionId": "abc"}),
                json!({"type": "api-request-blob", "sessionId": "abc", "message": {"role": "user"}}),
            ],
        );
        let s = parse_one(tmp.path()).unwrap();
        assert_eq!(s.agent, "claude");
        assert_eq!(s.id, "abc");
        assert_eq!(s.cwd, PathBuf::from(CWD));
        assert_eq!(s.title, "Arreglar login");
        assert_eq!(s.last_prompt.as_deref(), Some("ahora los tests"));
        // Gana la rama de la última línea que la trae.
        assert_eq!(s.branch.as_deref(), Some("main"));
        assert_eq!(s.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(s.messages, 2);
        assert_eq!(s.usage, Usage { input: 11, output: 52, cache_read: 103, cache_write: 24 });
        assert_eq!(s.started_at, parse_ts("2026-12-01T10:00:00Z").unwrap());
        assert_eq!(s.last_active, parse_ts("2026-12-01T10:05:00Z").unwrap());
        assert_eq!(s.cost_usd, None);
        assert_eq!(s.buckets.len(), 1);

        let adapter = ClaudeAdapter::with_root(tmp.path());
        let cmd = adapter.resume_command(&s);
        assert_eq!(cmd.cwd, PathBuf::from(CWD));
        assert_eq!(cmd.argv, ["claude", "--resume", "abc"]);
    }

    #[test]
    fn title_falls_back_to_first_prompt_and_custom_title_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("projects").join(DIR).join("s.jsonl");
        let mut lines = vec![user("2026-12-01T10:00:00Z", json!("primera pregunta"))];
        write_lines(&file, &lines);
        assert_eq!(parse_one(tmp.path()).unwrap().title, "primera pregunta");

        lines.push(json!({"type": "ai-title", "aiTitle": "Título IA"}));
        lines.push(json!({"type": "custom-title", "customTitle": "Mi nombre"}));
        write_lines(&file, &lines);
        assert_eq!(parse_one(tmp.path()).unwrap().title, "Mi nombre");
    }

    #[test]
    fn cost_sums_segments_across_resets_and_is_prorated() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("projects").join(DIR).join("s.jsonl");
        let cost = |c: f64| json!({"type": "cost-state", "totalCostUSD": c});
        write_lines(
            &file,
            &[
                user("2026-12-01T10:00:00Z", json!("hola")),
                assistant("2026-12-01T12:00:00Z", "m1", "x", [0, 100, 0, 0]),
                cost(2.0),
                cost(5.0),
                // Reinicio del contador: el tramo anterior valía 5.
                cost(1.0),
                assistant("2026-12-03T12:00:00Z", "m2", "x", [0, 300, 0, 0]),
                cost(3.0),
            ],
        );
        let s = parse_one(tmp.path()).unwrap();
        assert_eq!(s.cost_usd, Some(8.0));
        assert!(!s.cost_partial);
        assert_eq!(s.buckets.len(), 2);
        assert_eq!(s.buckets[0].cost_usd, Some(2.0));
        assert_eq!(s.buckets[1].cost_usd, Some(6.0));

        // Actividad posterior al último costo anotado: el costo queda corto.
        let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, "{}", assistant("2026-12-03T13:00:00Z", "m3", "x", [0, 10, 0, 0])).unwrap();
        let s = parse_one(tmp.path()).unwrap();
        assert_eq!(s.cost_usd, Some(8.0));
        assert!(s.cost_partial);
    }

    #[test]
    fn subagent_usage_counts_and_changes_the_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("projects").join(DIR);
        write_lines(
            &dir.join("s.jsonl"),
            &[
                user("2026-12-01T10:00:00Z", json!("hola")),
                assistant("2026-12-01T10:00:10Z", "m1", "x", [1, 1, 1, 1]),
            ],
        );
        let adapter = ClaudeAdapter::with_root(tmp.path());
        let before = adapter.list_sources().unwrap()[0].fingerprint.clone();

        let mut sub = assistant("2026-12-01T10:00:15Z", "sub1", "y", [10, 10, 10, 10]);
        sub["isSidechain"] = json!(true);
        write_lines(&dir.join("s").join("subagents").join("agent-a1.jsonl"), &[sub]);

        let src = adapter.list_sources().unwrap().remove(0);
        assert_ne!(src.fingerprint, before);
        let s = adapter.parse(&src).unwrap().unwrap();
        assert_eq!(s.usage.total(), 44);
        assert_eq!(s.buckets.len(), 2);
        assert_eq!(s.messages, 1);
    }

    #[test]
    fn prefers_the_launch_folder_when_the_session_moved() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("projects").join(DIR).join("s.jsonl");
        let mut moved = user("2026-12-01T10:00:00Z", json!("hola"));
        moved["cwd"] = json!("/p/mi.proyecto/.worktrees/x");
        write_lines(&file, &[moved, user("2026-12-01T10:01:00Z", json!("sigo"))]);
        assert_eq!(parse_one(tmp.path()).unwrap().cwd, PathBuf::from(CWD));
    }

    #[test]
    fn files_without_a_conversation_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("projects").join(DIR).join("s.jsonl");
        write_lines(
            &file,
            &[
                json!({"type": "mode", "mode": "normal"}),
                json!({"type": "ai-title", "aiTitle": "x"}),
            ],
        );
        assert!(parse_one(tmp.path()).is_none());

        // Línea final a medio escribir: se ignora, el resto vale.
        let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, "{}", user("2026-12-01T10:00:00Z", json!("hola"))).unwrap();
        write!(f, "{{\"type\":\"assistant\",\"mess").unwrap();
        assert_eq!(parse_one(tmp.path()).unwrap().messages, 1);
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_root(tmp.path().join("no-existe"));
        assert!(adapter.list_sources().unwrap().is_empty());
        assert!(read_pid_files(&tmp.path().join("sessions")).is_empty());
    }

    fn tool_use(id: &str, name: &str, input: Value) -> String {
        json!({"type": "assistant", "timestamp": "2026-05-27T15:00:00.000Z",
               "message": {"role": "assistant", "content": [
                   {"type": "tool_use", "id": id, "name": name, "input": input}]}})
        .to_string()
    }

    fn tool_result(id: &str) -> String {
        json!({"type": "user", "toolUseResult": "salida larga",
               "message": {"role": "user", "content": [
                   {"type": "tool_result", "tool_use_id": id, "content": "salida"}]}})
        .to_string()
    }

    fn whats(calls: &[ToolCall]) -> Vec<(ToolKind, &str)> {
        calls.iter().map(|c| (c.kind, c.what.as_str())).collect()
    }

    #[test]
    fn the_tool_in_flight_is_the_one_without_a_result() {
        let lines = [
            json!({"type": "user", "message": {"role": "user", "content": "despliega"}})
                .to_string(),
            tool_use("t1", "Bash", json!({"command": "gh pr list", "description": "Lista PRs"})),
            tool_result("t1"),
            tool_use("t2", "Read", json!({"file_path": "/repo/src/main.rs"})),
            tool_use(
                "t3",
                "Bash",
                json!({"command": "cd web && npx vercel deploy --prod --token abc",
                       "description": "Despliega a producción"}),
            ),
            tool_result("t2"),
            // Copias que Claude Code guarda de sus peticiones: no cuentan.
            json!({"type": "api-request-blob", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t3"}]}})
            .to_string(),
        ];
        let (tracker, events) = track(&lines.join("\n"), false);
        assert_eq!(events, 6);
        let activity = tracker.into_activity();
        assert_eq!(whats(&activity.running), [(ToolKind::Shell, "vercel deploy")]);
        assert_eq!(activity.running[0].note.as_deref(), Some("Despliega a producción"));
        assert_eq!(activity.running[0].since, parse_ts("2026-05-27T15:00:00.000Z").unwrap());
        assert_eq!(activity.recent, ["vercel", "gh"]);
    }

    #[test]
    fn a_new_prompt_or_an_interruption_closes_what_was_open() {
        let open = tool_use("t1", "Bash", json!({"command": "gcloud run deploy api"}));
        let running = |next: Value| {
            let text = format!("{open}\n{next}");
            track(&text, false).0.into_activity().running.len()
        };
        let user = |content: Value| json!({"type": "user", "message": {"content": content}});
        assert_eq!(running(user(json!("otra cosa"))), 0);
        assert_eq!(
            running(user(json!([{"type": "text", "text": "[Request interrupted by user]"}]))),
            0
        );
        // Lo que inserta la herramienta a mitad de turno no lo cierra.
        let mut meta = user(json!("contenido de una skill"));
        meta["isMeta"] = json!(true);
        assert_eq!(running(meta), 1);
        // Ni lo que pasa dentro de un subagente.
        let mut side = user(json!("encargo"));
        side["isSidechain"] = json!(true);
        assert_eq!(running(side), 1);
    }

    #[test]
    fn each_kind_of_tool_gets_its_own_label() {
        let call = |name: &str, input: Value| {
            let c = tool_call(name, Some(&input), 0);
            (c.kind, c.what)
        };
        let is = |kind: ToolKind, what: &str| (kind, what.to_string());
        assert_eq!(call("Read", json!({"file_path": "/a/b/c.rs"})), is(ToolKind::Read, "c.rs"));
        assert_eq!(call("Edit", json!({"file_path": "/a/b/c.rs"})), is(ToolKind::Edit, "c.rs"));
        assert_eq!(call("Write", json!({"file_path": "x.md"})), is(ToolKind::Write, "x.md"));
        assert_eq!(call("Grep", json!({"pattern": "fn main"})), is(ToolKind::Search, "fn main"));
        assert_eq!(
            call("WebFetch", json!({"url": "https://u:clave@vercel.com/docs/cli?x=1"})),
            is(ToolKind::Web, "vercel.com")
        );
        assert_eq!(
            call("Agent", json!({"subagent_type": "Explore"})),
            is(ToolKind::Agent, "Explore")
        );
        assert_eq!(call("AskUserQuestion", json!({})), is(ToolKind::Ask, ""));
        assert_eq!(
            call("mcp__hub-ti-remoto__crear_tarea", json!({})),
            is(ToolKind::Mcp, "hub-ti-remoto · crear_tarea")
        );
        assert_eq!(call("TodoWrite", json!({})), is(ToolKind::Other, "TodoWrite"));
        // Un campo con otro tipo no tumba la lectura.
        assert_eq!(call("Bash", json!({"command": ["ls"]})), is(ToolKind::Shell, "terminal"));
    }

    /// Una sesión con su carpeta de subagentes; devuelve el transcrito.
    fn session_with_subagents(root: &Path, agents: &[(&str, Value, &[String])]) -> PathBuf {
        let session = root.join("projects/-p/ses.jsonl");
        let dir = root.join("projects/-p/ses/subagents");
        fs::create_dir_all(&dir).unwrap();
        for (id, meta, lines) in agents {
            fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
            fs::write(dir.join(format!("agent-{id}.jsonl")), lines.join("\n")).unwrap();
        }
        session
    }

    fn side(mut line: Value) -> String {
        line["isSidechain"] = json!(true);
        line.to_string()
    }

    #[test]
    fn subagents_show_while_they_are_not_marked_finished() {
        let dir = tempfile::tempdir().unwrap();
        let busy = [side(
            serde_json::from_str(&tool_use("s1", "Bash", json!({"command": "cargo test"})))
                .unwrap(),
        )];
        let quiet = [side(json!({"type": "user", "message": {"content": "encargo"}}))];
        let session = session_with_subagents(
            dir.path(),
            &[
                (
                    "aaa",
                    json!({"agentType": "coder", "description": "Arregla el login",
                               "toolUseId": "t9", "spawnDepth": 1}),
                    &busy,
                ),
                (
                    "bbb",
                    json!({"agentType": "Explore", "description": "Busca usos",
                               "toolUseId": "t8", "spawnDepth": 2, "finished": true}),
                    &quiet,
                ),
                (
                    "ccc",
                    json!({"agentType": "Explore", "description": "Lee la doc",
                               "toolUseId": "t7", "spawnDepth": 1}),
                    &quiet,
                ),
            ],
        );
        fs::write(&session, tool_use("t9", "Agent", json!({"subagent_type": "coder"}))).unwrap();
        let now = now_ms();
        let activity = session_activity(&session, now).unwrap();
        let seen: Vec<(&str, &str, &str)> = activity
            .agents
            .iter()
            .map(|a| (a.id.as_str(), a.role.as_str(), a.title.as_str()))
            .collect();
        assert!(seen.contains(&("aaa", "coder", "Arregla el login")), "{seen:?}");
        assert!(seen.contains(&("ccc", "Explore", "Lee la doc")), "{seen:?}");
        assert_eq!(seen.len(), 2, "el terminado no sale: {seen:?}");
        let coder = activity.agents.iter().find(|a| a.id == "aaa").unwrap();
        assert_eq!(whats(&coder.running), [(ToolKind::Shell, "cargo test")]);
        // La sesión está esperando a uno de ellos.
        assert_eq!(whats(&activity.running), [(ToolKind::Agent, "coder")]);

        // Pasado el rato: sigue el que espera la sesión y el que tiene un
        // comando en marcha; el que solo estaba callado ya no.
        let later = session_activity(&session, now + SUBAGENT_FRESH_MS + 60_000).unwrap();
        let ids: Vec<&str> = later.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["aaa"]);
        // Y mucho después ninguno: son restos de una sesión que se cortó.
        let stale = session_activity(&session, now + SUBAGENT_BUSY_MS + 60_000).unwrap();
        assert!(stale.agents.is_empty());
    }

    /// Lee los transcritos reales más recientes e imprime las etiquetas que
    /// salen de ellos, para revisarlas a ojo. No toca nada.
    #[test]
    #[ignore]
    fn real_activity() {
        let adapter = ClaudeAdapter::new();
        let mut sources = adapter.list_sources().unwrap();
        sources.sort_by_key(|s| std::cmp::Reverse(mtime_ms(&s.path)));
        let mut labels: HashMap<String, usize> = HashMap::new();
        let mut kinds: HashMap<String, usize> = HashMap::new();
        let started = std::time::Instant::now();
        let mut read = 0;
        for source in sources.iter().take(40) {
            let Some(activity) = adapter.activity(&source.path) else { continue };
            read += 1;
            if !activity.running.is_empty() || !activity.agents.is_empty() {
                println!(
                    "abierto en {}…: {:?} · subagentes {:?}",
                    &source.id[..8.min(source.id.len())],
                    whats(&activity.running),
                    activity
                        .agents
                        .iter()
                        .map(|a| (&a.role, &a.title, whats(&a.running)))
                        .collect::<Vec<_>>()
                );
            }
            let Ok(text) = fs::read_to_string(&source.path) else { continue };
            for raw in text.lines().filter(|l| l.contains("\"tool_use\"")) {
                let Ok(line) = serde_json::from_str::<TailLine>(raw) else { continue };
                if line.kind.as_deref() != Some("assistant") {
                    continue;
                }
                for block in line.message.map(|m| m.content.blocks).unwrap_or_default() {
                    if let Some(name) = &block.name {
                        let call = tool_call(name, block.input.as_ref(), 0);
                        *kinds.entry(format!("{:?}", call.kind)).or_default() += 1;
                        if call.kind == ToolKind::Shell {
                            // Con `MANDO_LABEL=K` muestra de qué comando sale
                            // una etiqueta que no se entiende.
                            let odd = std::env::var("MANDO_LABEL").ok();
                            if odd.is_some_and(|odd| call.what.split(' ').next() == Some(&odd)) {
                                let command = block
                                    .input
                                    .as_ref()
                                    .and_then(|i| i.get("command"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                println!("«{}» ← {:?}", call.what, truncate(command, 260));
                            }
                            *labels.entry(call.what).or_default() += 1;
                        }
                    }
                }
            }
        }
        println!("{read} sesiones en {:?} (solo el final de cada una)", started.elapsed());
        let mut kinds: Vec<_> = kinds.into_iter().collect();
        kinds.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        println!("tipos: {kinds:?}");
        let mut labels: Vec<_> = labels.into_iter().collect();
        labels.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        for (label, n) in labels.iter().take(70) {
            println!("{n:5}  {label}");
        }
        println!("… {} etiquetas distintas", labels.len());
    }

    #[test]
    fn reads_pid_files_and_normalizes_status() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("42.json"),
            json!({"pid": 42, "sessionId": "abc", "cwd": "/p", "kind": "interactive", "status": "busy", "extra": 1})
                .to_string(),
        )
        .unwrap();
        fs::write(dir.join("42.abc.key"), "no es json").unwrap();
        fs::write(dir.join("7.json"), "{roto").unwrap();
        let files = read_pid_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].pid, files[0].session_id.as_str()), (42, "abc"));
        assert_eq!(normalize_status(Some("busy")), STATUS_BUSY);
        assert_eq!(normalize_status(Some("shell")), "shell");
        assert_eq!(normalize_status(None), STATUS_UNKNOWN);
    }

    #[test]
    fn a_terminal_that_shows_a_background_job_takes_its_session_and_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let write = |pid: u32, value: serde_json::Value| {
            fs::write(dir.join(format!("{pid}.json")), value.to_string()).unwrap();
        };
        // La terminal: su archivo quedó como estaba al pasar a fondo.
        write(
            10,
            json!({"pid": 10, "sessionId": "vieja", "cwd": "/p", "kind": "interactive",
                   "status": "idle", "parkedJobId": "j1", "bridgeSessionId": null}),
        );
        // El trabajo de fondo que muestra, y otro que no es el suyo.
        write(
            20,
            json!({"pid": 20, "sessionId": "actual", "cwd": "/p", "kind": "bg",
                   "status": "busy", "jobId": "j1"}),
        );
        write(
            30,
            json!({"pid": 30, "sessionId": "otra", "cwd": "/q", "kind": "bg",
                   "status": "idle", "jobId": "j2"}),
        );
        // Una terminal corriente, sin trabajo de fondo.
        write(
            40,
            json!({"pid": 40, "sessionId": "sola", "cwd": "/p", "kind": "interactive",
                   "status": "waiting"}),
        );
        let files = read_pid_files(&dir);
        let of = |pid: u32| files.iter().find(|f| f.pid == pid).unwrap();
        let job = parked_job(&files, of(10)).expect("la terminal muestra un trabajo");
        assert_eq!(
            (job.pid, job.session_id.as_str(), job.status.as_deref()),
            (20, "actual", Some("busy"))
        );
        assert!(parked_job(&files, of(40)).is_none());
        // Un trabajo no se busca a sí mismo, y uno que ya no está no se inventa.
        assert!(parked_job(&files, of(20)).is_none());
        let gone: Vec<PidFile> = files.into_iter().filter(|f| f.pid != 20).collect();
        let terminal = gone.iter().find(|f| f.pid == 10).unwrap();
        assert!(parked_job(&gone, terminal).is_none());
    }

    #[test]
    fn a_terminal_attached_to_a_background_job_names_it() {
        let argv = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let attach = argv(&["/home/u/.local/bin/claude", "attach", "j1"]);
        assert_eq!(attached_job(&attach), Some("j1"));
        // Solo como subcomando: ni una opción, ni la palabra dentro de otro argumento.
        assert_eq!(attached_job(&argv(&["claude", "attach"])), None);
        assert_eq!(attached_job(&argv(&["claude", "attach", "--help"])), None);
        assert_eq!(attached_job(&argv(&["claude", "--resume", "attach", "j1"])), None);
        assert_eq!(attached_job(&argv(&["claude", "-p", "attach j1"])), None);

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        for (pid, session, job) in [(20, "actual", "j1"), (30, "otra", "j2")] {
            let file = json!({"pid": pid, "sessionId": session, "cwd": "/p", "kind": "bg",
                              "status": "busy", "jobId": job});
            fs::write(dir.join(format!("{pid}.json")), file.to_string()).unwrap();
        }
        let files = read_pid_files(&dir);
        let job = attached_job(&attach).and_then(|job| job_file(&files, job)).unwrap();
        assert_eq!((job.pid, job.session_id.as_str()), (20, "actual"));
        assert!(job_file(&files, "no-esta").is_none());
    }

    #[test]
    fn a_background_job_is_known_by_its_retitled_command_line() {
        let argv = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        // Así queda un trabajo de fondo: un solo argumento con todo dentro.
        let job = argv(&["claude bg-spare --bg-spare /tmp/cc-daemon-1000/x/spare/y.claim.sock"]);
        assert!(titled_as(&job, "claude"));
        assert!(titled_as(&argv(&["/home/u/.local/bin/claude daemon run"]), "claude"));
        assert!(titled_as(&argv(&["claude", "--resume", "abc"]), "claude"));
        assert!(titled_as(&argv(&[r"C:\Users\u\.local\bin\claude.exe"]), "claude"));
        // Instalado con npm en Windows no hay un `claude` que correr: es
        // node con el guion del paquete.
        let npm = r"C:\Users\u\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js";
        let adapter = ClaudeAdapter::new();
        assert!(
            adapter.matches_process("node", &argv(&[r"C:\nodejs\node.exe", npm, "--resume", "x"]))
        );
        assert!(adapter.matches_process("claude", &argv(&["claude.exe"])));
        // Otro programa que solo nombra a claude más adelante no lo es.
        assert!(!titled_as(&argv(&["vim /p/claude"]), "claude"));
        assert!(!titled_as(&argv(&["claude-otro bg"]), "claude"));
        assert!(!titled_as(&[], "claude"));
        assert!(adapter.owns_process("2.1.341", &job));
        // Pero no cuenta como una sesión con terminal propia.
        assert!(!adapter.matches_process("2.1.341", &job));
    }

    /// Las sesiones abiertas de verdad en esta máquina. Solo imprime.
    /// `cargo test -p mando-adapters -- --ignored --nocapture real_live`
    #[test]
    #[ignore]
    fn real_live() {
        let adapter = ClaudeAdapter::new();
        let files = read_pid_files(&adapter.root.join("sessions"));
        for f in &files {
            let job = parked_job(&files, f).map(|j| j.pid);
            let info = proc::info(f.pid);
            let matched = info.as_ref().map(|p| adapter.matches_process(&p.comm, &p.argv));
            println!(
                "archivo pid {} tipo {:?} trabajo {:?} vista de {:?} → proceso {:?}, es claude {:?}",
                f.pid,
                f.kind,
                f.job_id,
                job,
                info.as_ref().map(|p| p.comm.clone()),
                matched
            );
        }
        for l in adapter.live() {
            let id: String = l.session_id.unwrap_or_default().chars().take(8).collect();
            println!("abierta {id} pid {} estado {}", l.pid, l.status);
        }
    }

    /// Lee el almacén real de esta máquina. Solo imprime conteos.
    /// `cargo test -p mando-adapters --features claude -- --ignored --nocapture real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = ClaudeAdapter::new();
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
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} tokens={tokens} costo={cost:.0} listar={listed:?} total={:?} vivas={}",
            sources.len(),
            started.elapsed(),
            adapter.live().len()
        );
        assert_eq!(failed, 0);
    }
}
