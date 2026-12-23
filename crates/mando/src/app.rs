//! Lo que comparten la línea de comandos y la TUI: cargar todo y operar
//! sobre sesiones.

use anyhow::{Context, Result, anyhow, bail};
use mando_core::activity::{Activity, SubAgent, ToolCall, ToolKind, main_call};
use mando_core::adapter::{AgentAdapter, AgentCommand, STATUS_IDLE, STATUS_UNKNOWN};
use mando_core::config::{Config, data_dir};
use mando_core::groups::GroupResolver;
use mando_core::host::{Gathered, HostWindow, OpenRequest, Placement, TerminalHost, WindowRef};
use mando_core::index::{self, IndexStats};
use mando_core::limits::Limits;
use mando_core::live;
use mando_core::mem::{Snapshot, TreeMem};
use mando_core::model::SessionMeta;
use mando_core::proc;
use mando_core::shell;
use mando_core::store::{LiveRow, Store};
use mando_core::task::{TaskMark, TaskState};
use mando_core::util::{home, now_ms, which};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn db_path() -> PathBuf {
    data_dir().join("mando.db")
}

/// Clave bajo la que las vistas comparten la última medición de memoria.
const KV_MEM: &str = "mem";

pub use mando_core::util::own_exe;
#[cfg(test)]
use mando_core::util::replaced_exe;

/// Cómo se llama mando en sus títulos: con el nombre de la instancia si no
/// es la principal.
pub fn app_title() -> String {
    match mando_core::config::instance() {
        Some(name) => format!("mando · {name}"),
        None => "mando".to_string(),
    }
}

/// Y la última lectura de qué está usando cada agente.
const KV_ACTIVITY: &str = "activity";
/// Ancho que la persona le dio a una barra lateral: vale para todas.
const KV_SIDE_WIDTH: &str = "side_width";
/// Última pasada del vigilante: `milisegundos,segundos entre pasadas`.
const KV_WATCH_BEAT: &str = "watch_beat";
/// Holgura para dar por vivo al vigilante entre una pasada y la siguiente.
const WATCH_BEAT_SLACK_MS: i64 = 15_000;
/// Entre qué anchos se acepta: fuera de eso es un accidente al arrastrar.
const SIDE_WIDTH_RANGE: std::ops::RangeInclusive<u16> = 16..=120;
/// Cuánto se espera a que un agente termine antes de reanudarlo en otra
/// ventana. No se fuerza: si no termina, se avisa y no se reanuda.
const CLOSE_WAIT: Duration = Duration::from_secs(8);
const CLOSE_POLL: Duration = Duration::from_millis(100);

/// Memoria que ocupan los agentes ahora.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Memory {
    /// Por sesión abierta, con su etiqueta `agente:id`: el proceso del
    /// agente y todo lo que lanzó.
    pub sessions: HashMap<String, TreeMem>,
    /// Por agente: sus procesos que no cuelgan de ninguna sesión, como el
    /// servicio de fondo que comparten las sesiones de Codex.
    pub background: HashMap<String, TreeMem>,
}

impl Memory {
    /// Memoria de una sesión, si está abierta y ya se midió.
    pub fn of(&self, row: &Row) -> Option<&TreeMem> {
        row.live.as_ref()?;
        self.sessions.get(&row.meta.tag()).filter(|tree| tree.procs > 0)
    }

    /// Resumen por agente, solo de los que ocupan algo, por nombre.
    pub fn by_agent(&self, rows: &[Row]) -> Vec<AgentMemory> {
        let mut agents: Vec<AgentMemory> = Vec::new();
        let mut entry = |agent: &str| -> usize {
            match agents.iter().position(|a| a.agent == agent) {
                Some(index) => index,
                None => {
                    agents.push(AgentMemory { agent: agent.to_string(), ..Default::default() });
                    agents.len() - 1
                }
            }
        };
        let mut found: Vec<(usize, u64, usize, bool)> = Vec::new();
        for row in rows {
            if let Some(tree) = self.of(row) {
                found.push((entry(&row.meta.agent), tree.bytes, tree.procs, true));
            }
        }
        for (agent, tree) in &self.background {
            found.push((entry(agent), tree.bytes, tree.procs, false));
        }
        for (index, bytes, procs, session) in found {
            let agent = &mut agents[index];
            agent.procs += procs;
            match session {
                true => {
                    agent.sessions += 1;
                    agent.session_bytes += bytes;
                }
                false => agent.background_bytes += bytes,
            }
        }
        agents.sort_by(|a, b| a.agent.cmp(&b.agent));
        agents
    }
}

/// Lo que ocupa un agente entre todas sus sesiones y sus procesos de fondo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AgentMemory {
    pub agent: String,
    pub sessions: usize,
    pub procs: usize,
    pub session_bytes: u64,
    pub background_bytes: u64,
}

impl AgentMemory {
    pub fn bytes(&self) -> u64 {
        self.session_bytes + self.background_bytes
    }
}

/// Qué está usando cada sesión abierta.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Activities {
    /// Por sesión abierta, con su etiqueta `agente:id`.
    pub sessions: HashMap<String, Activity>,
}

impl Activities {
    /// Lo que se leyó de una sesión, si está abierta.
    pub fn of(&self, row: &Row) -> Option<&Activity> {
        row.live.as_ref()?;
        self.sessions.get(&row.meta.tag())
    }

    /// Las herramientas que esa sesión tiene en marcha ahora. Con el agente
    /// esperándote no hay ninguna: lo que quedara sin respuesta en su
    /// transcrito es de un turno que se cortó.
    pub fn running(&self, row: &Row) -> &[ToolCall] {
        match (&row.live, self.of(row)) {
            (Some(live), Some(activity)) if live.status != STATUS_IDLE => &activity.running,
            _ => &[],
        }
    }

    /// Los subagentes que esa sesión tiene trabajando.
    pub fn agents(&self, row: &Row) -> &[SubAgent] {
        self.of(row).map_or(&[], |activity| &activity.agents)
    }
}

