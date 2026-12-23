//! Subcomandos de la línea de comandos.

use crate::app::{self, Activities, App, Opened, Row, running_label};
use crate::nudge;
use crate::tui::ACTIVITY_SHARED_MS;
use crate::usage::{self, Filter, Period};
use crate::{ContinuaArgs, HoldArgs, LsArgs, UsageArgs};
use anyhow::{Context, Result, anyhow, bail};
use mando_core::activity::{SubAgent, ToolCall};
use mando_core::adapter::STATUS_UNKNOWN;
use mando_core::config::{self, Config};
use mando_core::host::{Control, WindowRef};
use mando_core::limits::fmt_left;
use mando_core::live;
use mando_core::mem;
use mando_core::model::Usage;
use mando_core::nudge::{Nudge, State, When, clock, parse_when, quota_to_wait};
use mando_core::store::LiveRow;
use mando_core::util::{
    fmt_cost_marked, fmt_mem, fmt_tokens, local_minute, now_ms, rel_time, tildify, truncate, which,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Carga todo y deja índice y estado al día.
fn fresh() -> Result<(App, Vec<Row>)> {
    let app = App::load()?;
    let stats = app.reindex()?;
    for e in &stats.errors {
        eprintln!("aviso: {e}");
    }
    let live = app.sync_live()?;
    let rows = app.rows(&live)?;
    Ok((app, rows))
}

/// Columnas alineadas; las marcadas en `right` van a la derecha.
pub(crate) fn print_table(headers: &[&str], right: &[bool], rows: &[Vec<String>]) {
    let width = |s: &str| s.chars().count();
    let mut widths: Vec<usize> = headers.iter().map(|h| width(h)).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(width(cell));
        }
    }
    let last = headers.len() - 1;
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let pad = " ".repeat(widths[i] - width(cell));
                match (right[i], i == last) {
                    (true, _) => format!("{pad}{cell}"),
                    (false, true) => cell.to_string(),
                    (false, false) => format!("{cell}{pad}"),
                }
            })
            .collect();
        padded.join("  ").trim_end().to_string()
    };
    println!("{}", line(headers.to_vec()));
    for row in rows {
        println!("{}", line(row.iter().map(String::as_str).collect()));
    }
}

fn mark(row: &Row) -> &'static str {
    match (&row.live, row.pending) {
        (Some(_), _) => "●",
        (None, true) => "◐",
        _ => " ",
    }
}

pub fn status_label(status: &str) -> &str {
    match status {
        "busy" => "trabajando",
        // Claude Code lo anota mientras corre un comando en la terminal.
        "shell" => "ejecutando",
        "idle" => "esperándote",
        "waiting" => "pide respuesta",
        STATUS_UNKNOWN => "abierta",
        other => other,
    }
}

pub fn matches_query(row: &Row, terms: &[String]) -> bool {
    let haystack = format!(
        "{} {} {} {} {} {}",
        row.meta.title,
        row.meta.cwd.display(),
        row.meta.branch.as_deref().unwrap_or(""),
        row.meta.last_prompt.as_deref().unwrap_or(""),
        row.meta.agent,
        row.meta.id
    )
    .to_lowercase();
    terms.iter().all(|t| haystack.contains(&t.to_lowercase()))
}

#[derive(Serialize)]
struct RowJson<'a> {
    agent: &'a str,
    id: &'a str,
    title: &'a str,
    cwd: &'a Path,
    group: &'a str,
    project: String,
    branch: Option<&'a str>,
    model: Option<&'a str>,
    started_at: i64,
    last_active: i64,
    messages: u32,
    usage: Usage,
    cost_usd: Option<f64>,
    cost_partial: bool,
    pinned: bool,
    hidden: bool,
    pending_restore: bool,
    live: Option<LiveJson<'a>>,
    /// Lo que el agente tiene en marcha ahora, lo que usó hace poco y los
    /// subagentes que tiene trabajando. Solo en sesiones abiertas.
    #[serde(skip_serializing_if = "Option::is_none")]
    activity: Option<ActivityJson<'a>>,
}

#[derive(Serialize)]
struct ActivityJson<'a> {
    running: &'a [ToolCall],
    recent: &'a [String],
    subagents: &'a [SubAgent],
}

#[derive(Serialize)]
struct LiveJson<'a> {
    pid: u32,
    status: &'a str,
    host_pid: Option<u32>,
    window_id: Option<u64>,
}

fn row_json<'a>(r: &'a Row, activity: &'a Activities) -> RowJson<'a> {
    RowJson {
        agent: &r.meta.agent,
        id: &r.meta.id,
        title: &r.meta.title,
        cwd: &r.meta.cwd,
        group: &r.group,
        project: r.project(),
        branch: r.meta.branch.as_deref(),
        model: r.meta.model.as_deref(),
        started_at: r.meta.started_at,
        last_active: r.meta.last_active,
        messages: r.meta.messages,
        usage: r.meta.usage,
        cost_usd: r.meta.cost_usd,
        cost_partial: r.meta.cost_partial,
        pinned: r.pinned,
        hidden: r.hidden,
        pending_restore: r.pending,
        live: r.live.as_ref().map(|l| LiveJson {
            pid: l.pid,
            status: &l.status,
            host_pid: l.window.map(|w| w.host_pid),
            window_id: l.window.map(|w| w.window_id),
        }),
        activity: activity.of(r).map(|a| ActivityJson {
            running: activity.running(r),
            recent: &a.recent,
            subagents: &a.agents,
        }),
    }
}

