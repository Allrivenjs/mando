//! Programar y escribir los «continúa»: lo que une la base, los cupos de
//! cada agente y la terminal.

use crate::app::{App, Row};
use anyhow::{Result, anyhow};
use mando_core::host::{TerminalHost, WindowRef};
use mando_core::limits::Limits;
use mando_core::nudge::{self, Nudge, State, When};
use mando_core::store::LiveRow;
use std::time::Duration;

/// Cada cuánto se mira la pantalla, tras escribir, para ver si el texto
/// quedó en la entrada de la sesión.
const LAND_POLL: Duration = Duration::from_millis(300);
/// Cuántas veces se mira antes de darlo por no escrito.
const LAND_TRIES: u32 = 8;
/// Letras del texto que se buscan en la pantalla: uno largo puede quedar
/// partido en dos renglones.
const NEEDLE_MAX: usize = 24;
/// Pasado este tiempo de su hora ya no se escribe: mando no estaba corriendo
/// (el equipo dormía) y a estas alturas puede haber alguien en esa sesión.
pub const LATE_MAX_MS: i64 = 30 * 60 * 1000;
/// Cuánto se recuerdan los que ya terminaron.
pub const KEEP_MS: i64 = 7 * 24 * 3_600_000;

/// Los cupos de un agente, entre los de todos.
pub fn limits_of<'a>(limits: &'a [Limits], agent: &str) -> Option<&'a Limits> {
    limits.iter().find(|l| l.agent == agent)
}

/// Lee cuándo: una hora (`03:30`), un plazo (`+2h`) o, vacío, cuando ese
/// agente vuelva a tener cupo.
pub fn when_from(input: &str, limits: &[Limits], agent: &str, now: i64) -> Result<When> {
    match input.trim() {
        "" => nudge::quota_to_wait(limits_of(limits, agent), now).ok_or_else(|| {
            anyhow!("no hay un cupo de {agent} por esperar: di una hora (03:30) o un plazo (+2h)")
        }),
        text => nudge::parse_when(text, chrono::Local::now()).map(When::At),
    }
}

/// A qué hora se escribiría esperando el cupo de ese agente, si dejó lectura.
pub fn quota_clock(limits: &[Limits], agent: &str, now: i64) -> Option<String> {
    let of = limits_of(limits, agent);
    let draft = Nudge {
        id: 0,
        agent: agent.to_string(),
        session: String::new(),
        title: String::new(),
        text: String::new(),
        when: nudge::quota_to_wait(of, now)?,
        window: None,
        created_at: now,
        state: State::Pending,
        done_at: None,
        note: None,
    };
    Some(draft.short(of, now))
}

/// Programa un texto para la sesión de `row`, que tiene que estar abierta en
/// una ventana a la que mando le pueda escribir. Reemplaza al que tuviera.
pub fn schedule(app: &App, row: &Row, when: When, text: Option<&str>, now: i64) -> Result<Nudge> {
    let live = row
        .live
        .as_ref()
        .ok_or_else(|| anyhow!("esa sesión no está abierta: ábrela y prográmalo después"))?;
    let window = live.window.ok_or_else(|| {
        anyhow!("esa sesión está abierta en otra terminal: mando no le puede escribir")
    })?;
    let mut nudge = Nudge {
        id: 0,
        agent: row.meta.agent.clone(),
        session: row.meta.id.clone(),
        title: row.meta.title.clone(),
        text: nudge::clean_text(text.unwrap_or(&app.cfg.nudge.text))?,
        when,
        window: Some(window),
        created_at: now,
        state: State::Pending,
        done_at: None,
        note: None,
    };
    nudge.id = app.store.add_nudge(&nudge)?;
    Ok(nudge)
}

/// Los que faltan por escribir.
pub fn pending(app: &App) -> Result<Vec<Nudge>> {
    let all = app.store.nudges(i64::MAX)?;
    Ok(all.into_iter().filter(|n| n.state == State::Pending).collect())
}

/// Qué pasó con uno al llegarle la hora.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub nudge: Nudge,
    pub sent: bool,
    /// Dónde se escribió, o por qué no.
    pub note: String,
}

impl Outcome {
    /// Una frase para la persona.
    pub fn message(&self) -> String {
        let title = mando_core::util::truncate(&self.nudge.title, 40);
        match self.sent {
            true => format!("«{}» escrito en «{title}»", self.nudge.text),
            false => format!("«{}» no se escribió en «{title}»: {}", self.nudge.text, self.note),
        }
    }
}