/// Una llamada a herramienta, como se muestra: `vercel deploy`, `edita
/// main.rs`, `mcp cortex · search_knowledge`.
pub fn call_label(call: &ToolCall) -> String {
    let what = call.what.as_str();
    let with = |verb: &str| match what {
        "" => verb.to_string(),
        _ => format!("{verb} {what}"),
    };
    match call.kind {
        ToolKind::Shell if what.is_empty() => "terminal".to_string(),
        ToolKind::Shell | ToolKind::Other => what.to_string(),
        ToolKind::Read => with("lee"),
        ToolKind::Edit => with("edita"),
        ToolKind::Write => with("escribe"),
        ToolKind::Search => with("busca"),
        ToolKind::Web => with("web"),
        ToolKind::Mcp => with("mcp"),
        ToolKind::Agent => with("subagente"),
        ToolKind::Ask => "te pregunta".to_string(),
    }
}

/// Lo que cabe en una fila de varias llamadas en marcha: la que más dice y
/// cuántas más hay. `None` si no hay ninguna.
pub fn running_label(running: &[ToolCall]) -> Option<String> {
    let main = main_call(running)?;
    Some(match running.len() {
        1 => call_label(main),
        n => format!("{} +{}", call_label(main), n - 1),
    })
}

/// Un subagente en una línea: su papel y su encargo.
pub fn agent_label(agent: &SubAgent) -> String {
    match (agent.role.as_str(), agent.title.as_str()) {
        ("", "") => "subagente".to_string(),
        ("", title) => title.to_string(),
        (role, "") => role.to_string(),
        (role, title) => format!("{role} · {title}"),
    }
}

#[derive(Serialize, Deserialize)]
struct ActivityReading {
    /// Cuándo se leyó, en milisegundos.
    at: i64,
    activity: Activities,
}

#[derive(Serialize, Deserialize)]
struct MemReading {
    /// Cuándo se midió, en milisegundos.
    at: i64,
    memory: Memory,
}

pub struct App {
    pub cfg: Config,
    pub store: Store,
    pub adapters: Vec<Box<dyn AgentAdapter>>,
    pub host: Box<dyn TerminalHost>,
    pub resolver: GroupResolver,
}

/// Una sesión lista para mostrar.
#[derive(Debug, Clone)]
pub struct Row {
    pub meta: SessionMeta,
    pub group: String,
    pub pinned: bool,
    pub hidden: bool,
    /// Proceso vivo que la corre ahora.
    pub live: Option<LiveRow>,
    /// Estaba abierta en el último corte y sigue cerrada.
    pub pending: bool,
    /// La tarea del equipo que hace, si mando la abrió para una.
    pub task: Option<RowTask>,
}

/// Con esto empieza el id de una tarea abierta que aún no tiene sesión.
pub const UNSTARTED: &str = "tarea-";

/// Lo que las vistas dicen de la tarea de una sesión.
#[derive(Debug, Clone, PartialEq)]
pub struct RowTask {
    pub id: i64,
    pub state: TaskState,
    /// La sesión que la encargó, `agente:id`.
    pub parent: Option<String>,
}

impl RowTask {
    fn of(task: &TaskMark) -> RowTask {
        RowTask { id: task.id, state: task.state, parent: task.parent.clone() }
    }
}

impl Row {
    /// Fila para una sesión abierta que todavía no está en el índice.
    pub fn unindexed(live: &LiveRow, group: String, now: i64) -> Row {
        Row {
            meta: SessionMeta {
                agent: live.agent.clone(),
                id: live.id.clone(),
                cwd: live.cwd.clone(),
                title: crate::side::NEW_TITLE.into(),
                started_at: now,
                last_active: now,
                ..Default::default()
            },
            group,
            pinned: false,
            hidden: false,
            live: Some(live.clone()),
            pending: false,
            task: None,
        }
    }

    /// Hace una tarea y el índice todavía no la leyó: una leída tiene al
    /// menos el encargo.
    pub fn task_unindexed(&self) -> bool {
        self.task.is_some() && self.live.is_some() && self.meta.messages == 0
    }

    /// Nombre corto del proyecto: la última carpeta de la ruta.
    pub fn project(&self) -> String {
        project_name(&self.meta.cwd)
    }
}

pub fn project_name(cwd: &Path) -> String {
    cwd.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.display().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// Ya estaba abierta: se enfocó su ventana.
    Focused,
    /// Se reanudó en una ventana nueva.
    Resumed,
    /// Estaba en otra ventana de la misma terminal: su pestaña pasó a la
    /// ventana de mando, sin cerrar nada.
    Moved,
    /// Está abierta en otra terminal y no se tocó: se puede ir allá
    /// ([`App::go`]) o traerla ([`App::bring`]).
    Elsewhere,
}

/// Dónde se guarda el agente de siempre elegido con `mando agent`. Vacío
/// es «ninguno»: vale el de la configuración.
pub const KV_DEFAULT_AGENT: &str = "default_agent";

impl App {
    pub fn load() -> Result<App> {
        let mut cfg = Config::load()?;
        let store = Store::open(&db_path())?;
        let adapters = mando_adapters::all();
        // El agente de siempre elegido con `mando agent` gana al de la
        // configuración, mientras siga siendo uno que mando conoce.
        if let Some(chosen) = store.kv_get(KV_DEFAULT_AGENT)?
            && adapters.iter().any(|a| a.id() == chosen)
        {
            cfg.default_agent = chosen;
        }
        let resolver = GroupResolver::new(&cfg, store.group_overrides()?)?;
        let host = mando_hosts::by_name(&cfg.terminal.host)?;
        Ok(App { cfg, store, adapters, host, resolver })
    }

