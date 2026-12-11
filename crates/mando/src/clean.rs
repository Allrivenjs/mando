//! `mando clean`: saca del disco sesiones que ya no se usan.
//!
//! Nada se borra sin haberlo mostrado antes, y nunca lo que está abierto,
//! fijado, pendiente de restaurar, con un «continúa» programado o recién
//! tocado. Qué archivos son de cada sesión lo dice su adaptador
//! (`AgentAdapter::owned_paths`); de los agentes que guardan todo junto mando
//! no borra. El consumo de lo borrado se sigue contando.

use crate::CleanArgs;
use crate::app::{self, App, Row};
use crate::cmd::print_table;
use crate::tui::count;
use anyhow::{Result, anyhow, bail};
use mando_core::nudge::State;
use mando_core::store::LiveRow;
use mando_core::util::{fmt_size, home, now_ms, rel_short, tildify, truncate};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const DAY_MS: i64 = 86_400_000;
/// Lo tocado hace menos que esto no se borra: puede estar en uso sin que
/// mando lo vea abierto.
const RECENT_MS: i64 = 15 * 60 * 1000;
/// Hasta cuántas sesiones se muestran una por una; con más, por carpeta.
const ONE_BY_ONE: usize = 12;
/// Carpetas que se muestran antes de resumir las demás.
const FOLDERS_SHOWN: usize = 20;
/// Lo que hay que escribir para confirmar.
const WORD: &str = "borrar";

/// `30d`, `8w`, `6m` (meses de 30 días), `1y`; un número solo son días.
fn parse_age(text: &str) -> Result<i64> {
    let wrong = || anyhow!("`{text}` no es un tiempo: usa 30d, 8w, 6m (meses) o 1y");
    let clean = text.trim().to_lowercase();
    let split = clean.find(|c: char| !c.is_ascii_digit()).unwrap_or(clean.len());
    let (number, unit) = clean.split_at(split);
    let days = match unit {
        "" | "d" => 1,
        "w" => 7,
        "m" => 30,
        "y" => 365,
        _ => return Err(wrong()),
    };
    let number: i64 = number.parse().map_err(|_| wrong())?;
    number.checked_mul(days * DAY_MS).ok_or_else(wrong)
}

/// Por qué una sesión no se toca.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kept {
    Open,
    Scheduled,
    Pending,
    Pinned,
    Recent,
}

impl Kept {
    /// Dicho de una sola: «está abierta».
    fn why(self) -> &'static str {
        match self {
            Kept::Open => "está abierta",
            Kept::Scheduled => "tiene un «continúa» programado",
            Kept::Pending => "está pendiente de restaurar",
            Kept::Pinned => "está fijada",
            Kept::Recent => "se usó hace menos de 15 minutos",
        }
    }

    /// Dicho de varias: «2 abiertas».
    fn many(self, n: usize) -> String {
        match self {
            Kept::Open => count(n, "abierta", "abiertas"),
            Kept::Scheduled => format!("{n} con «continúa» programado"),
            Kept::Pending => count(n, "pendiente de restaurar", "pendientes de restaurar"),
            Kept::Pinned => count(n, "fijada", "fijadas"),
            Kept::Recent => count(n, "recién usada", "recién usadas"),
        }
    }
}

/// Algo que un agente tiene guardado: una conversación que mando lista, o un
/// transcrito que no (una corrida automática, un subagente suelto, un archivo
/// vacío, una carpeta que la configuración ignora).
struct Item<'a> {
    agent: &'a str,
    name: &'a str,
    id: String,
    row: Option<&'a Row>,
    /// Lo que es suyo en disco, la conversación primero. `None` si de ese
    /// agente mando no borra.
    paths: Option<Vec<PathBuf>>,
    bytes: u64,
    /// Última actividad: la de la conversación o la de sus archivos, la que
    /// sea más nueva.
    last: i64,
    kept: Option<Kept>,
}

impl Item<'_> {
    fn removable(&self) -> bool {
        self.paths.is_some() && self.kept.is_none()
    }

    fn older_than(&self, age: i64, now: i64) -> bool {
        now - self.last >= age
    }
}