/// Escribe los que ya vencieron. `limits` son los cupos ya leídos, si quien
/// llama los tiene; si no, se leen solo cuando alguno espera un cupo.
pub fn run_due(app: &App, live: &[LiveRow], limits: Option<&[Limits]>, now: i64) -> Vec<Outcome> {
    let Ok(pending) = pending(app) else {
        return Vec::new();
    };
    if pending.is_empty() {
        return Vec::new();
    }
    let read;
    let limits = match limits {
        Some(limits) => limits,
        None if pending.iter().any(|n| matches!(n.when, When::Quota { .. })) => {
            read = app.limits();
            &read
        }
        None => &[],
    };
    let mut out = Vec::new();
    for nudge in pending {
        let due = nudge.due_at(limits_of(limits, &nudge.agent), now);
        if now < due {
            continue;
        }
        let late = now - due > LATE_MAX_MS;
        let window = target(live, &nudge);
        // Lo escribe quien alcanza esa ventana: una sesión que vive dentro de
        // la ventana de mando no es del vigilante, y al revés.
        if !late && window.as_ref().is_ok_and(|window| !app.host.reaches(*window)) {
            continue;
        }
        // El panel y el vigilante miran lo mismo: escribe el que lo toma.
        if !app.store.claim_nudge(nudge.id).unwrap_or(false) {
            continue;
        }
        let result = match late {
            true => Err(format!(
                "se pasó su hora ({}) sin que mando estuviera corriendo",
                nudge::clock(due, due)
            )),
            false => window.and_then(|window| {
                deliver(app.host.as_ref(), window, &nudge.text)
                    .map(|()| format!("ventana {}", window.window_id))
            }),
        };
        let (state, sent, note) = match result {
            Ok(note) => (State::Sent, true, note),
            Err(note) => (State::Failed, false, note),
        };
        // Si no se puede anotar, queda como «a medias»: no se repite.
        let _ = app.store.finish_nudge(nudge.id, state, &note, now);
        out.push(Outcome { nudge, sent, note });
    }
    let _ = app.store.prune_nudges(now - KEEP_MS);
    out
}

/// La ventana donde está ahora la sesión. Si cambió de id (el agente la
/// reanudó o la compactó), vale la ventana donde estaba mientras siga
/// habiendo ahí una sesión del mismo agente.
fn target(live: &[LiveRow], nudge: &Nudge) -> Result<WindowRef, String> {
    if let Some(row) = live.iter().find(|l| l.agent == nudge.agent && l.id == nudge.session) {
        return row.window.ok_or_else(|| "la sesión está abierta en otra terminal".to_string());
    }
    nudge
        .window
        .filter(|window| live.iter().any(|l| l.agent == nudge.agent && l.window == Some(*window)))
        .ok_or_else(|| "la sesión ya no estaba abierta".to_string())
}

/// Cuántas veces se ve `needle` en la pantalla de la ventana.
fn seen(host: &dyn TerminalHost, window: WindowRef, needle: &str) -> Result<usize, String> {
    host.read_text(window, false)
        .map(|screen| screen.matches(needle).count())
        .map_err(|e| format!("no pude leer la pantalla: {e:#}"))
}