    /// El agente asignado a esa carpeta o, si no tiene, a la más cercana
    /// de las que la contienen. `None` si ninguna tiene uno que mando
    /// conozca.
    pub fn folder_agent(&self, cwd: &Path) -> Option<String> {
        self.store
            .agent_defaults()
            .ok()?
            .into_iter()
            .filter(|(folder, agent)| cwd.starts_with(folder) && self.adapter(agent).is_ok())
            .max_by_key(|(folder, _)| folder.as_os_str().len())
            .map(|(_, agent)| agent)
    }

    /// Con qué agente se abre lo nuevo en esa carpeta: el suyo, o el de
    /// siempre.
    pub fn agent_for(&self, cwd: &Path) -> String {
        self.folder_agent(cwd).unwrap_or_else(|| self.cfg.default_agent.clone())
    }

    /// Para la ventana única: lo nuevo se abre embebido, en un panel suyo.
    pub fn load_embedded() -> Result<App> {
        let mut app = App::load()?;
        app.host = mando_hosts::embedded();
        Ok(app)
    }

    /// Vuelve a leer las asignaciones manuales de grupo.
    pub fn reload_groups(&mut self) -> Result<()> {
        self.resolver = GroupResolver::new(&self.cfg, self.store.group_overrides()?)?;
        Ok(())
    }

    pub fn adapter(&self, id: &str) -> Result<&dyn AgentAdapter> {
        self.adapters
            .iter()
            .find(|a| a.id() == id)
            .map(|a| a.as_ref())
            .ok_or_else(|| anyhow!("agente desconocido: {id}"))
    }

    pub fn reindex(&self) -> Result<IndexStats> {
        index::reindex(&self.store, &self.adapters)
    }

    pub fn sync_live(&self) -> Result<Vec<LiveRow>> {
        // Si la terminal no responde se sigue sin etiquetas.
        live::sync(&self.store, &self.adapters, || self.host.list().unwrap_or_default())
    }

    /// Agentes abiertos que no dicen qué sesión corren: para verla hace falta
    /// que el índice esté al día.
    pub fn guessed_agents(&self) -> Vec<String> {
        live::guessed(&self.store).unwrap_or_default()
    }

    /// El vigilante avisa que acaba de pasar, y cada cuánto pasa.
    pub fn beat(&self, now: i64, interval: Duration) -> Result<()> {
        self.store.kv_set(KV_WATCH_BEAT, &format!("{now},{}", interval.as_secs()))
    }

    /// Hay un vigilante corriendo que sabe escribir los «continúa»: pasó
    /// hace poco. Uno de una versión anterior no deja este aviso.
    pub fn watcher_alive(&self, now: i64) -> bool {
        let beat = self.store.kv_get(KV_WATCH_BEAT).ok().flatten().unwrap_or_default();
        let Some((at, secs)) = beat.split_once(',') else {
            return false;
        };
        match (at.parse::<i64>(), secs.parse::<i64>()) {
            (Ok(at), Ok(secs)) => now - at <= 2 * secs * 1000 + WATCH_BEAT_SLACK_MS,
            _ => false,
        }
    }

    /// Cupos de uso que cada agente deja anotados en disco.
    pub fn limits(&self) -> Vec<Limits> {
        self.adapters.iter().filter_map(|adapter| adapter.limits()).collect()
    }

    /// Memoria de cada sesión abierta y de los procesos de fondo de cada
    /// agente. Medir recorre los procesos del sistema, así que las vistas
    /// comparten la medición: si otra la tomó hace `max_age_ms` o menos, se
    /// usa esa.
    pub fn memory(&self, live: &[LiveRow], max_age_ms: i64) -> Result<Memory> {
        let now = now_ms();
        let tag = |l: &LiveRow| format!("{}:{}", l.agent, l.id);
        let saved = self.store.kv_get(KV_MEM)?.and_then(|v| serde_json::from_str(&v).ok());
        if let Some(MemReading { at, memory }) = saved
            && (0..=max_age_ms).contains(&(now - at))
            && live.iter().all(|l| memory.sessions.contains_key(&tag(l)))
        {
            return Ok(memory);
        }
        let snapshot = Snapshot::take();
        let mut memory = Memory::default();
        let mut in_sessions: HashSet<u32> = HashSet::new();
        for l in live {
            let members = snapshot.members(l.pid);
            memory.sessions.insert(tag(l), snapshot.measure(&members));
            in_sessions.extend(members);
        }
        // Lo que es de un agente y no cuelga de ninguna sesión.
        let loose: Vec<(u32, &str, Vec<String>)> = snapshot
            .processes()
            .filter(|(pid, _)| !in_sessions.contains(pid))
            .map(|(pid, name)| (pid, name, proc::argv(pid)))
            .collect();
        for adapter in &self.adapters {
            let owned: Vec<u32> = loose
                .iter()
                .filter(|(_, name, argv)| adapter.owns_process(name, argv))
                .map(|(pid, _, _)| *pid)
                .collect();
            let mut members: Vec<u32> = snapshot
                .roots(&owned)
                .into_iter()
                .flat_map(|root| snapshot.members(root))
                .filter(|pid| !in_sessions.contains(pid))
                .collect();
            members.sort_unstable();
            members.dedup();
            let tree = snapshot.measure(&members);
            if tree.procs > 0 {
                memory.background.insert(adapter.id().to_string(), tree);
            }
        }
        let reading = MemReading { at: now, memory };
        self.store.kv_set(KV_MEM, &serde_json::to_string(&reading)?)?;
        Ok(reading.memory)
    }