pub fn tui() -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("la interfaz necesita una terminal; prueba `mando ls` o `mando --help`");
    }
    let app = App::load()?;
    // Con las sesiones embebidas, mando es la ventana única.
    if app.host.id() == "mando" {
        drop(app);
        return crate::win::run();
    }
    // Con todo en la ventana de mando hay un solo panel: si ya existe en
    // otra ventana, se va a ese en vez de abrir otro aquí.
    if app.redirect_to_app()? {
        println!("mando ya está abierto en su ventana: lo traje al frente");
        return Ok(());
    }
    crate::tui::run(app)
}

/// Abre la ventana de mando, o la trae al frente si ya existe.
pub fn app() -> Result<()> {
    let app = App::load()?;
    // Con las sesiones embebidas, la ventana de mando es la única.
    match app.host.id() {
        "mando" => app.show_window(),
        _ => app.show_home(),
    }
}

/// El guardián de un programa embebido: corre hasta que el programa termina.
/// Si no puede lanzarlo, deja dicho por qué a quien lo pidió.
pub fn hold(args: HoldArgs) -> Result<()> {
    use mando_core::proc::{ENV_PANE_HOST, ENV_PANE_ID};
    use mando_term::hold::{self, Spec};
    // Fuera de la sesión de quien lo lanzó: cerrar esa terminal no lo toca.
    hold::detach();
    let pid = std::process::id();
    let failure = args.dir.join(format!("{pid}.err"));
    let dir = args.dir.clone();
    let spec = Spec {
        argv: args.command,
        cwd: args.cwd,
        env: vec![
            (ENV_PANE_HOST.to_string(), pid.to_string()),
            (ENV_PANE_ID.to_string(), hold::PANE_ID.to_string()),
        ],
        title: args.title,
        tag: args.tag,
        group: args.group,
        dir: args.dir,
        cols: args.cols.max(2),
        rows: args.rows.max(2),
        port: false,
    };
    hold::serve(spec).map(drop).inspect_err(|e| {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&failure, format!("{e:#}"));
    })
}

pub fn ls(args: LsArgs) -> Result<()> {
    let (app, rows) = fresh()?;
    let activity = app.activity(&rows, ACTIVITY_SHARED_MS)?;
    let mut picked: Vec<&Row> = rows
        .iter()
        .filter(|r| args.all || !r.hidden)
        .filter(|r| args.group.as_ref().is_none_or(|g| &r.group == g))
        .filter(|r| args.agent.as_ref().is_none_or(|a| &r.meta.agent == a))
        .filter(|r| !args.live || r.live.is_some())
        .filter(|r| !args.pending || r.pending)
        .filter(|r| matches_query(r, &args.query))
        .collect();
    let total = picked.len();
    if args.limit > 0 {
        picked.truncate(args.limit);
    }
    if args.json {
        let out: Vec<RowJson> = picked.iter().map(|r| row_json(r, &activity)).collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    let now = now_ms();
    // Qué tiene en marcha cada una; la columna solo sale si alguna tiene algo.
    let using = |r: &Row| {
        let mut parts: Vec<String> = running_label(activity.running(r)).into_iter().collect();
        match activity.agents(r).len() {
            0 => {}
            n => parts.push(crate::tui::count(n, "subagente", "subagentes")),
        }
        parts.join(" · ")
    };
    let with_using = picked.iter().any(|r| !using(r).is_empty());
    let table: Vec<Vec<String>> = picked
        .iter()
        .map(|r| {
            let mut cells = vec![
                mark(r).to_string(),
                r.meta.agent.clone(),
                truncate(&r.group, 14),
                truncate(&r.project(), 24),
                truncate(&r.meta.title, 56),
            ];
            cells.extend(with_using.then(|| truncate(&using(r), 32)));
            cells.extend([
                rel_time(r.meta.last_active, now),
                fmt_tokens(r.meta.usage.total()),
                fmt_cost_marked(r.meta.cost_usd, r.meta.cost_partial),
                r.meta.id.chars().take(8).collect(),
            ]);
            cells
        })
        .collect();
    let mut headers = vec!["", "agente", "grupo", "proyecto", "título"];
    let mut right = vec![false; 5];
    if with_using {
        headers.push("usando");
        right.push(false);
    }
    headers.extend(["hace", "tokens", "costo", "id"]);
    right.extend([true, true, true, false]);
    print_table(&headers, &right, &table);
    if total > picked.len() {
        println!("… {} más (usa -n 0 para verlas todas)", total - picked.len());
    }
    Ok(())
}

pub fn open(reference: &str) -> Result<()> {
    let (app, rows) = fresh()?;
    let row = app::find(&rows, reference)?;
    match app.open(row)? {
        Opened::Focused => println!("enfocada: {}", row.meta.title),
        Opened::Resumed => println!("reanudada: {}", row.meta.title),
        Opened::Moved => println!("traída a la ventana de mando: {}", row.meta.title),
        Opened::Elsewhere => {
            app.go(row)?;
            println!(
                "enfocada donde está: {} (vive en otra terminal; desde el panel, enter y \
                 luego t la trae a la ventana de mando)",
                row.meta.title
            );
        }
    }
    Ok(())
}

pub fn new(path: Option<PathBuf>, agent: Option<String>) -> Result<()> {
    let app = App::load()?;
    let path = path.unwrap_or_else(|| PathBuf::from("."));
    let cwd = path
        .canonicalize()
        .map(mando_core::util::plain)
        .with_context(|| format!("no existe {}", path.display()))?;
    let agent = agent.unwrap_or_else(|| app.agent_for(&cwd));
    app.new_session(&cwd, &agent)?;
    println!("sesión nueva de {agent} en {}", tildify(&cwd));
    Ok(())
}

pub fn restore(group: Option<&str>, dry_run: bool) -> Result<()> {
    let (app, rows) = fresh()?;
    let pending: Vec<&Row> =
        rows.iter().filter(|r| r.pending && group.is_none_or(|g| r.group == g)).collect();
    if pending.is_empty() {
        println!("no hay sesiones pendientes de restaurar");
        return Ok(());
    }
    let mut failed = 0;
    for row in &pending {
        let label = format!("{} · {} · {}", row.group, row.project(), row.meta.title);
        if dry_run {
            println!("abriría  {label}");
            continue;
        }
        match app.open_quietly(row) {
            Ok(_) => println!("abierta  {label}"),
            Err(e) => {
                failed += 1;
                println!("falló    {label}: {e:#}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} de {} no se pudieron abrir", pending.len());
    }
    Ok(())
}

pub fn usage(args: UsageArgs) -> Result<()> {
    let period = Period::parse(&args.since)
        .ok_or_else(|| anyhow!("período desconocido: {} (usa hoy, 7d, 30d o todo)", args.since))?;
    let (app, _) = fresh()?;
    let rows = app.store.usage_rows(period.since().as_deref())?;
    let filter = Filter { group: args.group.as_deref(), agent: args.agent.as_deref() };
    let (lines, total) = usage::aggregate(&rows, &app.resolver, args.by, filter);
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "lines": lines, "total": total }))?
        );
        return Ok(());
    }
    println!("Uso por {} · {}", args.by.label(), period.label());
    let cells = |l: &usage::UsageLine| {
        vec![
            truncate(&l.key, 44),
            l.sessions.to_string(),
            fmt_tokens(l.usage.input),
            fmt_tokens(l.usage.output),
            fmt_tokens(l.usage.cache_read),
            fmt_tokens(l.usage.cache_write),
            fmt_cost_marked(l.cost_usd, l.cost_partial),
        ]
    };
    let mut table: Vec<Vec<String>> = lines.iter().map(cells).collect();
    table.push(cells(&total));
    print_table(
        &[
            args.by.label(),
            "sesiones",
            "entrada",
            "salida",
            "caché leída",
            "caché escrita",
            "costo≈",
        ],
        &[false, true, true, true, true, true, true],
        &table,
    );
    Ok(())
}