/// Escribe `text` en la ventana y pulsa Enter, pero solo si el texto quedó a
/// la vista: es la señal de que cayó en la entrada del agente. Si hay un
/// diálogo abierto (un permiso, un menú), lo escrito no aparece, y un Enter a
/// ciegas elegiría la opción que esté marcada.
pub fn deliver(host: &dyn TerminalHost, window: WindowRef, text: &str) -> Result<(), String> {
    let needle: String = text.chars().take(NEEDLE_MAX).collect();
    let before = seen(host, window, &needle)?;
    host.send_text(window, text).map_err(|e| format!("no pude escribir: {e:#}"))?;
    let poll = if cfg!(test) { Duration::ZERO } else { LAND_POLL };
    let landed = (0..LAND_TRIES).any(|_| {
        std::thread::sleep(poll);
        seen(host, window, &needle).is_ok_and(|count| count > before)
    });
    if !landed {
        return Err("lo escribí pero no apareció en la entrada de la sesión \
                    (¿hay un diálogo abierto?): no pulsé Enter"
            .into());
    }
    // Aparte del texto: pegado a él, algunos agentes lo toman por un pegado
    // y el Enter queda como salto de línea.
    host.send_text(window, "\r").map_err(|e| format!("no pude pulsar Enter: {e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{app_typing, host_window, taken, window};
    use mando_core::host::{Gathered, Placement};
    use mando_core::limits::LimitWindow;
    use mando_core::nudge::QUOTA_MARGIN_MS;
    use mando_core::store::sample_session;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn live(agent: &str, id: &str, window_id: Option<u64>) -> LiveRow {
        LiveRow {
            agent: agent.into(),
            id: id.into(),
            pid: 1,
            cwd: "/p/x".into(),
            status: "idle".into(),
            window: window_id.map(window),
            last_seen: 0,
        }
    }

    fn row(agent: &str, id: &str, window_id: Option<u64>) -> Row {
        let mut meta = sample_session(agent, id, "/p/x", 1);
        meta.title = "Importador".into();
        Row {
            meta,
            group: "g".into(),
            pinned: false,
            hidden: false,
            live: Some(live(agent, id, window_id)),
            pending: false,
            task: None,
        }
    }

    fn app(echo: bool) -> (App, crate::app::tests::Calls, crate::app::tests::Screen) {
        app_typing(
            Placement::Tab,
            vec![host_window(5, 1, false, false)],
            None,
            Gathered::Here,
            echo,
        )
    }

    #[test]
    fn at_its_time_the_text_is_typed_and_entered_once() {
        let (app, calls, _) = app(true);
        let session = row("codex", "abc", Some(5));
        let nudge = schedule(&app, &session, When::At(2 * HOUR), None, HOUR).unwrap();
        assert_eq!((nudge.text.as_str(), nudge.window), ("continua", Some(window(5))));
        let open = [live("codex", "abc", Some(5))];

        // Antes de la hora no pasa nada.
        assert_eq!(run_due(&app, &open, None, 2 * HOUR - 1), []);
        assert_eq!(taken(&calls), Vec::<String>::new());

        let done = run_due(&app, &open, None, 2 * HOUR);
        assert_eq!(done.len(), 1);
        assert!(done[0].sent);
        assert_eq!(done[0].message(), "«continua» escrito en «Importador»");
        // El texto, y el Enter aparte.
        assert_eq!(taken(&calls), ["send 5 \"continua\"", "send 5 \"\\r\""]);

        // Ya está hecho: la siguiente pasada no lo repite.
        assert_eq!(run_due(&app, &open, None, 2 * HOUR + MIN), []);
        assert_eq!(taken(&calls), Vec::<String>::new());
        let kept = app.store.nudges(0).unwrap();
        assert_eq!((kept[0].state, kept[0].note.as_deref()), (State::Sent, Some("ventana 5")));
    }

    #[test]
    fn enter_is_not_pressed_when_the_text_does_not_show_up() {
        // Sin eco: como un diálogo de permiso, que no toma lo que se escribe.
        let (app, calls, screen) = app(false);
        // Que la palabra ya estuviera en pantalla no cuenta como escrita.
        *screen.lock().unwrap() = "› continua con el importador\n¿Permitir? 1. Sí  2. No".into();
        schedule(&app, &row("claude", "abc", Some(5)), When::At(HOUR), None, 0).unwrap();

        let done = run_due(&app, &[live("claude", "abc", Some(5))], None, HOUR);
        assert!(!done[0].sent);
        assert!(done[0].note.contains("no pulsé Enter"), "{}", done[0].note);
        assert_eq!(taken(&calls), ["send 5 \"continua\""]);
        assert_eq!(app.store.nudges(0).unwrap()[0].state, State::Failed);
    }

    #[test]
    fn a_quota_waits_for_the_window_to_renew() {
        let (app, calls, _) = app(true);
        let limits = [Limits::new(
            "codex",
            vec![
                LimitWindow::five_hours(100.0, Some(2 * HOUR)),
                LimitWindow::week(74.0, Some(90 * HOUR)),
            ],
            0,
        )
        .unwrap()];
        let when = nudge::quota_to_wait(limits_of(&limits, "codex"), HOUR).unwrap();
        assert_eq!(when, When::Quota { minutes: 300, reset: 2 * HOUR });
        assert_eq!(nudge::quota_to_wait(limits_of(&limits, "gemini"), HOUR), None);
        schedule(&app, &row("codex", "abc", Some(5)), when, Some("sigue  con\nlo tuyo"), HOUR)
            .unwrap();
        let open = [live("codex", "abc", Some(5))];

        // Recién renovada todavía no: se deja un margen.
        assert_eq!(run_due(&app, &open, Some(&limits), 2 * HOUR + MIN), []);
        let done = run_due(&app, &open, Some(&limits), 2 * HOUR + QUOTA_MARGIN_MS);
        assert!(done[0].sent);
        assert_eq!(taken(&calls), ["send 5 \"sigue con lo tuyo\"", "send 5 \"\\r\""]);
    }

    #[test]
    fn it_follows_the_window_when_the_session_changed_its_id() {
        let (app, calls, _) = app(true);
        schedule(&app, &row("claude", "vieja", Some(5)), When::At(HOUR), None, 0).unwrap();
        // El agente compactó: misma ventana, otro id.
        let done = run_due(&app, &[live("claude", "nueva", Some(5))], None, HOUR);
        assert!(done[0].sent, "{}", done[0].note);
        assert_eq!(taken(&calls).len(), 2);

        // En esa ventana ahora hay otro agente: no es la misma conversación.
        schedule(&app, &row("claude", "vieja", Some(5)), When::At(2 * HOUR), None, HOUR).unwrap();
        let done = run_due(&app, &[live("codex", "otra", Some(5))], None, 2 * HOUR);
        assert_eq!(
            (done[0].sent, done[0].note.as_str()),
            (false, "la sesión ya no estaba abierta")
        );
        assert_eq!(taken(&calls), Vec::<String>::new());
    }

    #[test]
    fn what_cannot_be_written_says_why() {
        let (app, calls, _) = app(true);
        // Cerrada, o abierta en otra terminal: no se puede programar.
        let mut closed = row("codex", "abc", Some(5));
        closed.live = None;
        let err = schedule(&app, &closed, When::At(HOUR), None, 0).unwrap_err();
        assert!(err.to_string().contains("no está abierta"));
        let err = schedule(&app, &row("codex", "abc", None), When::At(HOUR), None, 0).unwrap_err();
        assert!(err.to_string().contains("en otra terminal"));

        // Se cerró antes de su hora.
        schedule(&app, &row("codex", "abc", Some(5)), When::At(HOUR), None, 0).unwrap();
        let done = run_due(&app, &[], None, HOUR);
        assert_eq!(
            (done[0].sent, done[0].note.as_str()),
            (false, "la sesión ya no estaba abierta")
        );
        assert!(done[0].message().starts_with("«continua» no se escribió en «Importador»"));

        // mando no corría a su hora (el equipo dormía): tarde ya no se escribe.
        schedule(&app, &row("codex", "abc", Some(5)), When::At(2 * HOUR), None, HOUR).unwrap();
        let open = [live("codex", "abc", Some(5))];
        let done = run_due(&app, &open, None, 2 * HOUR + LATE_MAX_MS + 1);
        assert!(!done[0].sent);
        assert!(done[0].note.contains("se pasó su hora"), "{}", done[0].note);
        assert_eq!(taken(&calls), Vec::<String>::new());
    }

    #[test]
    fn a_new_one_replaces_the_pending_one_of_that_session() {
        let (app, calls, _) = app(true);
        let session = row("codex", "abc", Some(5));
        schedule(&app, &session, When::At(HOUR), None, 0).unwrap();
        schedule(&app, &session, When::At(3 * HOUR), None, 1).unwrap();
        assert_eq!(pending(&app).unwrap().len(), 1);
        let open = [live("codex", "abc", Some(5))];
        assert_eq!(run_due(&app, &open, None, HOUR), []);
        assert_eq!(run_due(&app, &open, None, 3 * HOUR).len(), 1);
        assert_eq!(taken(&calls).len(), 2);

        // Y quitarlo lo deja sin efecto.
        schedule(&app, &session, When::At(5 * HOUR), None, 4 * HOUR).unwrap();
        assert!(app.store.cancel_nudge("codex", "abc", 4 * HOUR).unwrap());
        assert_eq!(run_due(&app, &open, None, 5 * HOUR), []);
        assert_eq!(taken(&calls), Vec::<String>::new());
    }
}