    /// Qué está usando cada sesión abierta: herramientas en marcha, lo usado
    /// hace poco y subagentes. Sale del final de los transcritos, así que las
    /// vistas comparten la lectura: si otra la hizo hace `max_age_ms` o menos,
    /// se usa esa.
    pub fn activity(&self, rows: &[Row], max_age_ms: i64) -> Result<Activities> {
        let now = now_ms();
        let live = || rows.iter().filter(|row| row.live.is_some());
        let saved = self.store.kv_get(KV_ACTIVITY)?.and_then(|v| serde_json::from_str(&v).ok());
        if let Some(ActivityReading { at, activity }) = saved
            && (0..=max_age_ms).contains(&(now - at))
            && live().all(|row| activity.sessions.contains_key(&row.meta.tag()))
        {
            return Ok(activity);
        }
        let mut activity = Activities::default();
        for row in live() {
            // De un agente que no deja saberlo queda anotado que no hay nada,
            // para no volver a leer en cada vista.
            let read = self
                .adapters
                .iter()
                .find(|adapter| adapter.id() == row.meta.agent)
                .filter(|_| !row.meta.source.as_os_str().is_empty())
                .and_then(|adapter| adapter.activity(&row.meta.source));
            activity.sessions.insert(row.meta.tag(), read.unwrap_or_default());
        }
        let reading = ActivityReading { at: now, activity };
        self.store.kv_set(KV_ACTIVITY, &serde_json::to_string(&reading)?)?;
        Ok(reading.activity)
    }

    /// Sesiones vivas, reusando la pasada de otro proceso de mando si es de
    /// hace `max_age_ms` o menos. Para vistas que se refrescan seguido y de
    /// las que puede haber muchas abiertas a la vez.
    pub fn live_shared(&self, max_age_ms: i64) -> Result<Vec<LiveRow>> {
        match live::recent(&self.store, max_age_ms, now_ms())? {
            Some(rows) => Ok(rows),
            None => self.sync_live(),
        }
    }

    /// Pone la barra lateral junto a esa ventana, si no la tiene ya.
    pub fn attach_side(&self, window: WindowRef) -> Result<WindowRef> {
        let exe = own_exe()?;
        let argv = [
            exe.to_string_lossy().into_owned(),
            crate::side::SUBCOMMAND.to_string(),
            format!("--window={}", window.window_id),
        ];
        self.host.attach_side(window, &argv, self.side_width())
    }

