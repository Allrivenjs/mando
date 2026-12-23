//! Contrato con un agente de código (Claude Code, Codex, Gemini…).
//!
//! Un adaptador solo traduce: dónde guarda el agente sus sesiones, cómo se
//! leen, cómo se reanudan y qué procesos suyos están vivos. No guarda estado.

use crate::activity::Activity;
use crate::host::WindowRef;
use crate::limits::Limits;
use crate::model::SessionMeta;
use crate::proc;
use crate::util::{base_name, program_name};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Una sesión en disco, antes de leerla. `fingerprint` cambia cuando cambia
/// el contenido; el índice solo vuelve a leer las que cambiaron.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRef {
    pub id: String,
    pub path: PathBuf,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    pub cwd: PathBuf,
    pub argv: Vec<String>,
}

/// Intérpretes que lanzan a un agente escrito para ellos.
const LAUNCHERS: [&str; 5] = ["node", "bun", "deno", "python", "python3"];

/// Cómo corre un agente en un proceso.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invocation {
    /// Su propio binario.
    Direct,
    /// Un intérprete con su guion: los argumentos del agente empiezan uno
    /// más allá.
    Launcher,
}

/// Si ese proceso es el programa `bin`, y cómo corre. Vale su nombre con o
/// sin la extensión de Windows (`claude.exe`), y vale un intérprete con su
/// guion: `node …/gemini`, `node …/codex.js` o, sin un archivo con su
/// nombre, uno de dentro de la carpeta de su paquete (`packages`). Las
/// rutas se leen con cualquiera de los dos separadores.
pub fn invocation(bin: &str, packages: &[&str], comm: &str, argv: &[String]) -> Option<Invocation> {
    let first = argv.first().map(|arg| program_name(base_name(arg)));
    if program_name(comm) == bin || first == Some(bin) {
        return Some(Invocation::Direct);
    }
    if !first.is_some_and(|name| LAUNCHERS.contains(&name)) {
        return None;
    }
    let script = argv.get(1)?;
    let name = base_name(script);
    let by_name = name == bin || name.strip_suffix(".js") == Some(bin);
    let by_package = || script.split(['/', '\\']).any(|part| packages.contains(&part));
    (by_name || by_package()).then_some(Invocation::Launcher)
}

pub const STATUS_BUSY: &str = "busy";
pub const STATUS_IDLE: &str = "idle";
pub const STATUS_WAITING: &str = "waiting";
pub const STATUS_UNKNOWN: &str = "unknown";

/// Un proceso del agente corriendo ahora.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub agent: String,
    /// `None` si el agente no dice qué sesión corre el proceso; en ese caso
    /// el núcleo la deduce por carpeta y actividad más reciente.
    pub session_id: Option<String>,
    pub pid: u32,
    pub cwd: PathBuf,
    /// Una de las constantes `STATUS_*`, o el texto que reporte el agente.
    pub status: String,
    pub window: Option<WindowRef>,
}

impl LiveSession {
    pub fn from_proc(agent: &str, p: &proc::ProcInfo) -> Self {
        LiveSession {
            agent: agent.to_string(),
            session_id: None,
            pid: p.pid,
            cwd: p.cwd.clone(),
            status: STATUS_UNKNOWN.to_string(),
            window: window_of(p),
        }
    }
}

pub fn window_of(p: &proc::ProcInfo) -> Option<WindowRef> {
    Some(WindowRef { host_pid: p.kitty_pid?, window_id: p.kitty_window? })
}

pub trait AgentAdapter: Send + Sync {
    /// Identificador corto y estable: "claude", "codex"…
    fn id(&self) -> &'static str;
    /// Nombre para mostrar.
    fn name(&self) -> &'static str;
    /// Ejecutable del agente.
    fn binary(&self) -> &'static str;

    /// Barato: enumera las sesiones guardadas con su huella.
    fn list_sources(&self) -> Result<Vec<SourceRef>>;

    /// Caro: lee una sesión completa. `Ok(None)` si no es una conversación
    /// real (archivo vacío, sesión interna, sin carpeta conocida).
    fn parse(&self, src: &SourceRef) -> Result<Option<SessionMeta>>;

    fn new_command(&self, cwd: &Path) -> AgentCommand;
    fn resume_command(&self, session: &SessionMeta) -> AgentCommand;

    /// Los argumentos con que se abre conversando, con ese primer mensaje ya
    /// enviado. Casi todos lo toman como argumento suelto.
    fn prompt_args(&self, prompt: &str) -> Vec<String> {
        vec![prompt.to_string()]
    }

    /// Los argumentos que eligen el modelo. Vacío si no se puede al abrir.
    fn model_args(&self, model: &str) -> Vec<String> {
        vec!["--model".into(), model.to_string()]
    }

    /// Lo que una fuente ocupa en disco y es solo suyo: borrarlo la quita
    /// sin tocar nada más. La primera ruta es la conversación misma. `None`
    /// si el agente guarda sus sesiones juntas (una base de datos) o no se
    /// sabe con certeza qué es de cada una: de ahí mando no borra.
    fn owned_paths(&self, _src: &SourceRef) -> Option<Vec<PathBuf>> {
        None
    }

