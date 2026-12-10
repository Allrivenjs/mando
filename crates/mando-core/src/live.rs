//! Qué sesiones están abiertas ahora y cuáles lo estaban antes del último
//! corte (apagado, reinicio o cierre de todas las terminales).
//!
//! Cada pasada de [`sync`] anota las sesiones vivas con su hora. Cuando se
//! detecta un corte, las que seguían vivas poco antes pasan a ser el
//! "conjunto a restaurar". No hace falta que nada avise del apagado: basta
//! con que las pasadas ocurran seguido (eso hace `mando watch`).

use crate::adapter::{AgentAdapter, LiveSession};
use crate::host::HostWindow;
use crate::proc;
use crate::store::{LiveRow, RestoreRow, Store};
use crate::util::now_ms;
use anyhow::Result;
use std::collections::HashSet;

/// Una sesión que murió hasta este tiempo antes de la última pasada todavía
/// cuenta como "abierta al momento del corte". Cubre el apagado, donde las
/// terminales mueren unos segundos antes que el vigilante.
pub const GRACE_MS: i64 = 120_000;
/// Cuánto se recuerda una sesión cerrada dentro de la tabla de vivas.
const RETAIN_MS: i64 = 600_000;

const KV_BOOT: &str = "boot_id";
const KV_LAST_SYNC: &str = "last_sync";
const KV_GUESSED: &str = "live_guessed";

/// Procesos de agentes vivos ahora, tal como los reporta cada adaptador.
pub fn collect(adapters: &[Box<dyn AgentAdapter>]) -> Vec<LiveSession> {
    adapters.iter().flat_map(|a| a.live()).collect()
}

/// Hay procesos sin id de sesión que corren en una ventana conocida: vale la
/// pena pedirle a la terminal sus etiquetas.
pub fn wants_tags(found: &[LiveSession]) -> bool {
    found.iter().any(|l| l.session_id.is_none() && l.window.is_some())
}

/// Completa el id de los procesos que corren en una ventana abierta por
/// mando: la ventana lleva la etiqueta `agente:id` de la sesión que se lanzó
/// en ella. Se exige mismo agente y misma carpeta, porque en esa ventana se
/// puede haber salido del agente y arrancado otra cosa después.
pub fn fill_from_tags(
    store: &Store,
    found: &mut [LiveSession],
    windows: &[HostWindow],
) -> Result<()> {
    for l in found.iter_mut().filter(|l| l.session_id.is_none()) {
        let Some(window) = l.window else { continue };
        let tag = windows.iter().find(|w| w.window == window).and_then(|w| w.tag.as_deref());
        let Some((agent, id)) = tag.and_then(|t| t.split_once(':')) else { continue };
        if agent == l.agent && store.session_cwd(agent, id)?.is_some_and(|cwd| cwd == l.cwd) {
            l.session_id = Some(id.to_string());
        }
    }
    Ok(())
}

/// Lee los agentes vivos, actualiza el estado y devuelve las sesiones vivas.
/// `windows` son las ventanas de la terminal, si se pudieron listar.
pub fn sync(
    store: &Store,
    adapters: &[Box<dyn AgentAdapter>],
    windows: impl FnOnce() -> Vec<HostWindow>,
) -> Result<Vec<LiveRow>> {
    let mut found = collect(adapters);
    if wants_tags(&found) {
        fill_from_tags(store, &mut found, &windows())?;
    }
    apply(store, found, &proc::boot_id(), now_ms())
}

/// Sesiones vivas según la última pasada, si ocurrió hace `max_age_ms` o
/// menos. Deja que varias vistas abiertas a la vez compartan una sola lectura
/// del sistema en vez de hacer cada una la suya.
pub fn recent(store: &Store, max_age_ms: i64, now: i64) -> Result<Option<Vec<LiveRow>>> {
    let last: Option<i64> = store.kv_get(KV_LAST_SYNC)?.and_then(|v| v.parse().ok());
    let Some(last) = last.filter(|t| (0..=max_age_ms).contains(&(now - t))) else {
        return Ok(None);
    };
    // La tabla también guarda por un rato las que ya se cerraron.
    Ok(Some(store.live_rows()?.into_iter().filter(|r| r.last_seen >= last).collect()))
}