    /// Ancho de las barras laterales, en columnas: el último que la persona
    /// le dio a una arrastrando su borde o, si nunca lo hizo, el de la
    /// configuración.
    pub fn side_width(&self) -> u16 {
        self.store
            .kv_get(KV_SIDE_WIDTH)
            .ok()
            .flatten()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|w| SIDE_WIDTH_RANGE.contains(w))
            .unwrap_or(self.cfg.terminal.sidebar_width)
    }

    /// Anota el ancho que la persona le dio a una barra, para que las demás
    /// lo tomen. Uno fuera de lo razonable no se anota.
    pub fn set_side_width(&self, columns: u16) -> Result<bool> {
        if !SIDE_WIDTH_RANGE.contains(&columns) {
            return Ok(false);
        }
        self.store.kv_set(KV_SIDE_WIDTH, &columns.to_string())?;
        Ok(true)
    }

    /// Lo mismo, solo si la configuración pide barra lateral. Que no se
    /// pueda poner no es motivo para fallar: la sesión ya está abierta.
    fn auto_side(&self, window: WindowRef) {
        if self.cfg.terminal.sidebar {
            let _ = self.attach_side(window);
        }
    }

    /// Sesiones indexadas con su grupo y estado. Las de carpetas ignoradas
    /// no aparecen. Fijadas primero; dentro de cada bloque, la más reciente.
    pub fn rows(&self, live: &[LiveRow]) -> Result<Vec<Row>> {
        let live_by_key: HashMap<(&str, &str), &LiveRow> =
            live.iter().map(|l| ((l.agent.as_str(), l.id.as_str()), l)).collect();
        let pending: HashSet<(String, String)> =
            self.store.restore_set()?.into_iter().map(|r| (r.agent, r.id)).collect();
        let tasks = self.store.task_marks()?;
        // Por su sesión o, mientras no se sepa cuál es, por su panel.
        let task_of = |tag: &str, live: Option<&LiveRow>| {
            let window = live.and_then(|l| l.window);
            tasks.iter().rev().find(|t| match &t.session {
                Some(session) => session == tag,
                None => !t.state.finished() && t.window.is_some() && t.window == window,
            })
        };
        let mut rows: Vec<Row> = self
            .store
            .sessions()?
            .into_iter()
            .filter_map(|s| {
                let group = self.resolver.resolve(&s.meta.cwd)?;
                let live =
                    live_by_key.get(&(s.meta.agent.as_str(), s.meta.id.as_str())).copied().cloned();
                let pending =
                    live.is_none() && pending.contains(&(s.meta.agent.clone(), s.meta.id.clone()));
                let task = task_of(&s.meta.tag(), live.as_ref());
                let mut meta = s.meta;
                // Su primer mensaje es el encargo entero: dice más el título.
                if let Some(task) = task {
                    meta.title = task.title.clone();
                }
                let task = task.map(RowTask::of);
                let (pinned, hidden) = (s.pinned, s.hidden);
                Some(Row { meta, group, pinned, hidden, live, pending, task })
            })
            .collect();
        // Una tarea recién abierta todavía no está en el índice, y puede
        // estar esperando un permiso: se tiene que ver ya.
        for task in tasks.iter().filter(|t| t.state == TaskState::Running && t.window.is_some()) {
            // Sin sesión todavía: el agente pregunta algo antes de empezar,
            // como si confías en la carpeta. Es cuando más falta hace verla.
            let unstarted = || LiveRow {
                agent: task.agent.clone(),
                id: format!("{UNSTARTED}{}", task.id),
                pid: task.window.map_or(0, |w| w.host_pid),
                cwd: task.dir.clone(),
                status: STATUS_UNKNOWN.into(),
                window: task.window,
                last_seen: now_ms(),
            };
            let l =
                &live.iter().find(|l| l.window == task.window).cloned().unwrap_or_else(unstarted);
            if l.id.starts_with(UNSTARTED) && !proc::alive(l.pid) {
                continue;
            }
            let Some(group) = self.resolver.resolve(&l.cwd) else { continue };
            if rows.iter().any(|r| r.meta.agent == l.agent && r.meta.id == l.id) {
                continue;
            }
            let mut row = Row::unindexed(l, group, now_ms());
            row.meta.title = task.title.clone();
            row.task = Some(RowTask::of(task));
            rows.push(row);
        }
        rows.sort_by_key(|r| (!r.pinned, std::cmp::Reverse(r.meta.last_active)));
        Ok(rows)
    }

    /// Comando final para la terminal. Con `launch_via_shell` el agente corre
    /// dentro de tu shell interactiva (mismo entorno que a mano) y al salir
    /// queda la shell abierta en la carpeta.
    pub fn terminal_argv(&self, cmd: &AgentCommand) -> Vec<String> {
        if !self.cfg.terminal.launch_via_shell {
            // La terminal no tiene por qué compartir nuestro PATH: se le pasa
            // la ruta completa del ejecutable.
            let mut argv = cmd.argv.clone();
            if let Some(path) = argv.first().and_then(|bin| which(bin)) {
                argv[0] = path.to_string_lossy().into_owned();
            }
            return argv;
        }
        shell::wrap(&cmd.argv, &shell::pick(&self.cfg.terminal.shell))
    }

    fn launch(
        &self,
        cmd: &AgentCommand,
        binary: &str,
        title: String,
        tag: Option<String>,
        focus: bool,
    ) -> Result<Option<WindowRef>> {
        if which(binary).is_none() {
            bail!("no encuentro `{binary}` en PATH");
        }
        if !cmd.cwd.is_dir() {
            bail!("la carpeta ya no existe: {}", cmd.cwd.display());
        }
        let req = OpenRequest {
            cwd: cmd.cwd.clone(),
            argv: self.terminal_argv(cmd),
            title,
            group: self.resolver.resolve(&cmd.cwd),
            tag,
            placement: self.cfg.terminal.placement,
            // Solo dentro de la ventana de mando: ahí abrir varias a la vez
            // no debe sacarte del panel.
            keep_focus: !focus && self.in_app(),
            env: Vec::new(),
        };
        let window = self.host.open(&req).context("no se pudo abrir la ventana")?;
        if let Some(window) = window {
            self.auto_side(window);
            if focus && self.unseen_pane(window) {
                self.show_window().context(
                    "la sesión quedó abierta, pero no pude abrir la ventana de mando \
                     (prueba `mando ventana`)",
                )?;
            }
        }
        Ok(window)
    }

    /// Si esa ventana es un panel embebido y no hay ventana de mando abierta
    /// que lo muestre.
    fn unseen_pane(&self, window: WindowRef) -> bool {
        let panes = mando_hosts::panes::PaneHost::new();
        panes.owns(window) && panes.ui().is_none()
    }

    /// Si las sesiones viven todas en la ventana de mando.
    pub fn in_app(&self) -> bool {
        self.cfg.terminal.placement == Placement::App
    }

    /// Enfoca la sesión si está viva; si no, la reanuda.
    ///
    /// Con todo en la ventana de mando, una sesión viva en otra ventana de
    /// la misma terminal se trae moviendo su pestaña. Si está en otra
    /// terminal no se toca y se devuelve [`Opened::Elsewhere`].
    pub fn open(&self, row: &Row) -> Result<Opened> {
        self.open_with(row, true)
    }

    /// Lo mismo sin quitarle el foco a lo que lo tiene, para abrir varias.
    pub fn open_quietly(&self, row: &Row) -> Result<Opened> {
        self.open_with(row, false)
    }

    fn open_with(&self, row: &Row, focus: bool) -> Result<Opened> {
        let Some(live) = &row.live else {
            self.resume(row, focus)?;
            return Ok(Opened::Resumed);
        };
        if !self.in_app() {
            self.go(row)?;
            return Ok(Opened::Focused);
        }
        let gathered = match live.window {
            Some(window) => self.host.gather(window)?,
            None => Gathered::Elsewhere,
        };
        if gathered == Gathered::Elsewhere {
            return Ok(Opened::Elsewhere);
        }
        self.go(row)?;
        Ok(if gathered == Gathered::Moved { Opened::Moved } else { Opened::Focused })
    }

    fn resume(&self, row: &Row, focus: bool) -> Result<()> {
        let adapter = self.adapter(&row.meta.agent)?;
        let cmd = adapter.resume_command(&row.meta);
        let title = format!("{} · {}", row.project(), row.meta.title);
        self.launch(&cmd, adapter.binary(), title, Some(row.meta.tag()), focus)?;
        Ok(())
    }

    /// Lleva el foco a donde está la sesión, sin moverla.
    pub fn go(&self, row: &Row) -> Result<()> {
        let Some(live) = &row.live else {
            bail!("esa sesión no está abierta");
        };
        let Some(window) = live.window else {
            bail!("ya está abierta en otra terminal (pid {})", live.pid);
        };
        match self.host.focus(window) {
            // Embebida y sin ventana que la muestre: se abre, y arranca
            // mostrando lo último que se pidió.
            Err(_) if self.unseen_pane(window) => self.show_window()?,
            other => other?,
        }
        self.auto_side(window);
        Ok(())
    }

    /// Trae a la ventana de mando una sesión abierta en otra terminal: la
    /// cierra allá y la reanuda aquí. Lo que el agente estuviera haciendo en
    /// ese momento se corta, así que solo se llama cuando la persona lo pide.
    pub fn bring(&self, row: &Row) -> Result<()> {
        if let Some(live) = &row.live {
            self.close_live(live, self.adapter(&row.meta.agent)?)?;
        }
        self.resume(row, true)
    }

    /// Cierra una sesión viva y espera a que su proceso termine.
    fn close_live(&self, live: &LiveRow, adapter: &dyn AgentAdapter) -> Result<()> {
        // Una ventana que abrió mando se cierra entera. En una que abriste
        // tú solo se termina el agente, y queda tu shell como estaba.
        let ours = live.window.is_some_and(|window| {
            let windows = self.host.list().unwrap_or_default();
            windows.iter().any(|w| w.window == window && w.tag.is_some())
        });
        let closed = ours && live.window.is_some_and(|window| self.host.close(window).is_ok());
        if !closed {
            // Entre la lectura y este momento el pid pudo pasar a otro
            // proceso: solo se le pide terminar si sigue siendo el agente.
            let still_the_agent = proc::info(live.pid)
                .is_some_and(|info| adapter.owns_process(&info.comm, &info.argv));
            if !still_the_agent {
                bail!("el proceso {} ya no es una sesión de {}", live.pid, adapter.name());
            }
            let asked =
                proc::ask_to_end(live.pid).context("no se pudo pedir al proceso que termine")?;
            if !asked {
                bail!("no se pudo pedir al proceso {} que termine", live.pid);
            }
        }
        let asked_at = Instant::now();
        while proc::alive(live.pid) {
            if asked_at.elapsed() >= CLOSE_WAIT {
                bail!(
                    "la sesión no terminó (pid {}): ciérrala donde está y vuelve a intentarlo",
                    live.pid
                );
            }
            std::thread::sleep(CLOSE_POLL);
        }
        Ok(())
    }

    /// Trae al frente el panel de la ventana de mando. Si se cerró, lo abre
    /// en esa ventana; y si no hay ventana de mando, crea una.
    pub fn show_home(&self) -> Result<()> {
        if let Some(panel) = self.host.list().unwrap_or_default().into_iter().find(|w| w.home) {
            return self.host.focus(panel.window);
        }
        let exe = own_exe()?;
        let req = OpenRequest {
            cwd: home(),
            argv: vec![exe.to_string_lossy().into_owned()],
            title: app_title(),
            group: None,
            tag: None,
            placement: Placement::App,
            keep_focus: false,
            env: Vec::new(),
        };
        if let Some(window) = self.host.open(&req).context("no se pudo abrir el panel")? {
            // kitty ya la dejó activa; falta traerla al frente del escritorio.
            let _ = self.host.focus(window);
        }
        Ok(())
    }

    /// Trae al frente la ventana única (la de las sesiones embebidas). Si no
    /// hay una abierta, la abre en una ventana de la terminal de fuera.
    pub fn show_window(&self) -> Result<()> {
        if let Some(ui) = mando_hosts::panes::PaneHost::new().ui() {
            return match ui.outer {
                Some(outer) => self.host.focus(outer),
                None => bail!(
                    "la ventana de mando ya está abierta (proceso {}), en una terminal \
                     que no sé traer al frente",
                    ui.pid
                ),
            };
        }
        let exe = own_exe()?;
        let req = OpenRequest {
            cwd: home(),
            argv: vec![exe.to_string_lossy().into_owned(), "ventana".into()],
            title: app_title(),
            group: None,
            tag: None,
            placement: Placement::App,
            keep_focus: false,
            env: Vec::new(),
        };
        if let Some(window) = self.host.open_outer(&req).context("no se pudo abrir la ventana")? {
            let _ = self.host.focus(window);
        }
        Ok(())
    }

    /// Con todo en la ventana de mando hay un solo panel. Si esa ventana ya
    /// existe y este proceso no corre en ella, trae su panel al frente (lo
    /// abre ahí si se había cerrado) y devuelve `true`: no hay que abrir
    /// otro panel aquí.
    pub fn redirect_to_app(&self) -> Result<bool> {
        if !self.in_app() {
            return Ok(false);
        }
        let windows = self.host.list().unwrap_or_default();
        let own = self.host.own_window();
        if let Some(panel) = windows.iter().find(|w| w.home && Some(w.window) != own) {
            self.host.focus(panel.window)?;
            return Ok(true);
        }
        let os_window = |w: &HostWindow| (w.window.host_pid, w.os_window_id);
        let own_os = own.and_then(|own| windows.iter().find(|w| w.window == own)).map(os_window);
        let app: Vec<(u32, u64)> = windows.iter().filter(|w| w.app).map(os_window).collect();
        if app.is_empty() || own_os.is_some_and(|own_os| app.contains(&own_os)) {
            return Ok(false);
        }
        self.show_home()?;
        Ok(true)
    }

    /// Sesión nueva de un agente en una carpeta.
    /// El agente que sigue a `current` entre los instalados, en el orden en
    /// que se muestran; después del último vuelve al primero.
    pub fn next_agent(&self, current: &str) -> String {
        let installed: Vec<&str> = self
            .adapters
            .iter()
            .filter(|adapter| which(adapter.binary()).is_some())
            .map(|adapter| adapter.id())
            .collect();
        let next = match installed.iter().position(|id| *id == current) {
            Some(at) => installed.get((at + 1) % installed.len()),
            None => installed.first(),
        };
        next.copied().unwrap_or(current).to_string()
    }

    /// Si se puede cerrar sin cortar nada: su agente dice que está quieto
    /// ahora mismo y no le queda nada en marcha. Del que no lo dice, no se
    /// sabe.
    pub fn at_rest(&self, row: &Row) -> bool {
        let same = |l: &&LiveRow| l.agent == row.meta.agent && l.id == row.meta.id;
        let live = self.sync_live().unwrap_or_default();
        if !live.iter().find(same).is_some_and(|l| l.status == STATUS_IDLE) {
            return false;
        }
        let doing = self.adapter(&row.meta.agent).ok().and_then(|a| a.activity(&row.meta.source));
        doing.is_none_or(|a| a.running.is_empty() && a.agents.is_empty())
    }

    pub fn new_session(&self, cwd: &Path, agent: &str) -> Result<()> {
        let adapter = self.adapter(agent)?;
        let cmd = adapter.new_command(cwd);
        let title = format!("{} · {}", project_name(cwd), adapter.name());
        self.launch(&cmd, adapter.binary(), title, None, true)?;
        Ok(())
    }
}