fn live_window(row: &Row) -> Result<(&LiveRow, mando_core::host::WindowRef)> {
    let live = row.live.as_ref().ok_or_else(|| anyhow!("esa sesión no está abierta"))?;
    let window =
        live.window.ok_or_else(|| anyhow!("está abierta en otra terminal (pid {})", live.pid))?;
    Ok((live, window))
}

/// Las sesiones, y también las abiertas que todavía no tienen ningún mensaje:
/// el índice no las conoce, pero es cuando hace falta escribirles el primero.
fn reachable() -> Result<(App, Vec<Row>)> {
    let (app, mut rows) = fresh()?;
    for live in app.sync_live()?.iter().filter(|l| l.window.is_some()) {
        if rows.iter().any(|r| r.meta.agent == live.agent && r.meta.id == live.id) {
            continue;
        }
        if let Some(group) = app.resolver.resolve(&live.cwd) {
            rows.push(Row::unindexed(live, group, now_ms()));
        }
    }
    Ok((app, rows))
}

pub fn peek(reference: &str, all: bool) -> Result<()> {
    let (app, rows) = reachable()?;
    let (_, window) = live_window(app::find(&rows, reference)?)?;
    print!("{}", app.host.read_text(window, all)?);
    Ok(())
}

pub fn send(reference: &str, text: &str, enter: bool) -> Result<()> {
    if text.is_empty() && !enter {
        bail!("nada que enviar");
    }
    let (app, rows) = reachable()?;
    let (_, window) = live_window(app::find(&rows, reference)?)?;
    let payload = if enter { format!("{text}\r") } else { text.to_string() };
    app.host.send_text(window, &payload)
}

/// Cierra sesiones abiertas: el agente y su terminal. La conversación queda
/// en disco. Una que no consta que esté quieta se cierra solo con permiso.
pub fn close(references: &[String], yes: bool) -> Result<()> {
    crate::team::only_who_leads()?;
    let (app, rows) = reachable()?;
    // Primero se comprueban todas: con una mal escrita no se cierra ninguna.
    let mut chosen: Vec<(&Row, WindowRef)> = Vec::new();
    for reference in references {
        let row = app::find(&rows, reference)?;
        let (_, window) = live_window(row)?;
        if !chosen.iter().any(|(_, w)| *w == window) {
            chosen.push((row, window));
        }
    }
    let mut left = 0;
    for (row, window) in chosen {
        let title = &row.meta.title;
        if !yes && !app.at_rest(row) && !sure(title)? {
            println!("sigue abierta: {title}");
            left += 1;
            continue;
        }
        app.host.close(window)?;
        // Hasta que termine, otra lectura la volvería a dar por abierta.
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end
            && app.host.list().is_ok_and(|all| all.iter().any(|w| w.window == window))
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        app.store.closed_on_purpose(&row.meta.agent, &row.meta.id)?;
        println!("cerrada: {title} (reanudar: mando open {})", row.meta.tag());
    }
    if left > 0 && !std::io::stdin().is_terminal() {
        bail!("no consta que estén quietas: para cerrarlas igual, agrega --yes");
    }
    Ok(())
}

