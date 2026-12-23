//! Gemini CLI.
//!
//! En disco, bajo `~/.gemini` (o `$GEMINI_CLI_HOME/.gemini`):
//! - `tmp/<proyecto>/chats/session-<fecha>-<id8>.json[l]`: una sesión por
//!   archivo. `<id8>` son los 8 primeros caracteres del `sessionId`. Lo normal
//!   en esta versión es un JSON con `{sessionId, projectHash, startTime,
//!   lastUpdated, kind, messages: [...]}`; las versiones nuevas escriben JSONL:
//!   una línea de metadatos, una línea por mensaje (un mismo `id` repetido
//!   reemplaza al anterior), `{"$set": {...}}` para actualizar metadatos y
//!   `{"$rewindTo": id}` para deshacer mensajes. Se leen los dos.
//! - `kind: "subagent"`: transcritos de subagentes, con el mismo `sessionId`
//!   que la sesión principal y archivo propio. Su uso cuenta para la sesión.
//! - `tmp/<proyecto>/.project_root`: la ruta real del proyecto. `<proyecto>`
//!   es un nombre corto que asigna `projects.json` (`{"projects": {ruta:
//!   nombre}}`); en versiones antiguas era el sha256 de la ruta, que no se
//!   puede invertir sin ese mapeo.

use crate::common::{Buckets, Clipped, file_fingerprint, mtime_ms, title_from_prompt};
use anyhow::Result;
use mando_core::adapter::{AgentAdapter, AgentCommand, SourceRef};
use mando_core::model::{SessionMeta, Usage};
use mando_core::util::{home, parse_ts};
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const ID: &str = "gemini";

/// Largo del identificador corto en el nombre de archivo.
const SHORT_ID: usize = 8;

pub struct GeminiAdapter {
    root: PathBuf,
}

impl GeminiAdapter {
    pub fn new() -> Self {
        // El CLI sustituye `$HOME` por `$GEMINI_CLI_HOME` y cuelga de ahí `.gemini`.
        let base = std::env::var_os("GEMINI_CLI_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(home);
        Self::with_root(base.join(".gemini"))
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        GeminiAdapter { root: root.into() }
    }
}

impl Default for GeminiAdapter {
    fn default() -> Self {
        Self::new()
    }
}

// ---- formato ----------------------------------------------------------------

/// Registro de cualquier forma: el archivo JSON completo, una línea de
/// metadatos, un mensaje, un `$set` o un `$rewindTo`. Todo es opcional.
#[derive(Deserialize, Default)]
struct Rec {
    // Mensaje.
    id: Option<String>,
    #[serde(rename = "type")]
    msg_type: Option<String>,
    timestamp: Option<String>,
    #[serde(default)]
    content: Content,
    tokens: Option<Tokens>,
    model: Option<String>,
    // Metadatos de la sesión.
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "startTime")]
    start_time: Option<String>,
    #[serde(rename = "lastUpdated")]
    last_updated: Option<String>,
    kind: Option<String>,
    summary: Option<Clipped>,
    messages: Option<Vec<Rec>>,
    // Operaciones del formato JSONL.
    #[serde(rename = "$set")]
    set: Option<Box<Rec>>,
    #[serde(rename = "$rewindTo")]
    rewind_to: Option<String>,
}

/// Tokens de una respuesta, tal como los guarda el CLI a partir de los
/// `usageMetadata` de la API.
#[derive(Deserialize)]
struct Tokens {
    /// `promptTokenCount`: la entrada completa, caché incluida.
    input: Option<u64>,
    /// `candidatesTokenCount`.
    output: Option<u64>,
    /// `cachedContentTokenCount`: parte de `input` servida desde caché.
    cached: Option<u64>,
    /// `thoughtsTokenCount`: razonamiento, que se factura como salida.
    thoughts: Option<u64>,
    /// `toolUsePromptTokenCount`: entrada que aportan herramientas internas.
    tool: Option<u64>,
}

impl Tokens {
    /// `Usage` no tiene campo de razonamiento: los tokens de razonamiento se
    /// suman a la salida y los de herramientas a la entrada. La caché se resta
    /// de la entrada porque `promptTokenCount` ya la incluye (así el total
    /// coincide con el `total` que guarda el CLI). No hay escritura de caché.
    fn usage(&self) -> Usage {
        let cached = self.cached.unwrap_or(0);
        Usage {
            input: self.input.unwrap_or(0).saturating_sub(cached) + self.tool.unwrap_or(0),
            output: self.output.unwrap_or(0) + self.thoughts.unwrap_or(0),
            cache_read: cached,
            cache_write: 0,
        }
    }
}