/// Busca una sesión por id, prefijo de id o `agente:prefijo`.
pub fn find<'a>(rows: &'a [Row], reference: &str) -> Result<&'a Row> {
    let (agent, id) = match reference.split_once(':') {
        Some((agent, id)) => (Some(agent), id),
        None => (None, reference),
    };
    if id.is_empty() {
        bail!("referencia de sesión vacía");
    }
    let matches: Vec<&Row> = rows
        .iter()
        .filter(|r| agent.is_none_or(|a| r.meta.agent == a) && r.meta.id.starts_with(id))
        .collect();
    match matches.as_slice() {
        [] => bail!("ninguna sesión coincide con `{reference}`"),
        [one] => Ok(one),
        many => match many.iter().find(|r| r.meta.id == id) {
            Some(exact) => Ok(exact),
            None => bail!(
                "`{reference}` coincide con {} sesiones; usa más caracteres del id",
                many.len()
            ),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mando_core::store::sample_session;

    fn row(agent: &str, id: &str) -> Row {
        Row {
            meta: sample_session(agent, id, "/p/x", 1),
            group: "g".into(),
            pinned: false,
            hidden: false,
            live: None,
            pending: false,
            task: None,
        }
    }

    /// Terminal de mentira: responde lo que se le configure y anota lo que
    /// se le pide.
    pub(crate) struct FakeHost {
        windows: Vec<HostWindow>,
        own: Option<WindowRef>,
        gathered: Gathered,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        /// Lo que se ve en la pantalla de cualquier ventana.
        screen: Screen,
        /// Lo que se escribe aparece en la pantalla, como en la entrada de un
        /// agente; sin eco es como escribirle a un diálogo que no lo toma.
        echo: bool,
    }

    impl TerminalHost for FakeHost {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn control(&self) -> mando_core::host::Control {
            mando_core::host::Control::Full
        }
        fn own_window(&self) -> Option<WindowRef> {
            self.own
        }
        fn gather(&self, window: WindowRef) -> Result<Gathered> {
            self.note(format!("gather {}", window.window_id));
            Ok(self.gathered)
        }
        fn resize_side(&self, side: WindowRef, columns: u16) -> Result<()> {
            self.note(format!("resize {} {columns}", side.window_id));
            Ok(())
        }
        fn open(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
            self.note(format!("open {:?} {}", req.placement, req.title));
            Ok(None)
        }
        fn list(&self) -> Result<Vec<HostWindow>> {
            Ok(self.windows.clone())
        }
        fn focus(&self, window: WindowRef) -> Result<()> {
            self.note(format!("focus {}", window.window_id));
            Ok(())
        }
        fn send_text(&self, window: WindowRef, text: &str) -> Result<()> {
            self.note(format!("send {} {text:?}", window.window_id));
            if let (true, Ok(mut screen)) = (self.echo, self.screen.lock()) {
                screen.push_str(text);
            }
            Ok(())
        }
        fn read_text(&self, _: WindowRef, _: bool) -> Result<String> {
            Ok(self.screen.lock().map(|screen| screen.clone()).unwrap_or_default())
        }
        fn close(&self, window: WindowRef) -> Result<()> {
            self.note(format!("close {}", window.window_id));
            Ok(())
        }
    }

    impl FakeHost {
        fn note(&self, call: String) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
        }
    }

    const KITTY: u32 = 9;

    pub(crate) fn window(id: u64) -> WindowRef {
        WindowRef { host_pid: KITTY, window_id: id }
    }

    /// Una ventana en la ventana del sistema `os`, con la marca que se diga.
    pub(crate) fn host_window(id: u64, os: u64, home: bool, app: bool) -> HostWindow {
        HostWindow {
            window: window(id),
            tab_id: id,
            os_window_id: os,
            title: String::new(),
            cwd: PathBuf::from("/p"),
            tag: None,
            group: None,
            focused: false,
            active: false,
            columns: 80,
            pid: 0,
            side_of: None,
            foreign: false,
            home,
            app,
        }
    }

    pub(crate) type Calls = std::sync::Arc<std::sync::Mutex<Vec<String>>>;
    pub(crate) type Screen = std::sync::Arc<std::sync::Mutex<String>>;

    pub(crate) fn app_with(
        placement: Placement,
        windows: Vec<HostWindow>,
        own: Option<WindowRef>,
        gathered: Gathered,
    ) -> (App, Calls) {
        let (app, calls, _) = app_typing(placement, windows, own, gathered, true);
        (app, calls)
    }

    /// Lo mismo, con la pantalla de la terminal a mano y diciendo si lo que
    /// se escribe aparece en ella.
    pub(crate) fn app_typing(
        placement: Placement,
        windows: Vec<HostWindow>,
        own: Option<WindowRef>,
        gathered: Gathered,
        echo: bool,
    ) -> (App, Calls, Screen) {
        let calls = Calls::default();
        let screen = Screen::default();
        let mut cfg = Config::default();
        cfg.terminal.placement = placement;
        let host =
            FakeHost { windows, own, gathered, calls: calls.clone(), screen: screen.clone(), echo };
        let app = App {
            resolver: GroupResolver::new(&cfg, Vec::new()).unwrap(),
            cfg,
            store: Store::in_memory().unwrap(),
            adapters: Vec::new(),
            host: Box::new(host),
        };
        (app, calls, screen)
    }

    pub(crate) fn taken(calls: &Calls) -> Vec<String> {
        std::mem::take(&mut *calls.lock().unwrap())
    }

    fn live_row(window_id: Option<u64>) -> Row {
        let mut r = row("claude", "abc");
        r.live = Some(LiveRow {
            agent: "claude".into(),
            id: "abc".into(),
            pid: 1,
            cwd: "/p/x".into(),
            status: "idle".into(),
            window: window_id.map(window),
            last_seen: 0,
        });
        r
    }

    #[test]
    fn a_replaced_binary_is_found_where_the_new_one_is() {
        let dir = std::env::temp_dir().join(format!("mando-exe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (new, gone) = (dir.join("mando"), dir.join("mando (deleted)"));
        std::fs::write(&new, "").unwrap();
        // Actualizado mientras corría: vale el archivo nuevo.
        assert_eq!(replaced_exe(&gone), Some(new.clone()));
        // Uno que sigue en su sitio no se toca.
        assert_eq!(replaced_exe(&new), None);
        // Si de verdad existe un archivo con ese nombre, es ese.
        std::fs::write(&gone, "").unwrap();
        assert_eq!(replaced_exe(&gone), None);
        // Borrado sin reemplazo: no hay a dónde ir.
        std::fs::remove_file(&gone).unwrap();
        std::fs::remove_file(&new).unwrap();
        assert_eq!(replaced_exe(&gone), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_side_width_someone_chose_wins_over_the_configured_one() {
        let (app, _) = app_with(Placement::Tab, Vec::new(), None, Gathered::Here);
        assert_eq!(app.side_width(), app.cfg.terminal.sidebar_width);
        assert!(app.set_side_width(42).unwrap());
        assert_eq!(app.side_width(), 42);
        // Un ancho absurdo (un arrastre accidental) no se guarda.
        assert!(!app.set_side_width(3).unwrap());
        assert!(!app.set_side_width(400).unwrap());
        assert_eq!(app.side_width(), 42);
    }

    #[test]
    fn in_the_app_an_open_session_comes_over_or_is_left_alone() {
        let open = |placement, gathered, window| {
            let (app, calls) = app_with(placement, Vec::new(), None, gathered);
            (app.open(&live_row(window)).unwrap(), taken(&calls))
        };
        // Ya está en la ventana de mando: solo se cambia de pestaña.
        let (opened, calls) = open(Placement::App, Gathered::Here, Some(4));
        assert_eq!((opened, calls), (Opened::Focused, vec!["gather 4".into(), "focus 4".into()]));
        // Estaba en otra ventana del mismo kitty: se movió y se enfoca.
        let (opened, calls) = open(Placement::App, Gathered::Moved, Some(4));
        assert_eq!((opened, calls), (Opened::Moved, vec!["gather 4".into(), "focus 4".into()]));
        // En otra terminal no se toca nada: ni foco ni cierre.
        let (opened, calls) = open(Placement::App, Gathered::Elsewhere, Some(4));
        assert_eq!((opened, calls), (Opened::Elsewhere, vec!["gather 4".to_string()]));
        // Sin saber en qué ventana está, tampoco.
        let (opened, calls) = open(Placement::App, Gathered::Here, None);
        assert_eq!((opened, calls), (Opened::Elsewhere, Vec::<String>::new()));
        // En los otros modos enfocar es ir a donde esté, como siempre.
        let (opened, calls) = open(Placement::GroupWindow, Gathered::Elsewhere, Some(4));
        assert_eq!((opened, calls), (Opened::Focused, vec!["focus 4".to_string()]));
    }

    #[test]
    fn there_is_one_panel_per_app_window() {
        let redirect = |placement, windows: Vec<HostWindow>, own: Option<u64>| {
            let (app, calls) = app_with(placement, windows, own.map(window), Gathered::Here);
            (app.redirect_to_app().unwrap(), taken(&calls))
        };
        let none = Vec::<String>::new();
        // Nada abierto todavía: este panel es el primero.
        assert_eq!(
            redirect(Placement::App, vec![host_window(1, 1, false, false)], Some(1)),
            (false, none.clone())
        );
        // Ya hay un panel en otra ventana: se va a ese.
        let windows = vec![host_window(1, 1, false, false), host_window(7, 2, true, true)];
        assert_eq!(
            redirect(Placement::App, windows.clone(), Some(1)),
            (true, vec!["focus 7".to_string()])
        );
        // El panel soy yo: no hay a dónde ir.
        assert_eq!(redirect(Placement::App, windows.clone(), Some(7)), (false, none.clone()));
        // Fuera de este modo cada panel es independiente.
        assert_eq!(redirect(Placement::GroupWindow, windows, Some(1)), (false, none.clone()));
        // La ventana de mando sigue con sus consolas pero sin panel, y este
        // proceso corre en otra: se abre el panel allá.
        let consoles = vec![host_window(1, 1, false, false), host_window(5, 2, false, true)];
        assert_eq!(
            redirect(Placement::App, consoles.clone(), Some(1)),
            (true, vec!["open App mando".to_string()])
        );
        // Lo mismo desde en otra terminal.
        assert_eq!(
            redirect(Placement::App, consoles.clone(), None),
            (true, vec!["open App mando".to_string()])
        );
        // Si corre en la propia ventana de mando, se queda: es su panel.
        let mut inside = consoles;
        inside.push(host_window(6, 2, false, true));
        assert_eq!(redirect(Placement::App, inside, Some(6)), (false, none));
    }

    #[test]
    fn finds_by_prefix_agent_and_exact_id() {
        let rows = [
            row("claude", "abc123"),
            row("claude", "abd999"),
            row("codex", "abc777"),
            row("codex", "ab"),
        ];
        assert_eq!(find(&rows, "abd").unwrap().meta.id, "abd999");
        assert_eq!(find(&rows, "codex:abc").unwrap().meta.id, "abc777");
        // Un id exacto gana aunque también sea prefijo de otros.
        assert_eq!(find(&rows, "ab").unwrap().meta.id, "ab");
        assert!(find(&rows, "abc").unwrap_err().to_string().contains("2 sesiones"));
        assert!(find(&rows, "zzz").is_err());
        assert!(find(&rows, "claude:").is_err());
    }

    #[test]
    fn project_is_the_last_folder() {
        assert_eq!(project_name(Path::new("/p/segundo/andes-cl")), "andes-cl");
        assert_eq!(project_name(Path::new("/")), "/");
    }
}