    /// Carpetas del paquete con que npm instala al agente. En Windows no
    /// hay un enlace con su nombre: corre como `node …\<paquete>\…`, y por
    /// esa carpeta se lo reconoce.
    fn packages(&self) -> &'static [&'static str] {
        &[]
    }

    /// Si un proceso es este agente. Cubre el binario directo y los
    /// lanzadores (`node …/gemini`, `bun …/opencode`).
    fn matches_process(&self, comm: &str, argv: &[String]) -> bool {
        invocation(self.binary(), self.packages(), comm, argv).is_some()
    }

    /// La sesión que corre en ese proceso, si el agente lo deja anotado.
    /// Sirve para saber desde qué sesión se llamó a mando (`! mando …`).
    fn session_of_process(&self, _pid: u32) -> Option<String> {
        None
    }

    /// Si un proceso es de este agente aunque no sea una sesión: servicios
    /// de fondo, subcomandos sin terminal. Sirve para contar su memoria.
    fn owns_process(&self, comm: &str, argv: &[String]) -> bool {
        self.matches_process(comm, argv)
    }

    /// Cuánto queda de los cupos de uso, si el agente lo deja anotado en
    /// disco. Nunca se consulta un servicio ni se leen credenciales.
    fn limits(&self) -> Option<Limits> {
        None
    }

    /// Qué está usando el agente en la sesión guardada en `source`: las
    /// herramientas que pidió y siguen corriendo, y los programas que usó
    /// hace poco. Se lee del final de su transcrito. `None` si este agente
    /// no lo deja saber.
    fn activity(&self, _source: &Path) -> Option<Activity> {
        None
    }

    /// Sesiones vivas ahora. Por defecto se buscan procesos con terminal; un
    /// adaptador lo reemplaza si el agente publica algo más preciso.
    fn live(&self) -> Vec<LiveSession> {
        proc::scan(&|comm, argv| self.matches_process(comm, argv))
            .iter()
            .map(|p| LiveSession::from_proc(self.id(), p))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl AgentAdapter for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn binary(&self) -> &'static str {
            "fakeagent"
        }
        fn list_sources(&self) -> Result<Vec<SourceRef>> {
            Ok(vec![])
        }
        fn parse(&self, _: &SourceRef) -> Result<Option<SessionMeta>> {
            Ok(None)
        }
        fn new_command(&self, cwd: &Path) -> AgentCommand {
            AgentCommand { cwd: cwd.into(), argv: vec!["fakeagent".into()] }
        }
        fn resume_command(&self, s: &SessionMeta) -> AgentCommand {
            AgentCommand { cwd: s.cwd.clone(), argv: vec!["fakeagent".into(), s.id.clone()] }
        }
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    #[test]
    fn process_matching() {
        assert!(Fake.matches_process("fakeagent", &argv(&["whatever"])));
        assert!(Fake.matches_process("x", &argv(&["/usr/bin/fakeagent", "--flag"])));
        assert!(Fake.matches_process("node", &argv(&["node", "/opt/bin/fakeagent"])));
        assert!(Fake.matches_process("node", &argv(&["/usr/bin/node", "/opt/fakeagent.js"])));
        assert!(!Fake.matches_process("node", &argv(&["node", "/opt/other"])));
        assert!(!Fake.matches_process("zsh", &argv(&["zsh"])));
        // Un intérprete solo, o con otra cosa, no.
        assert!(!Fake.matches_process("node", &argv(&["node"])));
        assert!(!Fake.matches_process("python3", &argv(&["python3", "/x/fakeagent.py"])));
    }

    #[test]
    fn a_process_of_windows_is_matched_like_any_other() {
        let npm = r"C:\Users\u\AppData\Roaming\npm\node_modules";
        // El binario directo, con su extensión, visto por nombre o por ruta.
        assert!(Fake.matches_process("fakeagent.exe", &argv(&["fakeagent.exe"])));
        assert!(Fake.matches_process("x", &argv(&[r"C:\Users\u\.local\bin\fakeagent.EXE"])));
        // Con node: por el nombre del guion o por la carpeta del paquete.
        let node = r"C:\Program Files\nodejs\node.exe";
        assert!(
            Fake.matches_process("node", &argv(&[node, &format!(r"{npm}\x\bin\fakeagent.js")]))
        );
        let packaged = argv(&[node, &format!(r"{npm}\@fake\fake-agent\dist\index.js")]);
        assert_eq!(
            invocation("fakeagent", &["fake-agent"], "node", &packaged),
            Some(Invocation::Launcher)
        );
        assert_eq!(invocation("fakeagent", &[], "node", &packaged), None);
        // Un paquete de nombre parecido no es ese paquete.
        let other = argv(&[node, &format!(r"{npm}\fake-agent-mcp\index.js")]);
        assert_eq!(invocation("fakeagent", &["fake-agent"], "node", &other), None);
        assert_eq!(
            invocation("fakeagent", &[], "fakeagent", &argv(&["fakeagent"])),
            Some(Invocation::Direct)
        );
    }
}
