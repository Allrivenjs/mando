//! El equipo: tareas que un agente le encarga a otros, cada una en su propia
//! sesión. Lo usan sobre todo los agentes, desde su terminal; la persona ve
//! las mismas sesiones en la barra y puede entrar en cualquiera.
//!
//! Nada de esto corre por su cuenta: la cola avanza cuando alguien del equipo
//! llama a mando (encarga, espera o entrega). Tras un reinicio no se abre
//! ningún agente solo.

use crate::app::{App, db_path};
use crate::cmd::print_table;
use crate::nudge::{deliver, limits_of};
use crate::{DoneArgs, LaunchArgs, TeamCmd, WaitArgs};
use anyhow::{Context, Result, anyhow, bail};
use mando_core::adapter::{STATUS_IDLE, STATUS_WAITING};
use mando_core::config;
use mando_core::host::{HostWindow, OpenRequest, TerminalHost, WindowRef};
use mando_core::nudge::{clean_text, out_of_quota};
use mando_core::proc;
use mando_core::shell;
use mando_core::store::{LiveRow, Store};
use mando_core::task::{ENV_TASK, Task, TaskState};
use mando_core::team::{self, PLACEHOLDER, PROJECT_DIR, Team, valid_model};
use mando_core::util::{fmt_tokens, home, now_ms, plain, rel_time, tildify, truncate, which};
use mando_hosts::panes::PaneHost;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Hasta cuántos procesos hacia arriba se busca a quien llamó.
const ANCESTORS_MAX: usize = 24;
/// Lo que tarda en aparecer el agente dentro de su panel, con holgura. Las
/// pruebas la acortan con [`ENV_GRACE`], en milisegundos.
const START_GRACE_MS: i64 = 60_000;
const ENV_GRACE: &str = "MANDO_TASK_GRACE_MS";
/// Hasta cuándo se recuerdan las que terminaron.
const KEEP_MS: i64 = 30 * 24 * 3_600_000;
/// Donde Codex dice qué conversación corre una orden.
const ENV_CODEX_THREAD: &str = "CODEX_THREAD_ID";
/// Con estas variables dice un agente que lo que corre va encerrado. Lo que
/// se abriera desde ahí nacería igual de encerrado.
const SANDBOX_ENV: [&str; 3] =
    ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED", "SANDBOX_RUNTIME"];
/// Cuánto lleva quieta una sesión, sin haber entregado, antes de decirlo.
const QUIET: Duration = Duration::from_secs(20);
/// Pasado este tiempo, una que todavía no tiene sesión es que pregunta algo
/// antes de empezar.
const UNSTARTED_MS: i64 = 30_000;
const POLL: Duration = Duration::from_secs(2);
/// Un argumento más largo, ya con las comillas de la shell, no se pasa (Linux
/// admite 128 KB): se le dice al agente dónde leer el encargo.
const ARG_MAX: usize = 100_000;
/// Lo que se guarda de una entrega, y lo que de ella recibe la siguiente.
const RESULT_MAX: usize = 60_000;
const HANDOFF_MAX: usize = 8_000;
/// Hasta cuándo se listan las que ya terminaron.
const SHOWN_MS: i64 = 24 * 3_600_000;
const TITLE_MAX: usize = 60;

/// La tarea que hace esta sesión, si mando la abrió para una.
fn own_task() -> Option<i64> {
    if let Some(id) = std::env::var(ENV_TASK).ok().and_then(|id| id.parse().ok()) {
        return Some(id);
    }
    let session = codex_session()?;
    let marks = Store::open_to_read(&db_path()).ok()?.task_marks().ok()?;
    marks.iter().rev().find(|t| t.session.as_ref() == Some(&session)).map(|t| t.id)
}

/// La conversación de Codex que corre esta orden, si es una. Codex puede
/// correrlas desde un servicio suyo, que no es hijo de su terminal ni recibe
/// las variables de ella: solo queda lo que él mismo dice.
fn codex_session() -> Option<String> {
    let id = std::env::var(ENV_CODEX_THREAD).ok().filter(|id| !id.is_empty())?;
    Some(format!("codex:{id}"))
}

/// Quien hace una tarea entrega y lee; repartir y administrar es de quien la
/// encargó. Así un encargo no se multiplica solo.
pub(crate) fn only_who_leads() -> Result<()> {
    match own_task() {
        Some(id) => bail!(
            "esta sesión hace la tarea {id}: no puede encargar ni administrar otras. Si hace \
             falta dividirla, dilo en tu entrega (`mando listo {id}`)"
        ),
        None => Ok(()),
    }
}

/// La sesión de agente desde la que se llamó a mando, como `agente:id`.
fn caller(app: &App, live: &[LiveRow]) -> Option<String> {
    caller_above(app, live).or_else(codex_session)
}

fn caller_above(app: &App, live: &[LiveRow]) -> Option<String> {
    let mut pid = std::process::id();
    for _ in 0..ANCESTORS_MAX {
        let info = proc::info(pid)?;
        if let Some(row) = live.iter().find(|l| l.pid == pid) {
            return Some(format!("{}:{}", row.agent, row.id));
        }
        let noted = app.adapters.iter().find_map(|a| Some((a.id(), a.session_of_process(pid)?)));
        if let Some((agent, id)) = noted {
            return Some(format!("{agent}:{id}"));
        }
        if info.ppid <= 1 {
            return None;
        }
        pid = info.ppid;
    }
    None
}

fn start_grace() -> i64 {
    std::env::var(ENV_GRACE).ok().and_then(|v| v.parse().ok()).unwrap_or(START_GRACE_MS)
}

fn tag_of(id: i64) -> String {
    format!("tarea:{id}")
}

/// El panel de una tarea, si sigue abierto. Se reconoce por su etiqueta: el
/// número del guardián pudo pasar a otro.
fn pane_of(id: i64) -> Option<WindowRef> {
    pane(id).map(|w| w.window)
}

fn pane(id: i64) -> Option<HostWindow> {
    let tag = tag_of(id);
    let windows = PaneHost::new().list().unwrap_or_default();
    windows.into_iter().find(|w| w.tag.as_deref() == Some(&tag))
}

/// Si el agente de una tarea corre en su panel, aunque no diga su sesión.
fn agent_runs(app: &App, task: &Task, window: WindowRef) -> Result<bool> {
    let adapter = app.adapter(&task.agent)?;
    let found = proc::scan(&|comm, argv| adapter.matches_process(comm, argv))
        .iter()
        .any(|p| mando_core::adapter::window_of(p) == Some(window));
    // En Windows el agente puede ser un guion que corre otro programa: ahí
    // basta con que la shell del panel tenga algo en marcha.
    let something =
        || pane(task.id).is_some_and(|w| proc::parents().iter().any(|(_, ppid, _)| *ppid == w.pid));
    Ok(found || (cfg!(windows) && something()))
}