/// Núcleo de [`sync`] sin leer el sistema, para poder probarlo.
pub fn apply(store: &Store, found: Vec<LiveSession>, boot: &str, now: i64) -> Result<Vec<LiveRow>> {
    let mut guessed: Vec<&str> =
        found.iter().filter(|l| l.session_id.is_none()).map(|l| l.agent.as_str()).collect();
    guessed.sort_unstable();
    guessed.dedup();
    store.kv_set(KV_GUESSED, &guessed.join(","))?;
    let current = resolve_ids(store, found, now)?;

    let prev_boot = store.kv_get(KV_BOOT)?;
    let prev_sync: Option<i64> = store.kv_get(KV_LAST_SYNC)?.and_then(|v| v.parse().ok());
    let previous = store.live_rows()?;

    let rebooted = prev_boot.as_deref().is_some_and(|b| b != boot);
    let alive_at_prev_sync = |r: &LiveRow| prev_sync.is_some_and(|t| r.last_seen >= t);
    let all_closed = current.is_empty() && previous.iter().any(alive_at_prev_sync);

    if rebooted || all_closed {
        let cutoff = prev_sync.unwrap_or(now) - GRACE_MS;
        let closed_at = prev_sync.unwrap_or(now);
        let to_restore: Vec<RestoreRow> = previous
            .iter()
            .filter(|r| r.last_seen >= cutoff)
            .map(|r| RestoreRow {
                agent: r.agent.clone(),
                id: r.id.clone(),
                cwd: r.cwd.clone(),
                closed_at,
            })
            .collect();
        // Un corte sin nada abierto no pisa el conjunto anterior.
        if !to_restore.is_empty() {
            store.replace_restore_set(&to_restore)?;
        }
        store.clear_live()?;
    } else {
        store.prune_live(now - RETAIN_MS)?;
    }

    for row in &current {
        store.upsert_live(row)?;
        // Si ya está abierta de nuevo, dejó de estar pendiente.
        store.remove_from_restore_set(&row.agent, &row.id)?;
    }
    store.kv_set(KV_BOOT, boot)?;
    store.kv_set(KV_LAST_SYNC, &now.to_string())?;
    Ok(current)
}

/// Pone id de sesión a los procesos cuyo agente no lo publica: la sesión más
/// reciente de ese agente en esa carpeta que no esté ya tomada.
fn resolve_ids(store: &Store, found: Vec<LiveSession>, now: i64) -> Result<Vec<LiveRow>> {
    let mut taken: HashSet<(String, String)> =
        found.iter().filter_map(|l| l.session_id.clone().map(|id| (l.agent.clone(), id))).collect();
    let mut rows = Vec::with_capacity(found.len());
    for l in found {
        let id = match l.session_id {
            Some(id) => id,
            None => {
                let candidates = store.latest_in(&l.agent, &l.cwd)?;
                let Some(id) = candidates
                    .into_iter()
                    .find(|id| !taken.contains(&(l.agent.clone(), id.clone())))
                else {
                    // Sesión recién creada que aún no está en el índice.
                    continue;
                };
                taken.insert((l.agent.clone(), id.clone()));
                id
            }
        };
        rows.push(LiveRow {
            agent: l.agent,
            id,
            pid: l.pid,
            cwd: l.cwd,
            status: l.status,
            window: l.window,
            last_seen: now,
        });
    }
    Ok(rows)
}

/// Agentes con algún proceso abierto, en la última pasada, que no dice qué
/// sesión corre. La suya se deduce de la caché: una recién creada no se ve
/// (o se confunde con la anterior de esa carpeta) hasta que la caché la lea.
pub fn guessed(store: &Store) -> Result<Vec<String>> {
    let agents = store.kv_get(KV_GUESSED)?.unwrap_or_default();
    Ok(agents.split(',').filter(|agent| !agent.is_empty()).map(String::from).collect())
}