/// Cuánto ocupa una ruta (un archivo o una carpeta entera) y cuándo se tocó
/// por última vez algo de dentro. No sigue enlaces.
fn measure(path: &Path, bytes: &mut u64, touched: &mut i64) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            measure(&entry.path(), bytes, touched);
        }
        return;
    }
    *bytes += meta.len();
    let modified = meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    if let Some(since_epoch) = modified {
        *touched = (*touched).max(since_epoch.as_millis() as i64);
    }
}

/// Si esa ruta se puede borrar sin riesgo de llevarse algo más: absoluta,
/// con nombre propio, sin subir de nivel, y que no sea la carpeta personal
/// ni una que la contenga.
fn safe(path: &Path, home: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && !path.components().any(|part| matches!(part, Component::ParentDir))
        && !home.starts_with(path)
}

/// Borra una ruta, sea archivo o carpeta. Un enlace se quita él, nunca
/// aquello a lo que apunta. Que ya no exista no es un error.
fn remove(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return fs::remove_dir_all(path);
    }
    // En Windows un enlace a una carpeta se quita como carpeta.
    fs::remove_file(path).or_else(|e| fs::remove_dir(path).map_err(|_| e))
}

/// Borra todo lo de una sesión. La conversación va de última: si algo falla
/// antes, la sesión sigue en la lista y se puede reintentar.
fn remove_all(paths: &[PathBuf]) -> Result<(), (PathBuf, io::Error)> {
    paths.iter().rev().try_for_each(|path| remove(path).map_err(|e| (path.clone(), e)))
}

/// Todo lo que los agentes tienen guardado, medido.
fn inventory<'a>(
    app: &'a App,
    rows: &'a [Row],
    live: &[LiveRow],
    now: i64,
) -> Result<Vec<Item<'a>>> {
    let by_key: HashMap<(&str, &str), &Row> =
        rows.iter().map(|row| ((row.meta.agent.as_str(), row.meta.id.as_str()), row)).collect();
    let open: HashSet<(&str, &str)> =
        live.iter().map(|live| (live.agent.as_str(), live.id.as_str())).collect();
    let nudges = app.store.nudges(now)?;
    let scheduled: HashSet<(&str, &str)> = nudges
        .iter()
        .filter(|nudge| matches!(nudge.state, State::Pending | State::Sending))
        .map(|nudge| (nudge.agent.as_str(), nudge.session.as_str()))
        .collect();
    let home = home();

    let mut items = Vec::new();
    for adapter in &app.adapters {
        let sources = match adapter.list_sources() {
            Ok(sources) => sources,
            Err(e) => {
                eprintln!("aviso: {}: {e:#}", adapter.id());
                continue;
            }
        };
        for src in sources {
            let key = (adapter.id(), src.id.as_str());
            let row = by_key.get(&key).copied();
            let paths = adapter
                .owned_paths(&src)
                .map(|paths| paths.into_iter().filter(|p| safe(p, &home)).collect::<Vec<_>>())
                .filter(|paths| !paths.is_empty());
            let (mut bytes, mut touched) = (0, 0);
            for path in paths.iter().flatten() {
                measure(path, &mut bytes, &mut touched);
            }
            let last = row.map_or(touched, |row| row.meta.last_active.max(touched));
            let kept = if open.contains(&key) {
                Some(Kept::Open)
            } else if scheduled.contains(&key) {
                Some(Kept::Scheduled)
            } else if row.is_some_and(|row| row.pending) {
                Some(Kept::Pending)
            } else if row.is_some_and(|row| row.pinned) {
                Some(Kept::Pinned)
            } else if now - last < RECENT_MS {
                Some(Kept::Recent)
            } else {
                None
            };
            items.push(Item {
                agent: adapter.id(),
                name: adapter.name(),
                id: src.id,
                row,
                paths,
                bytes,
                last,
                kept,
            });
        }
    }
    Ok(items)
}

/// Qué se pidió limpiar.
struct Wanted<'a> {
    /// Sesiones nombradas una por una.
    keys: Option<HashSet<(&'a str, &'a str)>>,
    older: Option<i64>,
    agent: Option<&'a str>,
    /// La carpeta pedida, tal cual y resuelta: vale la que coincida.
    dirs: Vec<PathBuf>,
    unlisted: bool,
}