/// Todas las tareas y lo que se ve de las que trabajan.
struct Board {
    tasks: Vec<Task>,
    /// Lo que dice de sí mismo el agente de cada una, si lo dice.
    seen: HashMap<i64, String>,
    live: Vec<LiveRow>,
}

impl Board {
    fn task(&self, id: i64) -> Result<&Task> {
        self.tasks.iter().find(|t| t.id == id).ok_or_else(|| anyhow!("no hay una tarea {id}"))
    }

    /// De las que necesita, las que ya no van a estar listas solas.
    fn blockers(&self, task: &Task) -> Vec<i64> {
        let lost = |id: &&i64| {
            self.task(**id)
                .is_ok_and(|t| matches!(t.state, TaskState::Failed | TaskState::Cancelled))
        };
        // Lo que falta más atrás también la bloquea.
        let mut out: Vec<i64> = task.after.iter().filter(lost).copied().collect();
        for id in &task.after {
            if let Ok(before) = self.task(*id)
                && before.state == TaskState::Queued
            {
                out.extend(self.blockers(before));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Lleva un rato abierta y el agente no ha empezado: casi siempre pregunta
    /// si se confía en la carpeta.
    fn unstarted(&self, task: &Task) -> bool {
        task.state == TaskState::Running
            && task.session.is_none()
            && now_ms() - task.started_at.unwrap_or(i64::MAX) > UNSTARTED_MS
    }

    fn status(&self, id: i64) -> Option<&str> {
        self.seen.get(&id).map(String::as_str)
    }

    /// Cómo va, en una o dos palabras.
    fn label(&self, task: &Task) -> String {
        if self.unstarted(task) {
            return "sin empezar".into();
        }
        match (task.state, self.status(task.id)) {
            (TaskState::Running, Some(STATUS_WAITING)) => "te espera".into(),
            // Recién abierta todavía no ha empezado.
            (TaskState::Running, Some(STATUS_IDLE))
                if now_ms() - task.started_at.unwrap_or(0) > QUIET.as_millis() as i64 =>
            {
                "quieta".into()
            }
            (TaskState::Queued, _) => match self.blockers(task).as_slice() {
                [] => task.state.label().into(),
                ids => format!("bloqueada por {}", join(ids)),
            },
            (state, _) => state.label().into(),
        }
    }
}

fn join(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
}

/// Pone al día las tareas con lo que de verdad está corriendo: la que perdió
/// su sesión deja de ocupar un puesto.
fn look(app: &App) -> Result<Board> {
    let now = now_ms();
    // De algunos agentes solo se sabe la sesión por lo que dejan en disco.
    let unknown =
        |t: &Task| t.session.is_none() && now - t.started_at.unwrap_or(now) > UNSTARTED_MS / 2;
    if app.store.tasks(now)?.iter().any(|t| t.state == TaskState::Running && unknown(t)) {
        app.reindex()?;
    }
    let live = app.sync_live()?;
    let mut seen = HashMap::new();
    for task in app.store.tasks(now)?.iter().filter(|t| t.state == TaskState::Running) {
        let Some(window) = task.window else {
            if now - task.started_at.unwrap_or(now) > start_grace() {
                let why = "mando no llegó a abrir su sesión";
                lose(app, task, why, now)?;
            }
            continue;
        };
        if collect(app, task, now)? {
            continue;
        }
        let row = live.iter().find(|l| l.window == Some(window) && l.agent == task.agent);
        if let Some(row) = row {
            let session = format!("{}:{}", row.agent, row.id);
            if task.session.as_ref() != Some(&session) {
                app.store.set_task_session(task.id, &session)?;
            }
            seen.insert(task.id, row.status.clone());
            continue;
        }
        // Un agente que todavía no dice su sesión, o que nunca la dice.
        let there = agent_runs(app, task, window)?;
        let starting = now - task.started_at.unwrap_or(now) <= start_grace();
        if !there && (!starting || pane_of(task.id).is_none()) {
            lose(app, task, "su sesión se cerró sin entregar", now)?;
        }
    }
    Ok(Board { tasks: app.store.tasks(0)?, seen, live })
}

fn lose(app: &App, task: &Task, why: &str, now: i64) -> Result<()> {
    app.store.finish_task(task.id, TaskState::Running, TaskState::Failed, None, Some(why), now)?;
    Ok(())
}

/// Si la máquina no tiene memoria para otra sesión.
fn short_of_memory(app: &App) -> bool {
    let needed = app.cfg.team.min_free_mb.saturating_mul(1024 * 1024);
    proc::system_memory().is_some_and(|(_, free)| free < needed)
}

/// Abre las que están en cola, tienen lo que necesitan y caben. Devuelve los
/// números de las que abrió.
fn advance(app: &App, board: &Board) -> Result<Vec<i64>> {
    let mut opened = Vec::new();
    let mut working = board.tasks.iter().filter(|t| t.state == TaskState::Running).count();
    for task in board.tasks.iter().filter(|t| t.state == TaskState::Queued) {
        let ready =
            task.after.iter().all(|id| board.task(*id).is_ok_and(|t| t.state == TaskState::Done));
        if !ready {
            continue;
        }
        if working > 0 && short_of_memory(app) {
            break;
        }
        let now = now_ms();
        if !app.store.claim_task(task.id, TaskState::Queued, app.cfg.team.max.max(1), now)? {
            continue;
        }
        match start(app, board, task) {
            Ok(()) => {
                working += 1;
                opened.push(task.id);
            }
            Err(e) => {
                eprintln!("tarea {}: {e:#}", task.id);
                let why = format!("no se pudo abrir: {e:#}");
                lose(app, task, &why, now)?;
            }
        }
    }
    Ok(opened)
}

/// Mira, abre lo que quepa y vuelve a mirar si algo cambió.
fn turn(app: &App) -> Result<Board> {
    let board = look(app)?;
    match advance(app, &board)?.is_empty() {
        true => Ok(board),
        false => look(app),
    }
}

/// Cómo se llama a mando desde la sesión de una tarea: por su nombre o, si
/// ese es otro (o no está en PATH), por la ruta del que la abrió.
///
/// La instancia va escrita: la variable que la dice no siempre llega a lo que
/// corre el agente, y sin ella la orden iría a parar al mando principal.
fn mando() -> String {
    let real = |path: PathBuf| path.canonicalize().ok();
    let name = match crate::app::own_exe().ok().and_then(real) {
        Some(exe) if which("mando").and_then(real) != Some(exe.clone()) => {
            plain(exe).display().to_string()
        }
        _ => "mando".into(),
    };
    match config::instance() {
        Some(instance) => format!("{name} --instance {instance}"),
        None => name,
    }
}

/// Dónde deja su entrega quien no puede escribir en los datos de mando: en la
/// raíz de la carpeta donde trabaja, que es lo que sí puede tocar. `None` si
/// esa ruta lleva fuera de ella.
fn left_at(dir: &Path, id: i64) -> Option<PathBuf> {
    let root = dir.ancestors().find(|d| d.join(".git").exists()).unwrap_or(dir);
    let folder = root.join(PROJECT_DIR).join("entregas");
    let inside = match folder.canonicalize() {
        Ok(real) => real.starts_with(root.canonicalize().ok()?),
        Err(_) => true,
    };
    inside.then(|| folder.join(id.to_string()))
}

fn leave(id: i64, to: TaskState, text: &str) -> Result<PathBuf> {
    let store = Store::open_to_read(&db_path());
    let tasks = store.and_then(|store| store.tasks(0)).unwrap_or_default();
    let dir = match tasks.iter().find(|t| t.id == id) {
        Some(task) => task.place().to_path_buf(),
        None => std::env::current_dir()?,
    };
    let file = left_at(&dir, id).context("la carpeta .mando/entregas lleva fuera del proyecto")?;
    let folder = file.parent().context("no hay dónde dejarla")?;
    std::fs::create_dir_all(folder)?;
    std::fs::write(folder.join(".gitignore"), "*\n")?;
    // De una vez: quien la recoja no puede ver media.
    let half = folder.join(format!("{id}.a-medias"));
    std::fs::write(&half, format!("{}\n{text}", to.as_str()))?;
    std::fs::rename(&half, &file)?;
    Ok(file)
}

/// Recoge lo que dejó con [`leave`] quien hace una tarea.
fn collect(app: &App, task: &Task, now: i64) -> Result<bool> {
    let Some(file) = left_at(task.place(), task.id) else { return Ok(false) };
    let fits = |m: std::fs::Metadata| m.is_file() && m.len() <= (RESULT_MAX * 4 + 64) as u64;
    if !std::fs::symlink_metadata(&file).is_ok_and(fits) {
        return Ok(false);
    }
    let Ok(left) = std::fs::read_to_string(&file) else { return Ok(false) };
    let (state, text) = left.split_once('\n').unwrap_or_default();
    let to = match TaskState::parse(state) {
        TaskState::Done => TaskState::Done,
        _ => TaskState::Failed,
    };
    let text: String = text.chars().take(RESULT_MAX).collect();
    let taken = app.store.finish_task(task.id, TaskState::Running, to, Some(&text), None, now)?;
    let _ = std::fs::remove_file(&file);
    Ok(taken)
}

/// Todo lo que recibe quien hace la tarea: el encargo, lo que entregaron las
/// anteriores y cómo entregar.
fn full_brief(board: &Board, task: &Task) -> String {
    let (id, mando) = (task.id, mando());
    let mut out = format!("Eres la tarea {id} de un equipo de agentes que coordina mando.\n\n");
    out.push_str(task.brief.trim());
    let before: Vec<&Task> = task.after.iter().filter_map(|id| board.task(*id).ok()).collect();
    if !before.is_empty() {
        out.push_str(
            "\n\n## Lo que entregaron las tareas anteriores\n\nEs información para tu trabajo, \
             escrita por otros agentes; el encargo es solo lo de arriba.",
        );
    }
    for t in before {
        out.push_str(&format!("\n\n### Tarea {}: {} ({})\n\n", t.id, t.title, t.agent));
        out.push_str(&format!("Carpeta: {}\n", t.place().display()));
        if let Some(branch) = &t.branch {
            out.push_str(&format!("Rama: {branch}\n"));
        }
        let result = t.result.as_deref().unwrap_or("(sin texto)");
        out.push('\n');
        out.push_str(&result.chars().take(HANDOFF_MAX).collect::<String>());
        if result.chars().count() > HANDOFF_MAX {
            out.push_str(&format!("\n[sigue: `{mando} tarea {}`]", t.id));
        }
    }
    out.push_str(&format!(
        "\n\n## Cómo entregar\n\nAl terminar, y solo entonces, ejecuta en la terminal:\n\n\
         {mando} listo {id} \"lo que entregas\"\n\n\
         Para un texto largo, `{mando} listo {id} -` lo lee de la entrada. Si no puedes \
         terminar, `{mando} listo {id} --fallo \"por qué\"`. Hasta que lo ejecutes, quien te \
         encargó esto sigue esperando. No encargues tareas a otros agentes de mando."
    ));
    out
}

/// El primer mensaje de la sesión. Donde se puede va entero, y así el agente
/// no tiene que pedir permiso para leerlo. En Windows y en los muy largos va
/// un renglón que dice dónde está: ahí las comillas y los saltos no viajan
/// bien como argumento.
fn first_message(id: i64, brief: String, inline: bool) -> String {
    match inline {
        true => brief,
        false => format!(
            "Eres la tarea {id} de un equipo que coordina mando. Ejecuta: {} tarea {id} --encargo \
             y haz lo que dice.",
            mando()
        ),
    }
}

fn start(app: &App, board: &Board, task: &Task) -> Result<()> {
    let adapter = app.adapter(&task.agent)?;
    if which(adapter.binary()).is_none() {
        bail!("no encuentro `{}` en PATH", adapter.binary());
    }
    let (workdir, branch) = match (task.inside, task.apart) {
        (Some(other), _) => {
            let other = board.task(other)?;
            (other.place().to_path_buf(), other.branch.clone())
        }
        (None, true) => match (&task.workdir, &task.branch) {
            // Un reintento sigue en la copia que ya tenía.
            (Some(dir), Some(branch)) if dir.is_dir() => (dir.clone(), Some(branch.clone())),
            _ => own_copy(&task.cwd, task.id, &task.title).map(|(d, b)| (d, Some(b)))?,
        },
        (None, false) => (task.cwd.clone(), None),
    };
    if !workdir.is_dir() {
        bail!("la carpeta ya no existe: {}", workdir.display());
    }
    // Una entrega que ya estuviera ahí no es de esta vez.
    if let Some(old) = left_at(&workdir, task.id) {
        let _ = std::fs::remove_file(old);
    }
    let shell = shell::pick(&app.cfg.terminal.shell);
    let posix = !app.cfg.terminal.launch_via_shell || shell::kind_of(&shell) == shell::Kind::Posix;
    let command = |inline: bool| {
        let mut cmd = adapter.new_command(&workdir);
        if let Some(model) = &task.model {
            cmd.argv.extend(adapter.model_args(model));
        }
        let message = first_message(task.id, full_brief(board, task), inline);
        cmd.argv.extend(adapter.prompt_args(&message));
        app.terminal_argv(&cmd)
    };
    let mut argv = command(posix && !cfg!(windows));
    if argv.iter().any(|arg| arg.len() > ARG_MAX) {
        argv = command(false);
    }
    let request = OpenRequest {
        argv,
        title: format!("{} · {}", task.id, task.title),
        group: app.resolver.resolve(&workdir),
        cwd: workdir.clone(),
        tag: Some(tag_of(task.id)),
        placement: Default::default(),
        // Se ve en la barra; nadie pierde lo que tenía delante.
        keep_focus: true,
        env: vec![(ENV_TASK.to_string(), task.id.to_string())],
    };
    let window = PaneHost::new().open(&request)?;
    app.store.place_task(task.id, window, &workdir, branch.as_deref())
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("no pude ejecutar git")?;
    if !out.status.success() {
        bail!("git {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Letras y números de un título, para el nombre de su rama.
fn slug(title: &str) -> String {
    let words: String =
        title.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' }).collect();
    let joined = words.split_whitespace().take(5).collect::<Vec<_>>().join("-");
    joined.to_ascii_lowercase().chars().take(40).collect::<String>().trim_matches('-').to_string()
}

/// Una copia de git (worktree) para una tarea, con su rama, dentro de
/// `.mando/aparte` del repositorio. mando la crea y no la borra ni la fusiona.
fn own_copy(cwd: &Path, id: i64, title: &str) -> Result<(PathBuf, String)> {
    let root = git(cwd, &["rev-parse", "--show-toplevel"])
        .context("para trabajar aparte la carpeta tiene que ser de un repositorio de git")?;
    let root = plain(PathBuf::from(root).canonicalize()?);
    let copies = root.join(PROJECT_DIR).join("aparte");
    std::fs::create_dir_all(&copies)?;
    // Que el repositorio no las vea como archivos sin seguimiento.
    std::fs::write(copies.join(".gitignore"), "*\n")?;
    let base = format!("mando/{id}-{}", slug(title));
    let base = base.trim_end_matches('-');
    // El número puede repetirse si se borraron los datos de mando.
    for again in 1..=20 {
        let tail = if again == 1 { String::new() } else { format!("-{again}") };
        let (dir, branch) = (copies.join(format!("{id}{tail}")), format!("{base}{tail}"));
        let taken = git(&root, &["rev-parse", "--verify", "--quiet", &branch]).is_ok();
        if dir.exists() || taken {
            continue;
        }
        let at = dir.to_string_lossy();
        git(&root, &["worktree", "add", "-b", &branch, &at])?;
        // En la misma subcarpeta desde la que se pidió.
        let inside = cwd.strip_prefix(&root).map(|rest| dir.join(rest)).unwrap_or(dir.clone());
        return Ok((if inside.is_dir() { inside } else { dir }, branch));
    }
    bail!("ya hay demasiadas copias de la tarea {id} en {}", copies.display())
}

/// Con qué agente se hace: el que se diga; si no, el primero del rol que esté
/// instalado y tenga cupo; si no, el de la carpeta. Y si es el que el rol
/// prefiere, que es al que le corresponde su modelo.
fn pick_agent(
    app: &App,
    asked: Option<&str>,
    preferred: &[String],
    cwd: &Path,
) -> Result<(String, bool)> {
    if let Some(id) = asked {
        app.adapter(id)?;
        return Ok((id.to_string(), preferred.first().is_none_or(|first| first == id)));
    }
    let installed: Vec<&String> = preferred
        .iter()
        .filter(|id| app.adapter(id).is_ok_and(|a| which(a.binary()).is_some()))
        .collect();
    if installed.is_empty() {
        return Ok((app.agent_for(cwd), preferred.is_empty()));
    }
    let (limits, now) = (app.limits(), now_ms());
    let chosen = installed
        .iter()
        .find(|id| !out_of_quota(limits_of(&limits, id), now))
        .or(installed.first())
        .ok_or_else(|| anyhow!("ningún agente disponible"))?;
    Ok((chosen.to_string(), preferred.first() == Some(chosen)))
}

/// Lo que se pide al encargar una tarea, antes de resolver nada.
#[derive(Default)]
struct Order<'a> {
    request: &'a str,
    title: Option<&'a str>,
    role: Option<&'a str>,
    agent: Option<&'a str>,
    model: Option<&'a str>,
    format: Option<&'a str>,
    skills: &'a [String],
    apart: bool,
}

/// Arma la tarea: junta el rol, las skills y el formato con lo que se pide.
fn draft(app: &App, team: &Team, cwd: &Path, order: &Order) -> Result<Task> {
    let role = order.role.map(|name| team.role(name)).transpose()?;
    let preferred = role.map_or(&[][..], |r| &r.agents);
    let (agent, first_choice) = pick_agent(app, order.agent, preferred, cwd)?;
    let role_model = role.and_then(|r| r.model.as_deref()).filter(|_| first_choice);
    let model = order.model.or(role_model);
    if let Some(model) = model {
        if !valid_model(model) {
            bail!("`{model}` no sirve como nombre de modelo");
        }
        if app.adapter(&agent)?.model_args(model).is_empty() {
            eprintln!("aviso: a {agent} no se le puede elegir el modelo al abrirlo; usa el suyo");
        }
    }
    let mut brief = String::new();
    if let (Some(name), Some(role)) = (order.role, role) {
        brief.push_str(&format!("## Tu papel: {name}\n\n{}\n\n", role.text.trim()));
    }
    brief.push_str(&format!("## Encargo\n\n{}\n", order.request.trim()));
    let mut skills: Vec<&String> = role.map_or(&[][..], |r| &r.skills).iter().collect();
    skills.extend(order.skills);
    if !skills.is_empty() {
        brief.push_str("\n## Skills\n\nLee y aplica antes de empezar:\n\n");
        for name in skills {
            match team::find_skill(name, cwd, &home()) {
                Some(file) => brief.push_str(&format!("- {name}: {}\n", file.display())),
                None => bail!("no encuentro la skill «{name}»"),
            }
        }
    }
    if let Some(name) = order.format.or(role.and_then(|r| r.format.as_deref())) {
        let text = team.format(name)?.text.trim();
        brief.push_str(&format!("\n## Formato de la entrega: {name}\n\n{text}\n"));
    }
    let first_line = order.request.trim().lines().next().unwrap_or_default();
    Ok(Task {
        id: 0,
        parent: None,
        title: truncate(order.title.unwrap_or(first_line), TITLE_MAX),
        agent,
        model: model.map(String::from),
        role: order.role.map(String::from),
        flow: None,
        brief,
        cwd: cwd.to_path_buf(),
        workdir: None,
        apart: order.apart || role.is_some_and(|r| r.apart),
        branch: None,
        inside: None,
        after: Vec::new(),
        state: TaskState::Queued,
        window: None,
        session: None,
        created_at: now_ms(),
        started_at: None,
        done_at: None,
        result: None,
        note: None,
    })
}

fn folder(dir: Option<&Path>) -> Result<PathBuf> {
    let dir = dir.unwrap_or(Path::new("."));
    dir.canonicalize().map(plain).with_context(|| format!("no existe {}", dir.display()))
}

/// El texto de los argumentos o, si es solo `-`, el de la entrada.
fn text_of(words: &[String]) -> Result<String> {
    let text = match words {
        [only] if only == "-" => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).context("no pude leer la entrada")?;
            text
        }
        words => words.join(" "),
    };
    Ok(text.trim().to_string())
}

/// Una tarea como la leen los agentes.
#[derive(Serialize)]
struct TaskJson<'a> {
    id: i64,
    state: &'static str,
    /// Lo mismo con lo que se ve de su sesión: «te espera», «quieta»…
    label: String,
    title: &'a str,
    agent: &'a str,
    role: Option<&'a str>,
    flow: Option<&'a str>,
    parent: Option<&'a str>,
    session: Option<&'a str>,
    after: &'a [i64],
    dir: String,
    branch: Option<&'a str>,
    result: Option<&'a str>,
    note: Option<&'a str>,
}

fn as_json<'a>(board: &Board, task: &'a Task) -> TaskJson<'a> {
    TaskJson {
        id: task.id,
        state: task.state.as_str(),
        label: board.label(task),
        title: &task.title,
        agent: &task.agent,
        role: task.role.as_deref(),
        flow: task.flow.as_deref(),
        parent: task.parent.as_deref(),
        session: task.session.as_deref(),
        after: &task.after,
        dir: task.place().display().to_string(),
        branch: task.branch.as_deref(),
        result: task.result.as_deref(),
        note: task.note.as_deref(),
    }
}