/// Del contenido de un mensaje solo interesa el comienzo del texto: puede ser
/// una cadena o una lista de partes `{text}`. Se lee sin materializar el resto.
#[derive(Default)]
struct Content(String);

const CLIP_CHARS: usize = 400;

/// Parte de un contenido: de un objeto solo se toma `text`.
struct Part(String);

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct PartVisitor;
        impl<'de> Visitor<'de> for PartVisitor {
            type Value = Part;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("texto u objeto con texto")
            }
            fn visit_str<E>(self, v: &str) -> Result<Part, E> {
                Ok(Part(v.chars().take(CLIP_CHARS).collect()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Part, A::Error> {
                let mut text = String::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "text" {
                        if let Some(c) = map.next_value::<Option<Clipped>>()? {
                            text = c.0;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(Part(text))
            }
            fn visit_unit<E>(self) -> Result<Part, E> {
                Ok(Part(String::new()))
            }
        }
        d.deserialize_any(PartVisitor)
    }
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ContentVisitor;
        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("texto o lista de partes")
            }
            fn visit_str<E>(self, v: &str) -> Result<Content, E> {
                Ok(Content(v.chars().take(CLIP_CHARS).collect()))
            }
            fn visit_unit<E>(self) -> Result<Content, E> {
                Ok(Content::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut text = String::new();
                while let Some(part) = seq.next_element::<Part>()? {
                    if text.chars().count() < CLIP_CHARS {
                        text.push_str(&part.0);
                    }
                }
                Ok(Content(text.chars().take(CLIP_CHARS).collect()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::default())
            }
        }
        d.deserialize_any(ContentVisitor)
    }
}

/// Mensaje de la persona, sin los que el CLI no considera conversación
/// (vacíos, comandos `/…`, atajos `?…` y contexto inyectado).
fn human_prompt(text: &str) -> Option<&str> {
    let text = text.trim();
    let ignored = text.is_empty()
        || text.starts_with('/')
        || text.starts_with('?')
        || text.starts_with("<session_context>")
        || text.starts_with("<hook_context>");
    (!ignored).then_some(text)
}

// ---- acumulador -------------------------------------------------------------

/// Lo que se conserva de un mensaje: el texto ya no hace falta.
struct Msg {
    id: Option<String>,
    ts: Option<i64>,
    prompt: Option<String>,
    usage: Option<(String, Usage)>,
}

#[derive(Default)]
struct Parsed {
    session_id: Option<String>,
    kind: Option<String>,
    start: Option<i64>,
    last: Option<i64>,
    summary: Option<String>,
    msgs: Vec<Msg>,
}

impl Parsed {
    fn feed(&mut self, mut rec: Rec) {
        let set = rec.set.take();
        if let Some(id) = &rec.rewind_to {
            // Deshace desde ese mensaje; si no existe, el historial entero.
            match self.msgs.iter().position(|m| m.id.as_deref() == Some(id)) {
                Some(i) => self.msgs.truncate(i),
                None => self.msgs.clear(),
            }
        } else if rec.msg_type.is_some() {
            self.push(rec);
        } else {
            self.meta(&rec);
            for m in rec.messages.into_iter().flatten() {
                self.push(m);
            }
        }
        if let Some(set) = set {
            self.meta(&set);
            if let Some(all) = set.messages {
                self.msgs.clear();
                for m in all {
                    self.push(m);
                }
            }
        }
    }

    fn meta(&mut self, rec: &Rec) {
        if rec.session_id.is_some() {
            self.session_id = rec.session_id.clone();
        }
        if rec.kind.is_some() {
            self.kind = rec.kind.clone();
        }
        if let Some(ts) = rec.start_time.as_deref().and_then(parse_ts) {
            self.start = Some(ts);
        }
        if let Some(ts) = rec.last_updated.as_deref().and_then(parse_ts) {
            self.last = Some(ts);
        }
        if let Some(s) = rec.summary.as_ref().filter(|s| !s.0.trim().is_empty()) {
            self.summary = Some(s.0.clone());
        }
    }

    fn push(&mut self, rec: Rec) {
        let (prompt, usage) = match rec.msg_type.as_deref() {
            Some("user") => (human_prompt(&rec.content.0).map(str::to_string), None),
            Some("gemini") => {
                let model = rec.model.clone().unwrap_or_else(|| "desconocido".to_string());
                (None, rec.tokens.as_ref().map(|t| (model, t.usage())))
            }
            // `info`, `error`, `warning`: avisos del propio CLI.
            _ => return,
        };
        let msg =
            Msg { ts: rec.timestamp.as_deref().and_then(parse_ts), id: rec.id, prompt, usage };
        // Un mensaje se reescribe con el mismo id (por ejemplo al añadirle los
        // tokens): vale el último.
        let existing = msg
            .id
            .as_deref()
            .and_then(|id| self.msgs.iter().rposition(|m| m.id.as_deref() == Some(id)));
        match existing {
            Some(i) => self.msgs[i] = msg,
            None => self.msgs.push(msg),
        }
    }
}

fn parse_file(path: &Path) -> Option<Parsed> {
    let bytes = fs::read(path).ok()?;
    let mut parsed = Parsed::default();
    let whole = if path.extension().is_some_and(|x| x == "jsonl") {
        None
    } else {
        serde_json::from_slice::<Rec>(&bytes).ok()
    };
    match whole {
        Some(rec) => parsed.feed(rec),
        None => {
            // Una línea ilegible (por ejemplo la última, a medio escribir) se salta.
            for line in bytes.split(|&b| b == b'\n') {
                if let Ok(rec) = serde_json::from_slice::<Rec>(line) {
                    parsed.feed(rec);
                }
            }
        }
    }
    parsed.session_id.is_some().then_some(parsed)
}

// ---- carpetas y proyectos ---------------------------------------------------

/// `session-<fecha>-<id8>.json[l]` → `<id8>`.
fn short_id(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_prefix("session-")?;
    let stem = stem.strip_suffix(".jsonl").or_else(|| stem.strip_suffix(".json"))?;
    let (_, id) = stem.rsplit_once('-')?;
    (id.len() == SHORT_ID && id.chars().all(|c| c.is_ascii_alphanumeric())).then_some(id)
}

/// Archivos de sesión de una carpeta `chats`, agrupados por id corto.
fn session_groups(chats: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(chats) else {
        return groups;
    };
    for path in entries.flatten().map(|e| e.path()) {
        let Some(short) = path.file_name().and_then(|n| n.to_str()).and_then(short_id) else {
            continue;
        };
        groups.entry(short.to_string()).or_default().push(path);
    }
    groups.values_mut().for_each(|files| files.sort());
    groups
}

#[derive(Deserialize)]
struct Registry {
    #[serde(default)]
    projects: HashMap<String, String>,
}

/// Ruta real del proyecto de una carpeta `tmp/<proyecto>`: `.project_root` si
/// existe, y si no el inverso de `projects.json` (ruta → nombre).
fn project_cwd(root: &Path, project_dir: &Path) -> Option<PathBuf> {
    if let Ok(text) = fs::read_to_string(project_dir.join(".project_root")) {
        let text = text.trim();
        if !text.is_empty() {
            return Some(PathBuf::from(text));
        }
    }
    let name = project_dir.file_name()?.to_str()?;
    let registry: Registry =
        serde_json::from_slice(&fs::read(root.join("projects.json")).ok()?).ok()?;
    registry.projects.into_iter().find(|(_, n)| n == name).map(|(path, _)| PathBuf::from(path))
}

// ---- contrato ---------------------------------------------------------------

impl AgentAdapter for GeminiAdapter {
    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "Gemini CLI"
    }

    fn binary(&self) -> &'static str {
        "gemini"
    }

    fn packages(&self) -> &'static [&'static str] {
        &["gemini-cli"]
    }

    /// Todos los archivos del grupo: la conversación y sus subagentes.
    fn owned_paths(&self, src: &SourceRef) -> Option<Vec<PathBuf>> {
        let (_, short) = src.id.rsplit_once('/')?;
        session_groups(src.path.parent()?).remove(short)
    }

    /// Una fuente por sesión: su `id` es `<carpeta>/<id8>`, el archivo es el
    /// primero del grupo y la huella cubre todos (los de subagentes incluidos).
    fn list_sources(&self) -> Result<Vec<SourceRef>> {
        let mut out = Vec::new();
        let Ok(projects) = fs::read_dir(self.root.join("tmp")) else {
            return Ok(out);
        };
        for dir in projects.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else { continue };
            for (short, files) in session_groups(&dir.join("chats")) {
                let prints: Vec<String> =
                    files.iter().filter_map(|p| file_fingerprint(p)).collect();
                if prints.is_empty() {
                    continue;
                }
                out.push(SourceRef {
                    id: format!("{name}/{short}"),
                    path: files[0].clone(),
                    fingerprint: prints.join("|"),
                });
            }
        }
        Ok(out)
    }

    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>> {
        let Some(chats) = src.path.parent() else { return Ok(None) };
        let Some(project_dir) = chats.parent() else { return Ok(None) };
        // Sin carpeta no hay dónde reanudarla.
        let Some(cwd) = project_cwd(&self.root, project_dir) else { return Ok(None) };
        let Some(short) = src.path.file_name().and_then(|n| n.to_str()).and_then(short_id) else {
            return Ok(None);
        };
        let files = session_groups(chats).remove(short).unwrap_or_default();
        let (mut mains, mut subs) = (Vec::new(), Vec::new());
        for parsed in files.iter().filter_map(|p| parse_file(p)) {
            if parsed.kind.as_deref() == Some("subagent") {
                subs.push(parsed);
            } else {
                mains.push(parsed);
            }
        }
        // Si el mismo id quedó en varios archivos, el CLI usa el más reciente.
        let Some(main) = mains.into_iter().max_by_key(|p| p.last.unwrap_or(0)) else {
            return Ok(None);
        };
        let Some(id) = main.session_id.clone() else { return Ok(None) };

        let fallback_ts = mtime_ms(&src.path).unwrap_or(0);
        let first_ts = main.msgs.iter().filter_map(|m| m.ts).min();
        let last_ts = main.msgs.iter().filter_map(|m| m.ts).max();
        let started_at = main.start.or(first_ts).unwrap_or(fallback_ts);
        let last_active = main.last.or(last_ts).unwrap_or(started_at);

        let mut buckets = Buckets::default();
        let mut model = None;
        for (is_main, msg) in main
            .msgs
            .iter()
            .map(|m| (true, m))
            .chain(subs.iter().flat_map(|p| p.msgs.iter()).map(|m| (false, m)))
        {
            let Some((name, usage)) = &msg.usage else { continue };
            if is_main {
                model = Some(name.clone());
            }
            buckets.add(msg.ts.unwrap_or(last_active), name, usage);
        }
        let usage = buckets.total();
        let prompts: Vec<&str> = main.msgs.iter().filter_map(|m| m.prompt.as_deref()).collect();
        if prompts.is_empty() && usage.is_zero() {
            return Ok(None);
        }
        let title = main
            .summary
            .as_deref()
            .map(title_from_prompt)
            .or(prompts.first().map(|p| title_from_prompt(p)))
            .unwrap_or_else(|| "(sin título)".to_string());

        Ok(Some(SessionMeta {
            agent: ID.to_string(),
            id,
            cwd,
            title,
            last_prompt: prompts.last().map(|p| title_from_prompt(p)),
            // El formato no guarda rama.
            branch: None,
            model,
            started_at,
            last_active,
            messages: prompts.len() as u32,
            usage,
            // El CLI no reporta costo.
            cost_usd: None,
            buckets: buckets.into_vec(),
            cost_partial: false,
            source: src.path.clone(),
        }))
    }

    fn new_command(&self, cwd: &Path) -> AgentCommand {
        AgentCommand { cwd: cwd.to_path_buf(), argv: vec!["gemini".into()] }
    }

    /// `--prompt-interactive`: "Execute the provided prompt and continue in
    /// interactive mode".
    fn prompt_args(&self, prompt: &str) -> Vec<String> {
        vec!["--prompt-interactive".into(), prompt.to_string()]
    }

    /// `gemini --resume <uuid>` acepta el id completo de la sesión (además de
    /// `latest` o un índice), y solo la encuentra desde la carpeta del proyecto.
    fn resume_command(&self, session: &SessionMeta) -> AgentCommand {
        AgentCommand {
            cwd: session.cwd.clone(),
            argv: vec!["gemini".into(), "--resume".into(), session.id.clone()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const CWD: &str = "/p/mi.proyecto";
    const SID: &str = "11111111-2222-4333-8444-555555555555";

    fn chats(root: &Path) -> PathBuf {
        root.join("tmp").join("mi-proyecto").join("chats")
    }

    fn setup(root: &Path) {
        let dir = root.join("tmp").join("mi-proyecto");
        fs::create_dir_all(dir.join("chats")).unwrap();
        fs::write(dir.join(".project_root"), format!("{CWD}\n")).unwrap();
    }

    fn user(ts: &str, content: Value) -> Value {
        json!({"id": format!("u-{ts}"), "timestamp": ts, "type": "user", "content": content})
    }

    fn reply(ts: &str, id: &str, model: &str, tokens: [u64; 5]) -> Value {
        json!({"id": id, "timestamp": ts, "type": "gemini", "content": "ok", "thoughts": [],
               "model": model,
               "toolCalls": [{"id": "t", "name": "x", "args": {"a": 1}, "result": [{"k": "v"}]}],
               "tokens": {"input": tokens[0], "output": tokens[1], "cached": tokens[2],
                          "thoughts": tokens[3], "tool": tokens[4],
                          "total": tokens[0] + tokens[1] + tokens[3] + tokens[4]}})
    }

    fn session_json(kind: &str, messages: Vec<Value>) -> Value {
        json!({"sessionId": SID, "projectHash": "h", "startTime": "2026-12-01T10:00:00.000Z",
               "lastUpdated": "2026-12-01T10:05:00.000Z", "kind": kind, "messages": messages})
    }

    fn parse_one(root: &Path) -> Option<SessionMeta> {
        let adapter = GeminiAdapter::with_root(root);
        let sources = adapter.list_sources().unwrap();
        assert_eq!(sources.len(), 1);
        adapter.parse(&sources[0]).unwrap()
    }

    #[test]
    fn parses_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let file = chats(tmp.path()).join("session-2026-12-01T10-00-11111111.json");
        let messages = vec![
            user("2026-12-01T10:00:00.000Z", json!([{"text": "/clear"}])),
            user("2026-12-01T10:00:05.000Z", json!([{"text": "arregla el\nlogin"}])),
            json!({"id": "i1", "timestamp": "2026-12-01T10:00:06.000Z", "type": "info", "content": "aviso"}),
            reply("2026-12-01T10:00:10.000Z", "g1", "gemini-3-flash", [1000, 50, 400, 30, 5]),
            user("2026-12-01T10:05:00.000Z", json!("ahora los tests")),
            reply("2026-12-01T10:05:10.000Z", "g2", "gemini-3-pro", [10, 5, 0, 0, 0]),
        ];
        fs::write(&file, session_json("main", messages).to_string()).unwrap();

        let s = parse_one(tmp.path()).unwrap();
        assert_eq!(s.agent, "gemini");
        assert_eq!(s.id, SID);
        assert_eq!(s.cwd, PathBuf::from(CWD));
        assert_eq!(s.title, "arregla el login");
        assert_eq!(s.last_prompt.as_deref(), Some("ahora los tests"));
        assert_eq!(s.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(s.messages, 2);
        // g1: entrada 1000-400+5, salida 50+30, caché 400. g2: 10 y 5.
        assert_eq!(s.usage, Usage { input: 615, output: 85, cache_read: 400, cache_write: 0 });
        assert_eq!(s.started_at, parse_ts("2026-12-01T10:00:00Z").unwrap());
        assert_eq!(s.last_active, parse_ts("2026-12-01T10:05:00Z").unwrap());
        assert_eq!(s.cost_usd, None);
        assert_eq!(s.buckets.len(), 2);
        assert_eq!(s.source, file);
    }

    #[test]
    fn summary_wins_over_the_first_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let mut doc = session_json("main", vec![user("2026-12-01T10:00:00.000Z", json!("hola"))]);
        let file = chats(tmp.path()).join("session-2026-12-01T10-00-11111111.json");
        fs::write(&file, doc.to_string()).unwrap();
        assert_eq!(parse_one(tmp.path()).unwrap().title, "hola");
        doc["summary"] = json!("Resumen de la sesión");
        fs::write(&file, doc.to_string()).unwrap();
        assert_eq!(parse_one(tmp.path()).unwrap().title, "Resumen de la sesión");
    }

    #[test]
    fn parses_the_jsonl_format() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let file = chats(tmp.path()).join("session-2026-12-01T10-00-11111111.jsonl");
        let lines = [
            json!({"sessionId": SID, "projectHash": "h", "startTime": "2026-12-01T10:00:00.000Z",
                   "lastUpdated": "2026-12-01T10:00:00.000Z", "kind": "main"}),
            user("2026-12-01T10:00:05.000Z", json!([{"text": "primero"}])),
            // Sin tokens al principio; la reescritura con el mismo id los añade.
            json!({"id": "g1", "timestamp": "2026-12-01T10:00:10.000Z", "type": "gemini", "content": "x", "model": "m"}),
            reply("2026-12-01T10:00:10.000Z", "g1", "m", [100, 10, 0, 0, 0]),
            user("2026-12-01T10:01:00.000Z", json!("se deshace")),
            json!({"$rewindTo": "u-2026-12-01T10:01:00.000Z"}),
            json!({"$set": {"lastUpdated": "2026-12-01T10:09:00.000Z", "summary": "Título nuevo"}}),
        ];
        let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        // Línea final a medio escribir: se ignora.
        text.push_str("{\"id\":\"g2\",\"type\":\"gem");
        fs::write(&file, text).unwrap();

        let s = parse_one(tmp.path()).unwrap();
        assert_eq!(s.title, "Título nuevo");
        assert_eq!(s.messages, 1);
        assert_eq!(s.usage, Usage { input: 100, output: 10, cache_read: 0, cache_write: 0 });
        assert_eq!(s.last_active, parse_ts("2026-12-01T10:09:00Z").unwrap());
    }

    #[test]
    fn a_session_owns_every_file_of_its_group_and_no_other() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = chats(tmp.path());
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("session-2026-12-01T10-00-11111111.json");
        let sub = dir.join("session-2026-12-01T10-01-11111111.json");
        let other = dir.join("session-2026-12-01T10-02-22222222.json");
        for file in [&main, &sub, &other] {
            fs::write(file, "{}").unwrap();
        }
        fs::write(dir.join("notas.txt"), "x").unwrap();
        let adapter = GeminiAdapter::with_root(tmp.path());
        let sources = adapter.list_sources().unwrap();
        let src = sources.iter().find(|s| s.id.ends_with("/11111111")).unwrap();
        assert_eq!(adapter.owned_paths(src), Some(vec![main, sub]));
    }

    #[test]
    fn subagent_usage_counts_and_changes_the_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let dir = chats(tmp.path());
        let main = session_json(
            "main",
            vec![
                user("2026-12-01T10:00:00.000Z", json!("hola")),
                reply("2026-12-01T10:00:10.000Z", "g1", "a", [10, 1, 0, 0, 0]),
            ],
        );
        fs::write(dir.join("session-2026-12-01T10-00-11111111.json"), main.to_string()).unwrap();
        let adapter = GeminiAdapter::with_root(tmp.path());
        let before = adapter.list_sources().unwrap()[0].fingerprint.clone();

        let sub = session_json(
            "subagent",
            vec![
                user("2026-12-01T10:01:00.000Z", json!("tarea")),
                reply("2026-12-01T10:01:10.000Z", "s1", "b", [20, 2, 0, 0, 0]),
            ],
        );
        fs::write(dir.join("session-2026-12-01T10-01-11111111.json"), sub.to_string()).unwrap();

        let sources = adapter.list_sources().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, "mi-proyecto/11111111");
        assert_ne!(sources[0].fingerprint, before);
        let s = adapter.parse(&sources[0]).unwrap().unwrap();
        assert_eq!(s.usage.total(), 33);
        assert_eq!(s.buckets.len(), 2);
        assert_eq!(s.messages, 1);
        assert_eq!(s.model.as_deref(), Some("a"));
    }

    #[test]
    fn sessions_without_a_conversation_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let file = chats(tmp.path()).join("session-2026-12-01T10-00-11111111.json");
        let info = json!({"id": "i", "timestamp": "2026-12-01T10:00:00.000Z", "type": "info", "content": "x"});
        fs::write(&file, session_json("main", vec![info]).to_string()).unwrap();
        assert!(parse_one(tmp.path()).is_none());
        // Archivo que no es una sesión.
        fs::write(&file, "{roto").unwrap();
        assert!(parse_one(tmp.path()).is_none());
    }

    #[test]
    fn project_folder_comes_from_project_root_or_the_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tmp").join("mi-proyecto");
        fs::create_dir_all(dir.join("chats")).unwrap();
        let file = dir.join("chats").join("session-2026-12-01T10-00-11111111.json");
        let doc = session_json("main", vec![user("2026-12-01T10:00:00.000Z", json!("hola"))]);
        fs::write(&file, doc.to_string()).unwrap();
        // Ni `.project_root` ni registro: no se sabe dónde reanudarla.
        assert!(parse_one(tmp.path()).is_none());

        fs::write(
            tmp.path().join("projects.json"),
            json!({"projects": {"/otro": "otro", CWD: "mi-proyecto"}}).to_string(),
        )
        .unwrap();
        assert_eq!(parse_one(tmp.path()).unwrap().cwd, PathBuf::from(CWD));

        fs::write(dir.join(".project_root"), "/p/real").unwrap();
        assert_eq!(parse_one(tmp.path()).unwrap().cwd, PathBuf::from("/p/real"));
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = GeminiAdapter::with_root(tmp.path().join("no-existe"));
        assert!(adapter.list_sources().unwrap().is_empty());
    }

    #[test]
    fn resume_uses_the_full_session_id_from_the_project_folder() {
        let adapter = GeminiAdapter::with_root("/x");
        let meta = SessionMeta {
            agent: ID.into(),
            id: SID.into(),
            cwd: PathBuf::from(CWD),
            title: String::new(),
            last_prompt: None,
            branch: None,
            model: None,
            started_at: 0,
            last_active: 0,
            messages: 0,
            usage: Usage::default(),
            cost_usd: None,
            buckets: vec![],
            cost_partial: false,
            source: PathBuf::new(),
        };
        let cmd = adapter.resume_command(&meta);
        assert_eq!(cmd.cwd, PathBuf::from(CWD));
        assert_eq!(cmd.argv, ["gemini", "--resume", SID]);
        assert_eq!(adapter.new_command(Path::new("/q")).argv, ["gemini"]);
        assert_eq!(short_id("session-2026-04-06T14-40-11111111.json"), Some("11111111"));
        assert_eq!(short_id("session-x-11111111.jsonl"), Some("11111111"));
        assert_eq!(short_id("logs.json"), None);
    }

    #[test]
    fn matches_the_node_launcher() {
        let adapter = GeminiAdapter::with_root("/x");
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(adapter.matches_process("node", &argv(&["node", "/home/u/.local/bin/gemini"])));
        assert!(adapter.matches_process(
            "node",
            &argv(&["node", "/lib/node_modules/@google/gemini-cli/bundle/gemini.js", "-m", "x"])
        ));
        assert!(!adapter.matches_process("node", &argv(&["node", "/opt/otra-cosa"])));
        // Como lo deja npm en Windows: node con el guion de su paquete.
        let npm = r"C:\Users\u\AppData\Roaming\npm\node_modules\@google\gemini-cli\dist\index.js";
        assert!(adapter.matches_process("node", &argv(&[r"C:\nodejs\node.exe", npm])));
    }

    /// Lee el almacén real de esta máquina. Solo imprime conteos.
    /// `cargo test -p mando-adapters --features gemini -- --ignored --nocapture real_store`
    #[test]
    #[ignore]
    fn real_store() {
        let adapter = GeminiAdapter::new();
        let started = std::time::Instant::now();
        let sources = adapter.list_sources().unwrap();
        let listed = started.elapsed();
        let (mut ok, mut skipped, mut failed, mut tokens) = (0, 0, 0, 0u64);
        for src in &sources {
            match adapter.parse(src) {
                Ok(Some(s)) => {
                    ok += 1;
                    tokens += s.usage.total();
                }
                Ok(None) => skipped += 1,
                Err(_) => failed += 1,
            }
        }
        println!(
            "fuentes={} sesiones={ok} omitidas={skipped} fallidas={failed} tokens={tokens} listar={listed:?} total={:?} vivas={}",
            sources.len(),
            started.elapsed(),
            adapter.live().len()
        );
        assert_eq!(failed, 0);
    }
}