impl<'a> Wanted<'a> {
    fn from(args: &'a CleanArgs, rows: &'a [Row]) -> Result<Wanted<'a>> {
        let keys = match args.sessions.is_empty() {
            true => None,
            false => Some(
                args.sessions
                    .iter()
                    .map(|reference| {
                        let row = app::find(rows, reference)?;
                        Ok((row.meta.agent.as_str(), row.meta.id.as_str()))
                    })
                    .collect::<Result<_>>()?,
            ),
        };
        let mut dirs = Vec::new();
        if let Some(dir) = &args.dir {
            let full = match dir.is_absolute() {
                true => dir.clone(),
                false => std::env::current_dir()?.join(dir),
            };
            dirs.extend(fs::canonicalize(&full).ok().filter(|real| *real != full));
            dirs.push(full);
        }
        Ok(Wanted {
            keys,
            older: args.older_than.as_deref().map(parse_age).transpose()?,
            agent: args.agent.as_deref(),
            dirs,
            unlisted: args.unlisted,
        })
    }

    /// Si se pidió limpiar algo; sin nada, solo se muestra el resumen.
    fn any(&self) -> bool {
        self.keys.is_some() || self.older.is_some() || !self.dirs.is_empty()
    }

    fn takes(&self, item: &Item, now: i64) -> bool {
        if let Some(keys) = &self.keys {
            return keys.contains(&(item.agent, item.id.as_str()));
        }
        if self.agent.is_some_and(|agent| agent != item.agent) {
            return false;
        }
        let old = self.older.is_none_or(|age| item.older_than(age, now));
        match item.row {
            Some(row) => {
                old && (self.dirs.is_empty()
                    || self.dirs.iter().any(|dir| row.meta.cwd.starts_with(dir)))
            }
            // Lo que no se lista no tiene carpeta conocida: solo entra por
            // antigüedad, y pidiéndolo.
            None => self.unlisted && self.older.is_some() && self.dirs.is_empty() && old,
        }
    }
}

/// El final de un texto largo, que en una ruta es lo que la distingue.
fn tail(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    match chars.len() <= max {
        true => text.to_string(),
        false => format!("…{}", chars[chars.len() + 1 - max..].iter().collect::<String>()),
    }
}

/// `169 · 290 MB`, o un guion si no hay ninguna.
fn tally(items: &[&Item]) -> String {
    match items.len() {
        0 => "—".into(),
        n => format!("{n} · {}", fmt_size(items.iter().map(|item| item.bytes).sum())),
    }
}

/// Sin criterio: cuánto hay guardado y cuánto se podría limpiar.
fn summary(items: &[Item], agent: Option<&str>, now: i64) {
    let mine: Vec<&Item> =
        items.iter().filter(|item| agent.is_none_or(|agent| agent == item.agent)).collect();
    let listed: Vec<&Item> = mine.iter().copied().filter(|item| item.row.is_some()).collect();
    if mine.is_empty() {
        println!("No hay sesiones guardadas.");
        return;
    }

    let mut agents: Vec<(&str, &str)> = Vec::new();
    for item in &listed {
        if !agents.contains(&(item.agent, item.name)) {
            agents.push((item.agent, item.name));
        }
    }
    let mut table = Vec::new();
    let mut fixed: Vec<&str> = Vec::new();
    for (id, name) in &agents {
        let of_agent: Vec<&Item> =
            listed.iter().copied().filter(|item| item.agent == *id).collect();
        if of_agent.iter().all(|item| item.paths.is_none()) {
            fixed.push(name);
            table.push(vec![
                name.to_string(),
                of_agent.len().to_string(),
                "—".into(),
                "—".into(),
                "—".into(),
            ]);
            continue;
        }
        let older = |days: i64| -> Vec<&Item> {
            of_agent
                .iter()
                .copied()
                .filter(|item| item.removable() && item.older_than(days * DAY_MS, now))
                .collect()
        };
        table.push(vec![
            name.to_string(),
            of_agent.len().to_string(),
            fmt_size(of_agent.iter().map(|item| item.bytes).sum()),
            tally(&older(30)),
            tally(&older(90)),
        ]);
    }
    if !table.is_empty() {
        println!("Sesiones guardadas en disco\n");
        print_table(
            &["agente", "sesiones", "espacio", "más de 30 días", "más de 90 días"],
            &[false, true, true, true, true],
            &table,
        );
    }

    let unlisted: Vec<&Item> =
        mine.iter().copied().filter(|item| item.row.is_none() && item.paths.is_some()).collect();
    if !unlisted.is_empty() {
        println!(
            "\nAdemás, {} que mando no lista (corridas automáticas, subagentes sueltos, \
             archivos vacíos, carpetas ignoradas): {}.",
            count(unlisted.len(), "transcrito", "transcritos"),
            fmt_size(unlisted.iter().map(|item| item.bytes).sum()),
        );
    }
    let kept = listed.iter().filter(|item| item.paths.is_some() && item.kept.is_some()).count();
    if kept > 0 {
        println!(
            "No se tocan nunca las abiertas, fijadas, pendientes de restaurar o recién usadas: \
             ahora {kept}."
        );
    }
    for name in fixed {
        println!("De {name} mando no borra: se limpia desde el propio agente.");
    }

    println!("\nPara limpiar (muestra qué se iría y pregunta antes de borrar):\n");
    println!("  mando clean --older-than 90d              sin actividad hace más de 90 días");
    println!("  mando clean --older-than 90d --unlisted   también lo que mando no lista");
    println!("  mando clean --dir <carpeta>               las de un proyecto");
    println!("  mando clean <id>                          una sesión (el id sale en `mando ls`)");
}