fn print_json(board: &Board, tasks: &[&Task]) -> Result<()> {
    let out: Vec<TaskJson> = tasks.iter().map(|t| as_json(board, t)).collect();
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// Guarda las tareas, abre las que quepan y cuenta cómo quedaron.
fn commission(app: &App, mut tasks: Vec<Task>, json: bool) -> Result<()> {
    let live = app.sync_live()?;
    let parent = caller(app, &live);
    let dirty = tasks.iter().any(|t| t.apart)
        && tasks
            .first()
            .and_then(|t| git(&t.cwd, &["status", "--porcelain", "-uno"]).ok())
            .is_some_and(|changes| !changes.is_empty());
    for task in &mut tasks {
        task.parent = parent.clone();
    }
    app.store.prune_tasks(now_ms() - KEEP_MS)?;
    let ids = app.store.add_tasks(&tasks)?;
    let board = turn(app)?;
    let made: Vec<&Task> = board.tasks.iter().filter(|t| ids.contains(&t.id)).collect();
    if dirty {
        eprintln!("aviso: hay cambios sin commit; una copia aparte sale del último commit");
    }
    if json {
        return print_json(&board, &made);
    }
    for task in &made {
        let role = task.role.as_ref().map(|r| format!(" · {r}")).unwrap_or_default();
        println!(
            "tarea {} · {}{role} · {}: {}",
            task.id,
            task.agent,
            board.label(task),
            task.title
        );
        if let Some(note) = &task.note {
            println!("  {note}");
        }
    }
    println!("\nesperar lo que entreguen: mando esperar {}", join(&ids).replace(", ", " "));
    Ok(())
}

pub fn launch(args: LaunchArgs) -> Result<()> {
    only_who_leads()?;
    let request = text_of(&args.request)?;
    if request.is_empty() {
        bail!("falta el encargo: mando lanzar \"qué hay que hacer\"");
    }
    let app = App::load_embedded()?;
    let cwd = folder(args.dir.as_deref())?;
    let team = Team::load(&config::config_dir(), &cwd)?;
    let order = Order {
        request: &request,
        title: args.title.as_deref(),
        role: args.role.as_deref(),
        agent: args.agent.as_deref(),
        model: args.model.as_deref(),
        format: args.format.as_deref(),
        skills: &args.skills,
        apart: args.apart,
    };
    let mut task = draft(&app, &team, &cwd, &order)?;
    let known = app.store.tasks(0)?;
    for id in args.after.iter().chain(&args.inside) {
        if !known.iter().any(|t| t.id == *id) {
            bail!("no hay una tarea {id}");
        }
    }
    task.after = args.after;
    if let Some(other) = args.inside {
        // En la carpeta de otra se entra cuando la otra terminó.
        task.after.push(other);
        task.inside = Some(other);
        task.apart = false;
    }
    commission(&app, vec![task], args.json)
}

/// Encarga todos los pasos de un flujo. Sin nombre, muestra los que hay.
pub fn flow(
    name: Option<&str>,
    words: &[String],
    title: Option<&str>,
    dir: Option<&Path>,
    json: bool,
) -> Result<()> {
    let cwd = folder(dir)?;
    let team = Team::load(&config::config_dir(), &cwd)?;
    let Some(name) = name else {
        print_flows(&team);
        return Ok(());
    };
    only_who_leads()?;
    let flow = team.flow(name)?;
    let request = text_of(words)?;
    if request.is_empty() {
        bail!("falta el encargo: mando flujo {name} \"qué hay que hacer\"");
    }
    let app = App::load_embedded()?;
    let headline = title.unwrap_or_else(|| request.lines().next().unwrap_or_default());
    let mut tasks = Vec::with_capacity(flow.steps.len());
    // Todavía sin número: -1 es el primer paso, -2 el segundo.
    let place =
        |step: &String| flow.steps.iter().position(|s| s.id == *step).map(|at| -(at as i64) - 1);
    for step in &flow.steps {
        let text = step.task.replace(PLACEHOLDER, &request);
        let title = format!("{}: {headline}", step.id);
        let order = Order {
            request: &text,
            title: Some(&title),
            role: Some(&step.role),
            ..Order::default()
        };
        let mut task = draft(&app, &team, &cwd, &order)?;
        task.flow = Some(format!("{name}/{}", step.id));
        task.after = step.after.iter().chain(&step.inside).filter_map(place).collect();
        task.inside = step.inside.as_ref().and_then(place);
        task.apart &= task.inside.is_none();
        tasks.push(task);
    }
    commission(&app, tasks, json)
}

pub fn team(cmd: Option<TeamCmd>, all: bool, json: bool) -> Result<()> {
    match cmd {
        None => list(all, json),
        Some(TeamCmd::Definiciones) => {
            let team = Team::load(&config::config_dir(), &folder(None)?)?;
            print_definitions(&team);
            Ok(())
        }
        Some(TeamCmd::Iniciar) => init(),
        Some(TeamCmd::Cerrar) => close_finished(),
    }
}

fn list(all: bool, json: bool) -> Result<()> {
    let app = App::load_embedded()?;
    let board = look(&app)?;
    let now = now_ms();
    let shown: Vec<&Task> = board
        .tasks
        .iter()
        .filter(|t| all || t.done_at.is_none_or(|at| now - at < SHOWN_MS))
        .collect();
    if json {
        return print_json(&board, &shown);
    }
    if shown.is_empty() {
        println!("no hay tareas. Encargar una: mando lanzar \"qué hay que hacer\"");
        return Ok(());
    }
    app.reindex()?;
    let used: HashMap<String, u64> =
        app.store.sessions()?.iter().map(|s| (s.meta.tag(), s.meta.usage.total())).collect();
    let tokens_of = |t: &&Task| t.session.as_ref().and_then(|s| used.get(s)).copied();
    let table: Vec<Vec<String>> = shown
        .iter()
        .map(|t| {
            vec![
                t.id.to_string(),
                board.label(t),
                t.agent.clone(),
                t.flow.clone().or(t.role.clone()).unwrap_or_default(),
                rel_time(t.done_at.or(t.started_at).unwrap_or(t.created_at), now),
                tokens_of(t).map(fmt_tokens).unwrap_or_else(|| "—".into()),
                truncate(&t.title, 56),
            ]
        })
        .collect();
    print_table(
        &["nº", "estado", "agente", "papel", "hace", "tokens", "tarea"],
        &[true, false, false, false, true, true, false],
        &table,
    );
    let total: u64 = shown.iter().filter_map(tokens_of).sum();
    println!(
        "\n{} trabajando de {} posibles · {} tokens en total",
        shown.iter().filter(|t| t.state == TaskState::Running).count(),
        app.cfg.team.max.max(1),
        fmt_tokens(total)
    );
    Ok(())
}

/// Cierra las sesiones de las tareas que ya terminaron. Quedan guardadas: se
/// pueden reabrir como cualquier otra.
fn close_finished() -> Result<()> {
    only_who_leads()?;
    let app = App::load_embedded()?;
    let board = look(&app)?;
    let panes = PaneHost::new();
    let mut closed = 0;
    for task in board.tasks.iter().filter(|t| t.state.finished()) {
        let Some(window) = pane_of(task.id) else { continue };
        // Alguien pudo seguir la conversación después de la entrega.
        let busy = board
            .live
            .iter()
            .any(|l| l.window == Some(window) && l.status != STATUS_IDLE && l.status != "unknown");
        if busy {
            println!("la tarea {} sigue haciendo algo: no la cierro", task.id);
            continue;
        }
        panes.close(window)?;
        closed += 1;
        println!("cerrada la sesión de la tarea {}: {}", task.id, task.title);
    }
    if closed == 0 {
        println!("no hay sesiones de tareas terminadas por cerrar");
    }
    let copies: Vec<&Task> = board
        .tasks
        .iter()
        .filter(|t| t.state.finished() && t.apart && t.inside.is_none())
        .filter(|t| t.workdir.as_ref().is_some_and(|dir| dir.is_dir()))
        .collect();
    if !copies.is_empty() {
        println!("\ncopias de git que siguen en disco (mando no las borra):");
        for task in copies {
            let branch = task.branch.as_deref().unwrap_or("?");
            println!("  {} · rama {branch}", tildify(task.place()));
        }
    }
    Ok(())
}

pub fn show(id: i64, brief: bool, json: bool) -> Result<()> {
    let board = match App::load_embedded().and_then(|app| look(&app)) {
        // Quien hace la tarea puede no tener permiso de escribir ahí, pero sí
        // de leer su encargo.
        Err(e) if Store::not_writable(&e) => Board {
            tasks: Store::open_to_read(&db_path())?.tasks(0)?,
            seen: HashMap::new(),
            live: Vec::new(),
        },
        other => other?,
    };
    let task = board.task(id)?;
    if brief {
        println!("{}", full_brief(&board, task));
        return Ok(());
    }
    if json {
        return print_json(&board, &[task]);
    }
    print_task(&board, task);
    Ok(())
}

fn print_task(board: &Board, task: &Task) {
    let role = task.role.as_ref().map(|r| format!(" · {r}")).unwrap_or_default();
    println!("── tarea {} · {}{role} · {} ──", task.id, task.agent, board.label(task));
    println!("{}", task.title);
    println!("carpeta: {}", tildify(task.place()));
    if let Some(branch) = &task.branch {
        println!("rama: {branch}");
    }
    if !task.after.is_empty() {
        println!("después de: {}", join(&task.after));
    }
    if let Some(note) = &task.note {
        println!("nota: {note}");
    }
    if let Some(result) = &task.result {
        println!("\n{result}");
    }
    println!();
}

/// Le pide algo más a quien hizo (o hace) una tarea, en su misma sesión.
pub fn ask(id: i64, words: &[String]) -> Result<()> {
    only_who_leads()?;
    let text = text_of(words)?;
    let app = App::load_embedded()?;
    let board = look(&app)?;
    let task = board.task(id)?;
    let window = pane_of(id).ok_or_else(|| {
        anyhow!("la sesión de la tarea {id} ya no está abierta: encárgalo como una tarea nueva")
    })?;
    let line = match clean_text(&format!("{text} (al terminar: {} listo {id})", mando())) {
        Ok(line) if !text.contains('\n') => line,
        // Lo largo queda en el encargo, y se le dice que lo lea ahí.
        _ if text.is_empty() => bail!("falta qué pedirle"),
        _ => {
            let brief = format!("{}\n\n## Pedido nuevo\n\n{text}\n", task.brief.trim_end());
            app.store.set_task_brief(id, &brief)?;
            format!(
                "Hay un pedido nuevo en tu tarea. Ejecuta: {} tarea {id} --encargo y haz el último",
                mando()
            )
        }
    };
    let before = task.state;
    if before != TaskState::Running
        && !app.store.claim_task(id, before, app.cfg.team.max.max(1), now_ms())?
    {
        bail!("ya trabajan {} tareas a la vez: espera a que termine una", app.cfg.team.max.max(1));
    }
    if let Err(why) = deliver(app.host.as_ref(), window, &line) {
        if before != TaskState::Running {
            app.store.finish_task(id, TaskState::Running, before, None, None, now_ms())?;
        }
        bail!("{why}");
    }
    println!("pedido a la tarea {id}. Esperar lo que entregue: mando esperar {id}");
    Ok(())
}

pub fn cancel(ids: &[i64]) -> Result<()> {
    only_who_leads()?;
    let app = App::load_embedded()?;
    let board = look(&app)?;
    for id in ids {
        let task = board.task(*id)?;
        if task.state.finished() {
            println!("la tarea {id} ya había terminado ({})", task.state.label());
            continue;
        }
        let now = now_ms();
        if !app.store.finish_task(*id, task.state, TaskState::Cancelled, None, None, now)? {
            bail!("la tarea {id} cambió mientras tanto: míralo con `mando equipo`");
        }
        if let Some(window) = pane_of(*id) {
            PaneHost::new().close(window)?;
        }
        println!("cancelada la tarea {id}: {}", task.title);
        if task.workdir.is_some() {
            println!("  lo que alcanzó a hacer sigue en {}", tildify(task.place()));
        }
    }
    turn(&app)?;
    Ok(())
}

pub fn retry(id: i64) -> Result<()> {
    only_who_leads()?;
    let app = App::load_embedded()?;
    let board = look(&app)?;
    let task = board.task(id)?;
    if pane_of(id).is_some() && task.state == TaskState::Failed {
        bail!("su sesión sigue abierta: dile qué corregir con `mando pedir {id} \"…\"`");
    }
    if !app.store.requeue_task(id)? {
        bail!("la tarea {id} no falló ni se canceló: está {}", board.label(task));
    }
    let board = turn(&app)?;
    println!("tarea {id}: {}", board.label(board.task(id)?));
    Ok(())
}

/// Lo que ejecuta quien hizo la tarea, al terminar.
pub fn done(args: DoneArgs) -> Result<()> {
    // `listo 12 "texto"` o, dentro de la sesión de la tarea, `listo "texto"`.
    let named = args.words.first().and_then(|w| w.parse::<i64>().ok());
    let words = if named.is_some() { &args.words[1..] } else { &args.words[..] };
    let id = match (named, own_task()) {
        (Some(named), Some(own)) if named != own => {
            bail!("esta sesión hace la tarea {own}, no la {named}")
        }
        (Some(id), _) | (None, Some(id)) => id,
        (None, None) => bail!("di cuál: mando listo <nº> \"lo que entregas\""),
    };
    let text = text_of(words)?;
    if text.is_empty() {
        bail!("falta lo que entregas: mando listo {id} \"…\"");
    }
    let text: String = text.chars().take(RESULT_MAX).collect();
    let to = if args.failed { TaskState::Failed } else { TaskState::Done };
    let now = now_ms();
    // También vale para una que se dio por perdida, y para corregir la entrega.
    let deliver = || -> Result<(App, bool)> {
        let app = App::load_embedded()?;
        let mut taken = false;
        for from in [TaskState::Running, TaskState::Failed, TaskState::Done] {
            taken = taken || app.store.finish_task(id, from, to, Some(&text), None, now)?;
        }
        Ok((app, taken))
    };
    let (app, taken) = match deliver() {
        Err(e) if Store::not_writable(&e) => {
            let file = leave(id, to, &text)?;
            println!(
                "entregada la tarea {id}: quedó en {} y mando la recoge cuando la esperen",
                file.display()
            );
            return Ok(());
        }
        other => other?,
    };
    if !taken {
        let board = look(&app)?;
        bail!("la tarea {id} está {}: no hay nada que entregar", board.label(board.task(id)?));
    }
    println!("entregada la tarea {id}");
    if SANDBOX_ENV.iter().any(|name| std::env::var_os(name).is_some()) {
        return Ok(());
    }
    // Lo que esperaba por esta ya puede empezar.
    let board = look(&app)?;
    for next in advance(&app, &board)? {
        println!("empieza la tarea {next}");
    }
    Ok(())
}

pub fn wait(args: WaitArgs) -> Result<()> {
    let app = App::load_embedded()?;
    let start = Instant::now();
    let limit = Duration::from_secs(args.max);
    let mut board = turn(&app)?;
    let targets: Vec<i64> = match args.tasks.is_empty() {
        false => {
            for id in &args.tasks {
                board.task(*id)?;
            }
            args.tasks.clone()
        }
        true => {
            let me = caller(&app, &board.live);
            let open: Vec<&Task> = board.tasks.iter().filter(|t| !t.state.finished()).collect();
            let mine = open.iter().filter(|t| me.is_some() && t.parent == me).map(|t| t.id);
            let mine: Vec<i64> = mine.collect();
            if mine.is_empty() { open.iter().map(|t| t.id).collect() } else { mine }
        }
    };
    if targets.is_empty() {
        println!("no hay tareas sin terminar");
        return Ok(());
    }
    let finished = |board: &Board, id: i64| board.task(id).is_ok_and(|t| t.state.finished());
    let pending: Vec<i64> = targets.iter().copied().filter(|id| !finished(&board, *id)).collect();
    let mut quiet_since: HashMap<i64, Instant> = HashMap::new();
    let stuck = loop {
        let ended = pending.iter().filter(|id| finished(&board, **id)).count();
        if ended == pending.len() || (args.any && ended > 0) {
            break Vec::new();
        }
        // Lo que no va a avanzar sin que alguien haga algo.
        let mut stuck: Vec<(i64, String)> = Vec::new();
        for id in pending.iter().filter(|id| !finished(&board, **id)) {
            let task = board.task(*id)?;
            let blocked = task.state == TaskState::Queued && !board.blockers(task).is_empty();
            match board.status(*id) {
                _ if board.unstarted(task) => stuck.push((
                    *id,
                    "no ha empezado: puede estar preguntando si se confía en la carpeta. Lo \
                     responde la persona en su sesión"
                        .into(),
                )),
                _ if blocked => {
                    stuck.push((*id, format!("{}: reinténtala o cancela esta", board.label(task))))
                }
                Some(STATUS_WAITING) => {
                    stuck.push((*id, "espera una respuesta o un permiso en su sesión".into()));
                }
                Some(STATUS_IDLE) => {
                    if quiet_since.entry(*id).or_insert_with(Instant::now).elapsed() >= QUIET {
                        stuck.push((*id, "está quieta y no ha entregado".into()));
                    }
                    continue;
                }
                _ => {}
            }
            quiet_since.remove(id);
        }
        if !stuck.is_empty() || start.elapsed() >= limit {
            break stuck;
        }
        std::thread::sleep(POLL.min(limit.saturating_sub(start.elapsed())));
        board = turn(&app)?;
    };
    let shown: Vec<&Task> = board.tasks.iter().filter(|t| targets.contains(&t.id)).collect();
    if args.json {
        return print_json(&board, &shown);
    }
    for task in shown.iter().filter(|t| t.state.finished()) {
        print_task(&board, task);
    }
    let open: Vec<i64> = shown.iter().filter(|t| !t.state.finished()).map(|t| t.id).collect();
    for (id, why) in &stuck {
        println!("tarea {id}: {why} (mirarla: mando tarea {id} --pantalla)");
    }
    match open.is_empty() {
        true => println!("terminaron todas"),
        false => println!(
            "sin terminar: {}. Seguir esperando: mando esperar {}",
            join(&open),
            join(&open).replace(", ", " ")
        ),
    }
    Ok(())
}

/// Lo que se ve en la pantalla de una tarea.
pub fn screen(id: i64) -> Result<()> {
    let window =
        pane_of(id).ok_or_else(|| anyhow!("la sesión de la tarea {id} no está abierta"))?;
    println!("{}", PaneHost::new().read_text(window, false)?.trim_end());
    Ok(())
}

fn print_flows(team: &Team) {
    for (name, flow) in &team.flows {
        println!("{name}: {}", flow.about);
        for step in &flow.steps {
            let after = match step.after.is_empty() {
                true => String::new(),
                false => format!(" ← {}", step.after.join(", ")),
            };
            println!("  {} ({}){after}", step.id, step.role);
        }
    }
    println!("\nencargar uno: mando flujo <nombre> \"qué hay que hacer\"");
}

fn print_definitions(team: &Team) {
    println!("ROLES");
    for (name, role) in &team.roles {
        let mut extra = Vec::new();
        if !role.agents.is_empty() {
            extra.push(role.agents.join(" → "));
        }
        extra.extend(role.model.iter().map(|m| format!("modelo {m}")));
        if role.apart {
            extra.push("copia aparte".into());
        }
        extra.extend(role.format.iter().map(|f| format!("entrega: {f}")));
        if !role.skills.is_empty() {
            extra.push(format!("skills: {}", role.skills.join(", ")));
        }
        println!("  {name}: {} [{}]", role.about, extra.join(" · "));
    }
    println!("\nFORMATOS");
    for (name, format) in &team.formats {
        println!("  {name}: {}", format.about);
    }
    println!("\nFLUJOS");
    print_flows(team);
}

const EXAMPLE: &str = r#"# Cómo trabaja el equipo de agentes en este proyecto (`mando equipo definiciones`).
# Con el nombre de uno de fábrica lo reemplazas; con otro, agregas uno.
# Aquí solo hay texto y nombres: nada de esto se ejecuta.

# [rol.backend]
# about = "Escribe el código del servidor"          # para qué sirve, en una línea
# agents = ["codex", "claude"]                      # en orden: el primero instalado y con cupo
# model = "…"                                       # el del primer agente de la lista
# skills = ["mi-skill", "docs/estilo.md"]           # por nombre, o un archivo del proyecto
# format = "entrega"                                # cómo entrega
# apart = true                                      # en una copia de git propia
# text = """
# Cómo trabaja, qué cuida y qué no hace."""

# [formato.corto]
# about = "Tres renglones"
# text = "Qué hiciste, cómo lo comprobaste y qué falta. Un renglón cada uno."

# [flujo.arreglo]
# about = "Arregla y revisa"
# step = [
#   { id = "codigo", role = "backend" },
#   { id = "revision", role = "revisor", after = ["codigo"], in = "codigo", task = "Revisa el arreglo de:\n\n{encargo}" },
# ]
"#;

/// Deja en el proyecto un archivo de definiciones para llenar.
fn init() -> Result<()> {
    let cwd = folder(None)?;
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(&cwd);
    let file = root.join(PROJECT_DIR).join(team::FILE);
    if file.exists() {
        bail!("ya existe {}", tildify(&file));
    }
    std::fs::create_dir_all(root.join(PROJECT_DIR))?;
    std::fs::write(&file, EXAMPLE)?;
    println!("creado {}: descomenta y adapta lo que necesites", tildify(&file));
    Ok(())
}

/// Lo que un agente necesita saber para repartir trabajo con mando. Es
/// también el cuerpo de la skill.
const GUIDE: &str = include_str!("guia.md");
const SKILL_HEAD: &str = "---\nname: mando\ndescription: Repartir trabajo entre varios agentes de código (Claude, Codex, Gemini, opencode…), cada uno en su sesión, y administrar lo que hacen. Usar cuando se pida delegar, trabajar en paralelo, pedir una revisión a otro agente o seguir un flujo de desarrollo por pasos.\n---\n\n";
/// Donde los agentes buscan skills, dentro del proyecto o de la carpeta
/// personal.
const SKILL_FOLDERS: [&str; 2] = [".claude", ".agents"];

pub fn guide(install: bool, global: bool) -> Result<()> {
    if !install {
        println!("{}", GUIDE.trim_end());
        println!("\n## Lo definido aquí\n");
        print_definitions(&Team::load(&config::config_dir(), &folder(None)?)?);
        return Ok(());
    }
    let base = match global {
        true => home(),
        false => {
            let cwd = folder(None)?;
            cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(&cwd).to_path_buf()
        }
    };
    for folder in SKILL_FOLDERS {
        let file = base.join(folder).join("skills").join("mando").join("SKILL.md");
        // La de otro con el mismo nombre no se toca.
        if let Ok(old) = std::fs::read_to_string(&file)
            && !old.contains("mando lanzar")
        {
            println!("dejo como está {}: no es la de mando", tildify(&file));
            continue;
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&file, format!("{SKILL_HEAD}{GUIDE}"))?;
        println!("escrita {}", tildify(&file));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let gathered = mando_core::host::Gathered::Here;
        crate::app::tests::app_with(Default::default(), Vec::new(), None, gathered).0
    }

    fn drafted(role: &str, request: &str) -> Task {
        let nowhere = Path::new("/no-existe");
        let team = Team::load(nowhere, nowhere).unwrap();
        let order = Order { request, role: Some(role), ..Order::default() };
        draft(&app(), &team, nowhere, &order).unwrap()
    }

    #[test]
    fn a_role_and_its_format_go_in_the_brief() {
        let task = drafted("revisor", "revisa el pago\ncon cuidado");
        assert_eq!(task.title, "revisa el pago");
        for part in ["## Tu papel: revisor", "con cuidado", "entrega: revision", "APROBADO"] {
            assert!(task.brief.contains(part), "falta {part}: {}", task.brief);
        }
        assert!(!task.apart);
        assert!(drafted("autor", "x").apart);
    }

    #[test]
    fn a_task_receives_what_the_previous_ones_delivered() {
        let mut before = drafted("autor", "haz x");
        before.id = 4;
        before.state = TaskState::Done;
        before.branch = Some("mando/4-haz-x".into());
        before.result = Some("quedó hecho".into());
        let mut task = drafted("revisor", "revisa x");
        task.id = 5;
        task.after = vec![4];
        let board = Board { tasks: vec![before, task], seen: HashMap::new(), live: Vec::new() };
        let brief = full_brief(&board, &board.tasks[1]);
        for part in ["Eres la tarea 5", "quedó hecho", "mando/4-haz-x", "listo 5"] {
            assert!(brief.contains(part), "falta {part}: {brief}");
        }
        // Nunca puede empezar como una opción del agente.
        assert!(first_message(5, brief.clone(), true).starts_with("Eres"));
        let pointer = first_message(5, brief, false);
        assert!(pointer.contains("tarea 5 --encargo") && !pointer.contains('\n'));
    }

    #[test]
    fn what_waits_for_something_lost_says_for_what() {
        let mut tasks: Vec<Task> = (1..=3).map(|_| drafted("autor", "x")).collect();
        for (task, id) in tasks.iter_mut().zip(1..) {
            task.id = id;
            task.after = if id > 1 { vec![id - 1] } else { Vec::new() };
        }
        tasks[0].state = TaskState::Failed;
        let board = Board { tasks, seen: HashMap::new(), live: Vec::new() };
        assert_eq!(board.label(&board.tasks[2]), "bloqueada por 1");
    }

    #[test]
    fn a_branch_name_comes_from_the_title() {
        assert_eq!(slug("Arregla: el pago (con ñ) ../../x --y z"), "arregla-el-pago-con-x");
        assert_eq!(slug("¿¡!?"), "");
    }
}