fn sure(title: &str) -> Result<bool> {
    use std::io::Write;
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    print!("«{title}» puede estar haciendo algo, y se cortaría. ¿Cerrarla? [s/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "s" | "S" | "si" | "sí" | "y"))
}

/// En `mando continua`, la palabra que pide esperar al cupo del agente.
const QUOTA_WORD: &str = "cupo";
/// Cómo se reinicia el vigilante en este sistema.
#[cfg(target_os = "linux")]
macro_rules! restart_watcher {
    () => {
        "`systemctl --user restart mando.service`"
    };
}
#[cfg(not(target_os = "linux"))]
macro_rules! restart_watcher {
    () => {
        "`mando setup`"
    };
}

/// Qué decir cuando el vigilante corre, pero con una versión de mando
/// anterior a la instalada: lo que esta sepa de más, él no lo sabe.
pub(crate) const OLD_WATCHER: &str = concat!(
    "el vigilante sigue corriendo una versión anterior de mando: reinícialo con ",
    restart_watcher!()
);

/// Qué hay que advertir del vigilante, si algo: que no corre, o que corre
/// una versión anterior a la instalada.
pub(crate) fn watcher_note(app: &App, now: i64) -> Option<&'static str> {
    if !app.watcher_alive(now) {
        return Some(NO_WATCHER);
    }
    let watchers = mando_core::proc::scan(&|comm, argv| {
        comm == "mando" && argv.iter().skip(1).any(|arg| arg == "watch")
    });
    let outdated = watchers.iter().any(|p| mando_core::util::newer_exe_of(p.pid).is_some());
    outdated.then_some(OLD_WATCHER)
}

/// Cuánto hacia atrás se listan los que ya terminaron.
const NUDGES_SHOWN_MS: i64 = 24 * 3_600_000;

/// Qué decir cuando no hay quien escriba lo programado a su hora.
pub(crate) const NO_WATCHER: &str = concat!(
    "el vigilante no está corriendo con esta versión: se escribirá solo si el panel está ",
    "abierto a esa hora. Para que no dependa de eso: ",
    restart_watcher!()
);

/// Lee cuándo: una hora, un plazo o, sin nada o con `cupo`, cuando el agente
/// vuelva a tener cupo.
fn when_of(app: &App, row: &Row, when: Option<&str>, now: i64) -> Result<When> {
    match when.map(str::trim).filter(|w| !w.is_empty() && *w != QUOTA_WORD) {
        Some(text) => Ok(When::At(parse_when(text, chrono::Local::now())?)),
        None => {
            let limits = app.limits();
            quota_to_wait(nudge::limits_of(&limits, &row.meta.agent), now).ok_or_else(|| {
                anyhow!(
                    "no hay un cupo de {} por esperar (no dejó lectura, o ya está disponible): \
                     di una hora (03:30) o un plazo (+2h)",
                    row.meta.agent
                )
            })
        }
    }
}

/// En vez del id: la sesión desde la que se llama a mando.
const HERE: [&str; 3] = [".", "aqui", "aquí"];
/// Hasta cuántos procesos hacia arriba se busca al agente que llamó.
const ANCESTORS_MAX: usize = 24;

/// La sesión desde la que se llamó a mando: la del agente que ejecutó este
/// comando, como al escribir `! mando continua .` en el chat.
fn own_session<'a>(app: &App, rows: &'a [Row]) -> Result<&'a Row> {
    let mut pid = std::process::id();
    for _ in 0..ANCESTORS_MAX {
        let Some(info) = mando_core::proc::info(pid) else {
            break;
        };
        // El agente es este proceso, o lo deja anotado (un trabajo de fondo).
        let by_pid = rows.iter().find(|r| r.live.as_ref().is_some_and(|l| l.pid == pid));
        let by_note = || {
            app.adapters.iter().find_map(|adapter| {
                let id = adapter.session_of_process(pid)?;
                rows.iter().find(|r| r.meta.agent == adapter.id() && r.meta.id == id)
            })
        };
        if let Some(row) = by_pid.or_else(by_note) {
            return Ok(row);
        }
        if info.ppid <= 1 {
            break;
        }
        pid = info.ppid;
    }
    bail!(
        "este comando no corre dentro de una sesión de agente: nombra la sesión \
         (`mando ls --live` da los ids)"
    )
}

/// Programa, lista o quita los textos que mando escribe más tarde en una
/// sesión para que el agente siga.
pub fn continua(args: ContinuaArgs) -> Result<()> {
    let now = now_ms();
    let Some(reference) = args.session.as_deref() else {
        return list_nudges(&App::load()?, args.json, now);
    };
    let (app, rows) = fresh()?;
    let row = match HERE.contains(&reference) {
        true => own_session(&app, &rows)?,
        false => app::find(&rows, reference)?,
    };
    if args.cancel {
        match app.store.cancel_nudge(&row.meta.agent, &row.meta.id, now)? {
            true => println!("quitado lo programado para «{}»", row.meta.title),
            false => println!("«{}» no tenía nada programado", row.meta.title),
        }
        return Ok(());
    }
    let when = when_of(&app, row, args.when.as_deref(), now)?;
    let nudge = nudge::schedule(&app, row, when, args.text.as_deref(), now)?;
    let limits = app.limits();
    println!(
        "«{}» se escribirá en «{}» {}.",
        nudge.text,
        row.meta.title,
        nudge.describe(nudge::limits_of(&limits, &nudge.agent), now)
    );
    if let Some(note) = watcher_note(&app, now) {
        println!("aviso: {note}.");
    }
    Ok(())
}