/// Lo que se va a borrar y lo que se deja, antes de preguntar.
fn plan(chosen: &[&Item], skipped: &[&Item], named: bool, now: i64) {
    let sessions = chosen.iter().filter(|item| item.row.is_some()).count();
    let unlisted = chosen.len() - sessions;
    let mut what = Vec::new();
    if sessions > 0 {
        what.push(count(sessions, "sesión", "sesiones"));
    }
    if unlisted > 0 {
        what.push(count(unlisted, "transcrito sin listar", "transcritos sin listar"));
    }
    if !chosen.is_empty() {
        let bytes: u64 = chosen.iter().map(|item| item.bytes).sum();
        println!("Para borrar: {} · {}\n", what.join(" y "), fmt_size(bytes));
    }

    if !chosen.is_empty() && unlisted == 0 && chosen.len() <= ONE_BY_ONE {
        let table: Vec<Vec<String>> = chosen
            .iter()
            .filter_map(|item| Some((item, item.row?)))
            .map(|(item, row)| {
                vec![
                    item.name.to_string(),
                    truncate(&row.project(), 24),
                    truncate(&row.meta.title, 48),
                    rel_short(item.last, now),
                    fmt_size(item.bytes),
                    item.id.chars().take(8).collect(),
                ]
            })
            .collect();
        print_table(
            &["agente", "proyecto", "título", "hace", "espacio", "id"],
            &[false, false, false, true, true, false],
            &table,
        );
    } else if !chosen.is_empty() {
        // Por carpeta: (agente, carpeta) → cuántas, cuánto y la más reciente.
        let mut folders: BTreeMap<(&str, Option<&Path>), (usize, u64, i64)> = BTreeMap::new();
        for item in chosen {
            let key = (item.name, item.row.map(|row| row.meta.cwd.as_path()));
            let entry = folders.entry(key).or_default();
            *entry = (entry.0 + 1, entry.1 + item.bytes, entry.2.max(item.last));
        }
        let mut folders: Vec<_> = folders.into_iter().collect();
        folders.sort_by_key(|(_, (_, bytes, _))| std::cmp::Reverse(*bytes));
        let table: Vec<Vec<String>> = folders
            .iter()
            .take(FOLDERS_SHOWN)
            .map(|((name, cwd), (many, bytes, last))| {
                vec![
                    name.to_string(),
                    cwd.map_or("(sin listar)".into(), |cwd| tail(&tildify(cwd), 48)),
                    many.to_string(),
                    fmt_size(*bytes),
                    rel_short(*last, now),
                ]
            })
            .collect();
        print_table(
            &["agente", "carpeta", "sesiones", "espacio", "hace"],
            &[false, false, true, true, true],
            &table,
        );
        if folders.len() > FOLDERS_SHOWN {
            let rest = &folders[FOLDERS_SHOWN..];
            println!(
                "… y {} más: {} · {}",
                count(rest.len(), "carpeta", "carpetas"),
                count(rest.iter().map(|(_, (many, ..))| many).sum(), "sesión", "sesiones"),
                fmt_size(rest.iter().map(|(_, (_, bytes, _))| bytes).sum()),
            );
        }
    }

    // Lo que casa con lo pedido y se queda como está.
    let mut notes = Vec::new();
    if named {
        for item in skipped {
            let why = match item.kept {
                Some(kept) if item.paths.is_some() => kept.why().to_string(),
                _ => format!("de {} mando no borra", item.name),
            };
            notes.push(format!(
                "No se borra {}: {why}.",
                item.id.chars().take(8).collect::<String>()
            ));
        }
    } else {
        let mut reasons: BTreeMap<Kept, usize> = BTreeMap::new();
        let mut fixed: BTreeMap<&str, usize> = BTreeMap::new();
        for item in skipped {
            match item.kept {
                Some(kept) if item.paths.is_some() => *reasons.entry(kept).or_default() += 1,
                _ => *fixed.entry(item.name).or_default() += 1,
            }
        }
        if !reasons.is_empty() {
            let parts: Vec<String> = reasons.iter().map(|(kept, n)| kept.many(*n)).collect();
            notes.push(format!("No se tocan: {}.", parts.join(" · ")));
        }
        for (name, n) in fixed {
            notes.push(format!(
                "De {name} mando no borra ({n} con ese criterio): se limpia desde el propio agente."
            ));
        }
    }
    if !notes.is_empty() && !chosen.is_empty() {
        println!();
    }
    notes.iter().for_each(|note| println!("{note}"));
}