/// Sesiones abiertas en el último corte que siguen cerradas.
pub fn pending_restore(store: &Store) -> Result<Vec<RestoreRow>> {
    let live: HashSet<(String, String)> =
        store.live_rows()?.into_iter().map(|r| (r.agent, r.id)).collect();
    Ok(store
        .restore_set()?
        .into_iter()
        .filter(|r| !live.contains(&(r.agent.clone(), r.id.clone())))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::STATUS_IDLE;
    use crate::host::WindowRef;
    use crate::store::sample_session;
    use std::path::PathBuf;

    fn live(id: Option<&str>, pid: u32, cwd: &str) -> LiveSession {
        LiveSession {
            agent: "claude".into(),
            session_id: id.map(String::from),
            pid,
            cwd: cwd.into(),
            status: STATUS_IDLE.into(),
            window: None,
        }
    }

    fn ids(rows: &[RestoreRow]) -> Vec<&str> {
        let mut v: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        v.sort();
        v
    }

    #[test]
    fn agents_that_do_not_say_which_session_they_run_are_noted() {
        let store = Store::in_memory().unwrap();
        assert!(guessed(&store).unwrap().is_empty());

        let mut silent = live(None, 2, "/p");
        silent.agent = "codex".into();
        apply(&store, vec![live(Some("a"), 1, "/p"), silent.clone(), silent], "boot1", 1_000)
            .unwrap();
        assert_eq!(guessed(&store).unwrap(), ["codex"]);

        // Al cerrarse, o si ya dicen cuál es, dejan de estar anotados.
        apply(&store, vec![live(Some("a"), 1, "/p")], "boot1", 2_000).unwrap();
        assert!(guessed(&store).unwrap().is_empty());
    }

    #[test]
    fn reboot_turns_open_sessions_into_restore_set() {
        let store = Store::in_memory().unwrap();
        apply(&store, vec![live(Some("a"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 1_000)
            .unwrap();
        apply(&store, vec![live(Some("a"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 31_000)
            .unwrap();
        assert!(pending_restore(&store).unwrap().is_empty());

        // Primer arranque tras reiniciar: nada vivo todavía.
        apply(&store, vec![], "boot2", 9_000_000).unwrap();
        let pending = pending_restore(&store).unwrap();
        assert_eq!(ids(&pending), ["a", "b"]);
        assert_eq!(pending[0].closed_at, 31_000);

        // Al reabrir una, sale del conjunto; la otra sigue pendiente.
        apply(&store, vec![live(Some("a"), 50, "/p")], "boot2", 9_030_000).unwrap();
        assert_eq!(ids(&pending_restore(&store).unwrap()), ["b"]);
    }

    #[test]
    fn sessions_closed_long_before_shutdown_are_not_restored() {
        let store = Store::in_memory().unwrap();
        apply(&store, vec![live(Some("vieja"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 0)
            .unwrap();
        // "vieja" se cierra; "b" sigue cinco minutos más.
        for t in [30_000, 150_000, 300_000] {
            apply(&store, vec![live(Some("b"), 2, "/p")], "boot1", t).unwrap();
        }
        apply(&store, vec![], "boot2", 9_000_000).unwrap();
        assert_eq!(ids(&pending_restore(&store).unwrap()), ["b"]);
    }

    #[test]
    fn sessions_killed_seconds_before_the_last_tick_are_restored() {
        let store = Store::in_memory().unwrap();
        apply(&store, vec![live(Some("a"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 0)
            .unwrap();
        // Apagando: las terminales ya murieron pero el vigilante alcanzó a
        // correr una vez más. Eso ya es un corte: todo cerrado de golpe.
        apply(&store, vec![], "boot1", 30_000).unwrap();
        assert_eq!(ids(&pending_restore(&store).unwrap()), ["a", "b"]);
        // El reinicio posterior no borra lo que se guardó.
        apply(&store, vec![], "boot2", 9_000_000).unwrap();
        assert_eq!(ids(&pending_restore(&store).unwrap()), ["a", "b"]);
    }

    #[test]
    fn closing_one_of_several_is_not_a_cut() {
        let store = Store::in_memory().unwrap();
        apply(&store, vec![live(Some("a"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 0)
            .unwrap();
        apply(&store, vec![live(Some("b"), 2, "/p")], "boot1", 30_000).unwrap();
        assert!(pending_restore(&store).unwrap().is_empty());
    }

    #[test]
    fn recent_reuses_a_fresh_pass_and_only_lists_what_is_still_open() {
        let store = Store::in_memory().unwrap();
        assert_eq!(recent(&store, 3_000, 0).unwrap(), None, "sin pasadas previas");
        apply(&store, vec![live(Some("a"), 1, "/p"), live(Some("b"), 2, "/p")], "boot1", 10_000)
            .unwrap();
        apply(&store, vec![live(Some("b"), 2, "/p")], "boot1", 20_000).unwrap();

        // `a` sigue en la tabla un rato, pero ya no está abierta.
        let rows = recent(&store, 3_000, 21_000).unwrap().unwrap();
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(recent(&store, 3_000, 24_000).unwrap(), None, "pasada vieja");
        assert_eq!(recent(&store, 3_000, 19_000).unwrap(), None, "reloj hacia atrás");
    }

    #[test]
    fn window_tags_identify_sessions_the_agent_does_not_announce() {
        let store = Store::in_memory().unwrap();
        for (id, cwd, at) in [("vieja", "/p", 100), ("nueva", "/p", 300), ("ajena", "/otra", 200)] {
            let s = sample_session("codex", id, cwd, at);
            store.apply_index("codex", &[(id.into(), "fp".into(), Some(s))], &[]).unwrap();
        }
        let window = |id| WindowRef { host_pid: 9, window_id: id };
        let host_window = |id, tag: Option<&str>| HostWindow {
            window: window(id),
            tab_id: id,
            os_window_id: 1,
            title: String::new(),
            cwd: PathBuf::from("/p"),
            tag: tag.map(String::from),
            group: None,
            focused: false,
            active: false,
            columns: 80,
            pid: 0,
            side_of: None,
            home: false,
            app: false,
            foreign: false,
        };
        let proc_in = |pid, win: Option<u64>| LiveSession {
            agent: "codex".into(),
            session_id: None,
            pid,
            cwd: "/p".into(),
            status: STATUS_IDLE.into(),
            window: win.map(window),
        };
        let mut found = vec![
            proc_in(1, Some(1)),
            proc_in(2, Some(2)),
            proc_in(3, Some(3)),
            proc_in(4, Some(4)),
            proc_in(5, None),
        ];
        assert!(wants_tags(&found));
        let windows = [
            host_window(1, Some("codex:vieja")),
            // Etiqueta de otro agente, de otra carpeta, y ventana sin etiqueta: no valen.
            host_window(2, Some("claude:vieja")),
            host_window(3, Some("codex:ajena")),
            host_window(4, None),
        ];
        fill_from_tags(&store, &mut found, &windows).unwrap();
        let ids: Vec<Option<&str>> = found.iter().map(|l| l.session_id.as_deref()).collect();
        assert_eq!(ids, [Some("vieja"), None, None, None, None]);

        // La reanudada es la vieja aunque haya una más reciente en la carpeta;
        // los demás procesos se reparten las que quedan libres.
        let rows = apply(&store, found, "boot1", 1_000).unwrap();
        let got: Vec<(u32, &str)> = rows.iter().map(|r| (r.pid, r.id.as_str())).collect();
        assert_eq!(got, [(1, "vieja"), (2, "nueva")]);
    }

    #[test]
    fn unknown_ids_resolve_to_most_recent_free_session_in_folder() {
        let store = Store::in_memory().unwrap();
        for (id, at) in [("vieja", 100), ("media", 200), ("nueva", 300)] {
            let s = sample_session("claude", id, "/p", at);
            store.apply_index("claude", &[(id.into(), "fp".into(), Some(s))], &[]).unwrap();
        }
        let rows = apply(
            &store,
            vec![
                live(None, 1, "/p"),
                live(Some("nueva"), 2, "/p"),
                live(None, 3, "/p"),
                live(None, 4, "/otra"),
            ],
            "boot1",
            1_000,
        )
        .unwrap();
        let got: Vec<(u32, &str)> = rows.iter().map(|r| (r.pid, r.id.as_str())).collect();
        // "nueva" ya la declara el pid 2; los otros toman las siguientes.
        // El de "/otra" no tiene sesión indexada y se omite.
        assert_eq!(got, [(1, "media"), (2, "nueva"), (3, "vieja")]);
    }
}