fn list_nudges(app: &App, json: bool, now: i64) -> Result<()> {
    let nudges = app.store.nudges(now - NUDGES_SHOWN_MS)?;
    let limits = app.limits();
    let due = |n: &Nudge| n.due_at(nudge::limits_of(&limits, &n.agent), now);
    if json {
        let value: Vec<serde_json::Value> = nudges
            .iter()
            .map(|n| {
                serde_json::json!({
                    "id": n.id, "agent": n.agent, "session": n.session, "title": n.title,
                    "text": n.text, "due_at": due(n),
                    "quota_minutes": match n.when { When::Quota { minutes, .. } => Some(minutes), When::At(_) => None },
                    "state": n.state.as_str(), "done_at": n.done_at, "note": n.note,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if nudges.is_empty() {
        println!(
            "nada programado. `mando continua <sesión> 03:30` (o `+2h`, o sin hora: cuando \
             vuelva el cupo del agente); en el panel, la tecla c."
        );
        return Ok(());
    }
    let table: Vec<Vec<String>> = nudges
        .iter()
        .map(|n| {
            let short: String = n.session.chars().take(8).collect();
            let state = match (n.state, n.done_at, n.note.as_deref()) {
                (State::Pending, ..) => n.state.label().to_string(),
                (State::Sent, Some(at), _) => format!("{} {}", n.state.label(), clock(at, at)),
                (_, _, Some(note)) => format!("{}: {note}", n.state.label()),
                _ => n.state.label().to_string(),
            };
            vec![
                format!("{}:{short}", n.agent),
                truncate(&n.title, 36),
                truncate(&n.text, 24),
                n.describe(nudge::limits_of(&limits, &n.agent), now),
                state,
            ]
        })
        .collect();
    print_table(&["sesión", "título", "escribe", "cuándo", "estado"], &[false; 5], &table);
    if nudges.iter().any(|n| n.state == State::Pending)
        && let Some(note) = watcher_note(app, now)
    {
        println!("\naviso: {note}.");
    }
    Ok(())
}

pub fn group(path: &Path, name: Option<&str>) -> Result<()> {
    let app = App::load()?;
    // La carpeta puede ya no existir; se acepta tal cual si no se puede resolver.
    let cwd = path
        .canonicalize()
        .map(mando_core::util::plain)
        .unwrap_or_else(|_| mando_core::util::expand_tilde(&path.to_string_lossy()));
    app.store.set_group_override(&cwd, name)?;
    match name {
        Some(n) => println!("{} → grupo {n}", tildify(&cwd)),
        None => println!("{}: asignación quitada", tildify(&cwd)),
    }
    Ok(())
}

/// El agente con que se abre lo nuevo: muestra los elegidos, o cambia el de
/// siempre o el de una carpeta.
pub fn agent(agent: Option<&str>, dir: Option<&Path>, unset: bool) -> Result<()> {
    let app = App::load()?;
    // La carpeta puede ya no existir; se acepta tal cual si no se puede resolver.
    let dir = dir.map(|path| {
        path.canonicalize()
            .map(mando_core::util::plain)
            .unwrap_or_else(|_| mando_core::util::expand_tilde(&path.to_string_lossy()))
    });
    let named =
        |id: &str| app.adapter(id).map_or_else(|_| id.to_string(), |a| a.name().to_string());
    if unset {
        match &dir {
            Some(dir) => {
                app.store.set_agent_default(dir, None)?;
                println!("{}: sin agente propio, usa {}", tildify(dir), named(&app.agent_for(dir)));
            }
            None => {
                app.store.kv_set(crate::app::KV_DEFAULT_AGENT, "")?;
                let back = &Config::load()?.default_agent;
                println!("agente de siempre: {} (el de la configuración)", named(back));
            }
        }
        return Ok(());
    }
    let Some(id) = agent else {
        println!(
            "agente de siempre: {} ({})",
            named(&app.cfg.default_agent),
            app.cfg.default_agent
        );
        let folders = app.store.agent_defaults()?;
        if folders.is_empty() {
            println!("ninguna carpeta tiene agente propio");
        } else {
            let rows = folders
                .iter()
                .map(|(folder, id)| vec![tildify(folder), format!("{} ({id})", named(id))])
                .collect::<Vec<_>>();
            println!();
            print_table(&["carpeta", "agente"], &[false, false], &rows);
        }
        println!(
            "\ncambiar: mando agent <agente> [--dir <carpeta>] · quitar: mando agent --unset [--dir <carpeta>]"
        );
        return Ok(());
    };
    let Ok(adapter) = app.adapter(id) else {
        let known = app.adapters.iter().map(|a| a.id()).collect::<Vec<_>>().join(", ");
        bail!("no conozco el agente `{id}`. Los que hay: {known}");
    };
    match &dir {
        Some(dir) => {
            app.store.set_agent_default(dir, Some(id))?;
            println!(
                "{} y lo que tiene dentro: lo nuevo se abre con {}",
                tildify(dir),
                adapter.name()
            );
        }
        None => {
            app.store.kv_set(crate::app::KV_DEFAULT_AGENT, id)?;
            println!("agente de siempre: {}", adapter.name());
        }
    }
    Ok(())
}

pub fn groups() -> Result<()> {
    let (_, rows) = fresh()?;
    #[derive(Default)]
    struct Count {
        sessions: usize,
        projects: std::collections::HashSet<PathBuf>,
        live: usize,
        pending: usize,
        last: i64,
    }
    let mut by_group: BTreeMap<&str, Count> = BTreeMap::new();
    for r in rows.iter().filter(|r| !r.hidden) {
        let c = by_group.entry(&r.group).or_default();
        c.sessions += 1;
        c.projects.insert(r.meta.cwd.clone());
        c.live += usize::from(r.live.is_some());
        c.pending += usize::from(r.pending);
        c.last = c.last.max(r.meta.last_active);
    }
    let mut entries: Vec<_> = by_group.into_iter().collect();
    entries.sort_by_key(|(_, c)| std::cmp::Reverse(c.last));
    let now = now_ms();
    let table: Vec<Vec<String>> = entries
        .iter()
        .map(|(name, c)| {
            vec![
                name.to_string(),
                c.projects.len().to_string(),
                c.sessions.to_string(),
                c.live.to_string(),
                c.pending.to_string(),
                rel_time(c.last, now),
            ]
        })
        .collect();
    print_table(
        &["grupo", "proyectos", "sesiones", "abiertas", "por restaurar", "última"],
        &[false, true, true, true, true, true],
        &table,
    );
    Ok(())
}

pub fn sync() -> Result<()> {
    let app = App::load()?;
    let started = Instant::now();
    let stats = app.reindex()?;
    let live = app.sync_live()?;
    println!(
        "índice: {} leídas, {} sin cambios, {} quitadas ({:.1?})",
        stats.parsed,
        stats.cached,
        stats.removed,
        started.elapsed()
    );
    println!("abiertas ahora: {}", live.len());
    println!("pendientes de restaurar: {}", live::pending_restore(&app.store)?.len());
    for e in &stats.errors {
        eprintln!("aviso: {e}");
    }
    Ok(())
}

/// Bucle del vigilante. Cada pasada anota qué está abierto; el índice se
/// refresca con menos frecuencia porque leer transcritos cuesta más.
/// Si instalaron otra versión encima, el vigilante sigue con ella: así no
/// queda uno viejo que no sabe lo que la nueva trae. Si no puede pasar a
/// ella, no lo vuelve a intentar.
#[cfg(unix)]
fn follow_new_version(stuck: &mut bool) {
    use std::os::unix::process::CommandExt;
    let Some(newer) = mando_core::util::newer_exe_of(std::process::id()).filter(|_| !*stuck) else {
        return;
    };
    eprintln!("mando cambió en disco: sigo con la versión nueva");
    let error = Command::new(newer).args(std::env::args_os().skip(1)).exec();
    eprintln!("no pude pasar a la versión nueva: {error}");
    *stuck = true;
}

/// Windows no deja instalar encima de un programa que corre: no hay a qué
/// pasar.
#[cfg(not(unix))]
fn follow_new_version(_stuck: &mut bool) {}

/// Lanza otra vez este mismo vigilante, suelto de la consola, y vuelve. Si
/// ya hay uno corriendo no hace falta otro.
fn watch_detached() -> Result<()> {
    if App::load()?.watcher_alive(now_ms()) {
        println!("el vigilante ya está corriendo");
        return Ok(());
    }
    let mut again = Command::new(app::own_exe()?);
    again.args(std::env::args_os().skip(1).filter(|arg| arg != "--detach"));
    again.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    mando_core::util::detached(&mut again);
    again.spawn().context("no se pudo lanzar el vigilante")?;
    Ok(())
}

pub fn watch(interval: u64, detach: bool) -> Result<()> {
    const REINDEX_EVERY: Duration = Duration::from_secs(300);
    if detach {
        return watch_detached();
    }
    let interval = Duration::from_secs(interval.max(2));
    let app = App::load()?;
    let mut last_index: Option<Instant> = None;
    let mut stuck = false;
    loop {
        if last_index.is_none_or(|t| t.elapsed() >= REINDEX_EVERY) {
            match app.reindex() {
                Ok(stats) => stats.errors.iter().for_each(|e| eprintln!("aviso: {e}")),
                Err(e) => eprintln!("índice: {e:#}"),
            }
            last_index = Some(Instant::now());
        }
        match app.sync_live() {
            // Lo programado que ya venció se escribe aquí, haya o no un panel abierto.
            Ok(live) => {
                for outcome in nudge::run_due(&app, &live, None, now_ms()) {
                    eprintln!("continua: {}", outcome.message());
                }
            }
            Err(e) => eprintln!("estado: {e:#}"),
        }
        if let Err(e) = app.beat(now_ms(), interval) {
            eprintln!("estado: {e:#}");
        }
        if let Some(said) = crate::update::tick(&app) {
            eprintln!("versión: {said}");
        }
        follow_new_version(&mut stuck);
        std::thread::sleep(interval);
    }
}

/// El estado del vigilante: el de su servicio donde hay systemd; en el
/// resto, si está dejando su aviso de que corre.
fn watcher_state(app: &App, now: i64) -> String {
    if cfg!(target_os = "linux") {
        return Command::new("systemctl")
            .args(["--user", "is-active", "mando.service"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "systemctl no disponible".into());
    }
    if app.watcher_alive(now) { "active".into() } else { "inactive".into() }
}

pub fn doctor() -> Result<()> {
    let (app, rows) = fresh()?;
    if let Some(name) = config::instance() {
        println!("instancia      {name}");
    }
    let cfg_path = Config::source();
    let exists =
        if cfg_path.exists() { "" } else { " (no existe: se usan los valores por defecto)" };
    println!("configuración  {}{exists}", tildify(&cfg_path));
    println!("datos          {}", tildify(&app::db_path()));
    let update = match crate::update::pending(&app.store) {
        Some(latest) => format!(" · hay una nueva, {latest}: `mando update`"),
        None if !app.cfg.update.check => " · no se consultan versiones nuevas".to_string(),
        None => String::new(),
    };
    println!("versión        {}{update}", crate::update::current());

    println!("\nagentes");
    let table: Vec<Vec<String>> = app
        .adapters
        .iter()
        .map(|a| {
            let mine = rows.iter().filter(|r| r.meta.agent == a.id());
            let (sessions, live) =
                mine.fold((0, 0), |(s, l), r| (s + 1, l + usize::from(r.live.is_some())));
            let bin =
                which(a.binary()).map(|p| tildify(&p)).unwrap_or_else(|| "no instalado".into());
            vec![
                format!("  {}", a.id()),
                a.name().to_string(),
                bin,
                sessions.to_string(),
                live.to_string(),
            ]
        })
        .collect();
    print_table(
        &["  id", "nombre", "ejecutable", "sesiones", "abiertas"],
        &[false, false, false, true, true],
        &table,
    );

    println!("\nterminal       {}", app.host.id());
    match app.host.control() {
        Control::Full => println!("  control remoto activo"),
        Control::LaunchOnly(why) | Control::Unavailable(why) => println!("  limitado: {why}"),
    }
    // Terminales con sesiones abiertas que mando ve pero no controla.
    let mut uncontrolled: Vec<(u32, usize, String)> = Vec::new();
    for window in rows.iter().filter_map(|r| r.live.as_ref()?.window) {
        match uncontrolled.iter_mut().find(|(pid, ..)| *pid == window.host_pid) {
            Some((_, sessions, _)) => *sessions += 1,
            None => {
                if let Some(hint) = app.host.adopt_hint(window.host_pid) {
                    uncontrolled.push((window.host_pid, 1, hint));
                }
            }
        }
    }
    uncontrolled.sort_by_key(|(pid, ..)| *pid);
    if let Some((_, _, hint)) = uncontrolled.first() {
        let which: Vec<String> = uncontrolled
            .iter()
            .map(|(pid, sessions, _)| format!("{} {pid} ({sessions} sesiones)", app.host.id()))
            .collect();
        println!("  abiertos sin control remoto: {}", which.join(", "));
        println!("  sus sesiones se ven y se restauran igual. Para además leerlas, escribirles");
        println!("  y saltar a su pestaña, sin cerrar nada:");
        for (i, step) in hint.lines().enumerate() {
            println!("    {}. {step}", i + 1);
        }
    }
    let untracked =
        rows.iter().filter(|r| r.live.as_ref().is_some_and(|l| l.window.is_none())).count();
    if untracked > 0 {
        println!(
            "  {untracked} sesiones abiertas en otra terminal: se ven, pero no se pueden enfocar"
        );
    }
    #[cfg(unix)]
    if mando_hosts::hyprland::available() {
        println!("  Hyprland: enfoque de ventanas disponible");
    }

    let service = watcher_state(&app, now_ms());
    println!("\nvigilante      {service}");
    if service == "active" && watcher_note(&app, now_ms()) == Some(OLD_WATCHER) {
        println!("  {OLD_WATCHER}");
    }
    if service != "active" {
        println!(
            "  sin él, mando solo sabe qué había abierto la última vez que lo usaste: corre `mando setup`"
        );
    }
    println!("por restaurar  {}", rows.iter().filter(|r| r.pending).count());

    let now = now_ms();
    let readings: Vec<String> =
        app.limits().iter().map(|l| format!("{} (leídos {})", l.agent, ago(l.at, now))).collect();
    match readings.is_empty() {
        false => println!("cupos          {}", readings.join(" · ")),
        true => println!("cupos          sin lecturas todavía: {NO_LIMITS}"),
    }

    let reserved = crate::tui::RESERVED_KEYS;
    for action in app.cfg.actions.iter().filter(|a| reserved.contains(a.key)) {
        println!(
            "\naviso: el atajo `{}` ({}) choca con una tecla propia de mando y no se usará",
            action.key, action.name
        );
    }
    Ok(())
}

/// `ahora`, `hace 37m`.
pub(crate) fn ago(at: i64, now: i64) -> String {
    match mando_core::util::rel_short(at, now).as_str() {
        "ahora" => "ahora".to_string(),
        other => format!("hace {other}"),
    }
}

/// De dónde salen los cupos, para cuando no hay ninguno que mostrar.
const NO_LIMITS: &str = "Claude Code los anota si tiene el plugin Sub Meter \
                         (`/plugin install sub-meter@better-claude`) o el de este proyecto \
                         (`claude/limits-keeper`); Codex, con cada respuesta";

/// Memoria que ocupa cada sesión abierta y cada agente en total.
pub fn mem(json: bool) -> Result<()> {
    let (app, rows) = fresh()?;
    let live: Vec<LiveRow> = rows.iter().filter_map(|r| r.live.clone()).collect();
    // Edad máxima 0: se mide ahora, no se reusa la lectura de una vista.
    let memory = app.memory(&live, 0)?;
    let mut sessions: Vec<(&Row, &mem::TreeMem)> =
        rows.iter().filter_map(|r| Some((r, memory.of(r)?))).collect();
    sessions.sort_by_key(|(_, tree)| std::cmp::Reverse(tree.bytes));
    let agents = memory.by_agent(&rows);
    let total: u64 = agents.iter().map(|a| a.bytes()).sum();
    let system = mem::system();
    let top = |tree: &mem::TreeMem| -> String {
        let parts: Vec<String> =
            tree.top.iter().map(|(name, bytes)| format!("{name} {}", fmt_mem(*bytes))).collect();
        parts.join(" · ")
    };

    if json {
        let tree_json = |tree: &mem::TreeMem| {
            serde_json::json!({
                "bytes": tree.bytes, "processes": tree.procs,
                "top": tree.top.iter().map(|(name, bytes)| serde_json::json!({"name": name, "bytes": bytes})).collect::<Vec<_>>(),
            })
        };
        let value = serde_json::json!({
            "total_bytes": total,
            "system": system.map(|s| serde_json::json!({"total_bytes": s.total, "available_bytes": s.available})),
            "agents": agents,
            "sessions": sessions.iter().map(|(row, tree)| serde_json::json!({
                "agent": row.meta.agent, "id": row.meta.id, "group": row.group,
                "project": row.project(), "title": row.meta.title,
                "pid": row.live.as_ref().map(|l| l.pid), "memory": tree_json(tree),
            })).collect::<Vec<_>>(),
            "background": memory.background.iter().map(|(agent, tree)| serde_json::json!({
                "agent": agent, "memory": tree_json(tree),
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if agents.is_empty() {
        println!("no hay agentes abiertos");
        return Ok(());
    }
    match system.filter(|s| s.total > 0) {
        Some(s) => println!(
            "Memoria de los agentes: {} · {:.1}% de {} · libres {}\n",
            fmt_mem(total),
            total as f64 * 100.0 / s.total as f64,
            fmt_mem(s.total),
            fmt_mem(s.available)
        ),
        None => println!("Memoria de los agentes: {}\n", fmt_mem(total)),
    }
    let by_agent: Vec<Vec<String>> = agents
        .iter()
        .map(|a| {
            vec![
                a.agent.clone(),
                a.sessions.to_string(),
                a.procs.to_string(),
                fmt_mem(a.session_bytes),
                fmt_mem(a.background_bytes),
                fmt_mem(a.bytes()),
            ]
        })
        .collect();
    print_table(
        &["agente", "sesiones", "procesos", "en sesiones", "de fondo", "total"],
        &[false, true, true, true, true, true],
        &by_agent,
    );
    println!();
    let mut detail: Vec<Vec<String>> = sessions
        .iter()
        .map(|(row, tree)| {
            vec![
                fmt_mem(tree.bytes),
                tree.procs.to_string(),
                row.meta.agent.clone(),
                format!("{} · {}", row.project(), truncate(&row.meta.title, 40)),
                top(tree),
            ]
        })
        .collect();
    let mut background: Vec<(&String, &mem::TreeMem)> = memory.background.iter().collect();
    background.sort_by_key(|(_, tree)| std::cmp::Reverse(tree.bytes));
    detail.extend(background.iter().map(|(agent, tree)| {
        vec![
            fmt_mem(tree.bytes),
            tree.procs.to_string(),
            agent.to_string(),
            "de fondo, fuera de las sesiones".to_string(),
            top(tree),
        ]
    }));
    print_table(
        &["memoria", "procesos", "agente", "qué", "lo que más ocupa"],
        &[true, true, false, false, false],
        &detail,
    );
    Ok(())
}

/// Cuánto queda de los cupos de uso de cada agente.
pub fn limits(json: bool) -> Result<()> {
    let app = App::load()?;
    let limits = app.limits();
    let now = now_ms();
    if json {
        let value: Vec<serde_json::Value> = limits
            .iter()
            .map(|l| {
                serde_json::json!({
                    "agent": l.agent,
                    "read_at": l.at,
                    "windows": l.windows.iter().map(|w| serde_json::json!({
                        "name": w.label(), "minutes": w.minutes,
                        "used_percent": w.used_percent, "left_percent": w.left_percent(now),
                        "resets_at": w.resets_at,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if limits.is_empty() {
        println!("ningún agente dejó sus cupos anotados. {NO_LIMITS}.");
        return Ok(());
    }
    let table: Vec<Vec<String>> = limits
        .iter()
        .flat_map(|l| {
            l.windows.iter().map(move |w| {
                vec![
                    l.agent.clone(),
                    w.label(),
                    format!("{:.0}%", w.left_percent(now).floor()),
                    w.renews_in(now).map(fmt_left).unwrap_or_else(|| "—".into()),
                    w.resets_at.filter(|at| *at > now).map(local_minute).unwrap_or_default(),
                    ago(l.at, now),
                ]
            })
        })
        .collect();
    print_table(
        &["agente", "ventana", "queda", "se renueva en", "el", "leído"],
        &[false, false, true, false, false, false],
        &table,
    );
    println!(
        "\nEs la última lectura que dejó cada agente: lo gastado después, o desde otro equipo, \
         aparece con su siguiente respuesta."
    );
    Ok(())
}

/// Barra lateral junto a cada sesión abierta en una terminal que mando controla.
pub fn dock() -> Result<()> {
    let (app, rows) = fresh()?;
    let (mut done, mut out_of_reach, mut failed) = (0, 0, 0);
    // Las ventanas de otra instancia de mando se dejan como están.
    let foreign: Vec<WindowRef> = app
        .host
        .list()
        .unwrap_or_default()
        .iter()
        .filter(|w| w.foreign)
        .map(|w| w.window)
        .collect();
    let mut theirs = 0;
    for row in rows.iter().filter(|r| r.live.is_some()) {
        match row.live.as_ref().and_then(|l| l.window) {
            None => out_of_reach += 1,
            Some(window) if foreign.contains(&window) => theirs += 1,
            Some(window) => match app.attach_side(window) {
                Ok(_) => done += 1,
                Err(e) => {
                    failed += 1;
                    println!("sin barra  {} · {}: {e:#}", row.project(), row.meta.title);
                }
            },
        }
    }
    println!("{done} sesiones con barra lateral");
    if theirs > 0 {
        println!("{theirs} están en la ventana de otra instancia de mando: no se tocan");
    }
    if out_of_reach > 0 {
        println!(
            "{out_of_reach} están en una terminal que mando todavía no controla; \
             `mando doctor` dice cómo darle control"
        );
    }
    if failed > 0 {
        bail!("{failed} no se pudieron poner");
    }
    Ok(())
}

pub fn undock() -> Result<()> {
    let app = App::load()?;
    // Solo las de esta instancia.
    let sides: Vec<_> =
        app.host.list()?.into_iter().filter(|w| w.side_of.is_some() && !w.foreign).collect();
    for side in &sides {
        app.host.close(side.window)?;
    }
    println!("{} barras laterales cerradas", sides.len());
    Ok(())
}

/// `mando foo …` ejecuta `mando-foo …` si existe en PATH.
pub fn external(args: &[String]) -> Result<()> {
    let Some((name, rest)) = args.split_first() else {
        bail!("falta el subcomando");
    };
    let bin = format!("mando-{name}");
    let path = which(&bin)
        .ok_or_else(|| anyhow!("no conozco `{name}` y no hay un complemento `{bin}` en PATH"))?;
    let me = app::own_exe().unwrap_or_else(|_| PathBuf::from("mando"));
    let mut command = Command::new(path);
    if let Some(name) = config::instance() {
        command.env(config::ENV_INSTANCE, name);
    }
    let status = command
        .args(rest)
        .env("MANDO_BIN", me)
        .status()
        .with_context(|| format!("no se pudo ejecutar {bin}"))?;
    if !status.success() {
        bail!("{bin} terminó con {status}");
    }
    Ok(())
}