/// Pregunta antes de borrar. Sin una persona delante no hay a quién
/// preguntar: no se borra.
fn confirm() -> Result<bool> {
    if !io::stdin().is_terminal() {
        println!("\nNada se borró: para borrar sin que pregunte, agrega --yes.");
        return Ok(false);
    }
    print!(
        "\nEsto no se puede deshacer. El consumo ya contado se conserva.\n\
         Escribe «{WORD}» para continuar: "
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let yes = answer.trim().eq_ignore_ascii_case(WORD);
    if !yes {
        println!("Nada se borró.");
    }
    Ok(yes)
}

/// Borra lo elegido. Devuelve cuántas se fueron, cuánto se liberó y lo que
/// no se pudo borrar.
fn delete(app: &App, chosen: &[&Item]) -> Result<(usize, u64, Vec<String>)> {
    let mut by_agent: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for item in chosen {
        by_agent.entry(item.agent).or_default().push(item);
    }
    let (mut done, mut bytes, mut errors) = (0, 0, Vec::new());
    for (agent, items) in by_agent {
        // Antes de borrar: su consumo queda guardado aparte, lo note quien
        // lo note primero (este proceso, el vigilante o una ventana abierta).
        let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
        app.store.keep_usage(agent, &ids)?;
        let mut gone = Vec::new();
        for item in items {
            match remove_all(item.paths.as_deref().unwrap_or_default()) {
                Ok(()) => {
                    gone.push(item.id.clone());
                    done += 1;
                    bytes += item.bytes;
                }
                Err((path, e)) => errors.push(format!("{}: {e}", path.display())),
            }
        }
        app.store.apply_index(agent, &[], &gone)?;
    }
    Ok((done, bytes, errors))
}

pub fn run(args: CleanArgs) -> Result<()> {
    let app = App::load()?;
    let stats = app.reindex()?;
    for e in &stats.errors {
        eprintln!("aviso: {e}");
    }
    let live = app.sync_live()?;
    let rows = app.rows(&live)?;
    let now = now_ms();
    if let Some(agent) = &args.agent {
        app.adapter(agent)?;
    }
    let wanted = Wanted::from(&args, &rows)?;
    let items = inventory(&app, &rows, &live, now)?;
    if !wanted.any() {
        summary(&items, wanted.agent, now);
        return Ok(());
    }

    let named = wanted.keys.is_some();
    let (chosen, skipped): (Vec<&Item>, Vec<&Item>) =
        items.iter().filter(|item| wanted.takes(item, now)).partition(|item| item.removable());
    plan(&chosen, &skipped, named, now);
    if chosen.is_empty() {
        if named {
            bail!("no se borró nada");
        }
        println!("No hay nada que borrar con ese criterio.");
        return Ok(());
    }
    if args.dry_run {
        println!("\nNada se borró (--dry-run).");
        return Ok(());
    }
    if !args.yes && !confirm()? {
        return Ok(());
    }

    let (done, bytes, errors) = delete(&app, &chosen)?;
    println!(
        "\n{} · {} liberados.",
        match done {
            1 => "1 borrada".to_string(),
            n => format!("{n} borradas"),
        },
        fmt_size(bytes)
    );
    for error in &errors {
        eprintln!("no se pudo borrar {error}");
    }
    if !errors.is_empty() {
        bail!("{} quedaron sin borrar", count(errors.len(), "ruta", "rutas"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_days_weeks_months_or_years() {
        assert_eq!(parse_age("30d").unwrap(), 30 * DAY_MS);
        assert_eq!(parse_age("45").unwrap(), 45 * DAY_MS);
        assert_eq!(parse_age("8w").unwrap(), 56 * DAY_MS);
        assert_eq!(parse_age("6M").unwrap(), 180 * DAY_MS);
        assert_eq!(parse_age(" 1y ").unwrap(), 365 * DAY_MS);
        assert_eq!(parse_age("0d").unwrap(), 0);
        for wrong in ["", "d", "tres", "3h", "-5d", "1.5d", "99999999999999999999d"] {
            assert!(parse_age(wrong).is_err(), "{wrong:?} no es un tiempo");
        }
    }

    #[test]
    fn only_paths_that_cannot_take_anything_else_are_removed() {
        let home = Path::new(if cfg!(windows) { r"C:\Users\ana" } else { "/home/ana" });
        let inside = home.join(".claude").join("projects").join("x").join("a.jsonl");
        assert!(safe(&inside, home));
        assert!(!safe(home, home), "la carpeta personal, nunca");
        assert!(!safe(home.parent().unwrap(), home), "ni una que la contenga");
        assert!(!safe(Path::new("a.jsonl"), home), "ni una ruta suelta");
        assert!(!safe(&home.join(".claude").join(".."), home));
        assert!(!safe(&home.join(".claude").join("..").join("otro"), home));
    }

    #[test]
    fn a_folder_is_measured_whole_and_removed_whole() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("sesión");
        fs::create_dir_all(session.join("subagents")).unwrap();
        fs::write(session.join("subagents").join("uno.jsonl"), "12345").unwrap();
        fs::write(session.join("nota.json"), "123").unwrap();
        let file = dir.path().join("sesión.jsonl");
        fs::write(&file, "1234567").unwrap();

        let (mut bytes, mut touched) = (0, 0);
        measure(&session, &mut bytes, &mut touched);
        measure(&file, &mut bytes, &mut touched);
        measure(&dir.path().join("no-existe"), &mut bytes, &mut touched);
        assert_eq!(bytes, 15);
        assert!(now_ms() - touched < 60_000, "lo acabo de escribir");

        let other = dir.path().join("otra.jsonl");
        fs::write(&other, "se queda").unwrap();
        remove_all(&[file.clone(), session.clone(), dir.path().join("no-existe")]).unwrap();
        assert!(!file.exists() && !session.exists());
        assert!(other.exists(), "lo de al lado no se toca");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_removed_without_touching_what_it_points_to() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("de-verdad");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("valioso.txt"), "no me borres").unwrap();
        let session = dir.path().join("sesión");
        fs::create_dir_all(&session).unwrap();
        std::os::unix::fs::symlink(&real, session.join("enlace")).unwrap();
        let link = dir.path().join("suelto");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let (mut bytes, mut touched) = (0, 0);
        measure(&session, &mut bytes, &mut touched);
        assert!(bytes < 100, "no cuenta lo que hay al otro lado del enlace");

        remove_all(&[link.clone(), session.clone()]).unwrap();
        assert!(!link.exists() && !session.exists());
        assert_eq!(fs::read_to_string(real.join("valioso.txt")).unwrap(), "no me borres");
    }

    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(tail("~/andes/api", 20), "~/andes/api");
        assert_eq!(tail("~/proyectos/andes/api", 10), "…andes/api");
        assert_eq!(tail("~/proyectos/andes/api", 10).chars().count(), 10);
    }
}
