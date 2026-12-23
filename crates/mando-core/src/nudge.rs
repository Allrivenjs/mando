//! «Continúa»: un texto que mando escribe más tarde en la terminal de una
//! sesión abierta, para que el agente siga con lo que hacía. Se programa para
//! una hora, o para cuando el agente vuelva a tener cupo.

use crate::host::WindowRef;
use crate::limits::{LimitWindow, Limits};
use anyhow::{Result, bail};
use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone};

/// Espera tras la hora de renovación de un cupo antes de escribir: los
/// relojes no coinciden al segundo y el servicio puede tardar en soltarlo.
pub const QUOTA_MARGIN_MS: i64 = 90_000;
/// Una ventana con esto o menos por gastar no da para seguir.
const EXHAUSTED_LEFT: f64 = 1.0;
/// Lo más lejos que se puede programar.
const HORIZON_MS: i64 = 8 * 24 * 3_600_000;
/// Largo máximo del texto que se escribe: es un renglón, no un mensaje.
pub const TEXT_MAX: usize = 200;

/// Cuándo se escribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// A una hora fija, en milisegundos desde epoch.
    At(i64),
    /// Cuando el agente vuelva a tener cupo: al renovarse su ventana de
    /// `minutes`, que según la lectura de cuando se programó era en `reset`.
    Quota { minutes: u32, reset: i64 },
}

/// En qué quedó.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Pending,
    /// Alguien lo tomó para escribirlo y no dijo cómo terminó.
    Sending,
    Sent,
    Failed,
    Cancelled,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Sending => "sending",
            State::Sent => "sent",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> State {
        match text {
            "pending" => State::Pending,
            "sending" => State::Sending,
            "sent" => State::Sent,
            "cancelled" => State::Cancelled,
            _ => State::Failed,
        }
    }

    /// Cómo se le dice a la persona.
    pub fn label(self) -> &'static str {
        match self {
            State::Pending => "pendiente",
            State::Sending => "a medias",
            State::Sent => "enviado",
            State::Failed => "no enviado",
            State::Cancelled => "quitado",
        }
    }
}

/// Un texto programado para una sesión.
#[derive(Debug, Clone, PartialEq)]
pub struct Nudge {
    pub id: i64,
    pub agent: String,
    pub session: String,
    /// Título de la sesión cuando se programó, para nombrarla después.
    pub title: String,
    pub text: String,
    pub when: When,
    /// Ventana donde estaba la sesión: si para entonces cambió de id (el
    /// agente la reanudó o la compactó), se escribe en la que siga ahí.
    pub window: Option<WindowRef>,
    pub created_at: i64,
    pub state: State,
    pub done_at: Option<i64>,
    pub note: Option<String>,
}

impl Nudge {
    /// `agente:id` de la sesión.
    pub fn tag(&self) -> String {
        format!("{}:{}", self.agent, self.session)
    }

    /// Cuándo toca escribir, con lo que se sabe ahora de los cupos del
    /// agente. Para un cupo es la renovación de la ventana más el margen; si
    /// alguna otra ventana del agente está agotada, se espera también a esa:
    /// con la semana en cero, que vuelva la de 5 horas no alcanza.
    pub fn due_at(&self, limits: Option<&Limits>, now: i64) -> i64 {
        match self.when {
            When::At(at) => at,
            When::Quota { reset, .. } => {
                let blocked_until = limits
                    .into_iter()
                    .flat_map(|l| &l.windows)
                    .filter(|w| w.scope.is_none() && exhausted(w, now))
                    .filter_map(|w| w.resets_at)
                    .max();
                reset.max(blocked_until.unwrap_or(reset)) + QUOTA_MARGIN_MS
            }
        }
    }

    /// `a las 03:30`, o `cuando vuelva el cupo de 5h (00:51)`.
    pub fn describe(&self, limits: Option<&Limits>, now: i64) -> String {
        let at = clock(self.due_at(limits, now), now);
        match self.when {
            When::At(_) => format!("a las {at}"),
            When::Quota { minutes, .. } => {
                format!("cuando vuelva el cupo de {} ({at})", window_label(minutes))
            }
        }
    }

    /// Lo mismo en poco sitio: solo la hora en que toca, `03:30`.
    pub fn short(&self, limits: Option<&Limits>, now: i64) -> String {
        clock(self.due_at(limits, now), now)
    }
}

/// La ventana está agotada y todavía no se renovó.
fn exhausted(window: &LimitWindow, now: i64) -> bool {
    !window.renewed(now) && window.left_percent(now) <= EXHAUSTED_LEFT
}

/// Si a ese agente ya no le queda cupo. Uno de un solo modelo no cuenta: los
/// demás siguen disponibles.
pub fn out_of_quota(limits: Option<&Limits>, now: i64) -> bool {
    limits.is_some_and(|l| l.windows.iter().any(|w| w.scope.is_none() && exhausted(w, now)))
}

fn window_label(minutes: u32) -> String {
    LimitWindow::new(minutes, 0.0, None).label()
}

/// El cupo que hay que esperar para que `agent` pueda seguir: la ventana
/// agotada que se renueva más tarde o, si ninguna lo está, la más corta que
/// aún no se renovó. `None` si no hay lectura o el cupo ya está disponible.
pub fn quota_to_wait(limits: Option<&Limits>, now: i64) -> Option<When> {
    let open: Vec<&LimitWindow> = limits?
        .windows
        .iter()
        .filter(|w| w.scope.is_none() && w.resets_at.is_some_and(|at| at > now))
        .collect();
    let target = open
        .iter()
        .filter(|w| exhausted(w, now))
        .max_by_key(|w| w.resets_at)
        // Vienen de la más corta a la más larga.
        .or(open.first())?;
    Some(When::Quota { minutes: target.minutes, reset: target.resets_at? })
}

/// La hora local de `ms`: `03:30` si es dentro del próximo día, y con la
/// fecha delante si falta más (`12/12 03:30`).
pub fn clock(ms: i64, now: i64) -> String {
    let Some(at) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    match ms - now {
        left if left < 24 * 3_600_000 => at.format("%H:%M").to_string(),
        _ => at.format("%d/%m %H:%M").to_string(),
    }
}

/// Lee una hora (`03:30`, la próxima vez que el reloj la marque) o un plazo
/// (`+2h`, `+45m`, `+1h30m`) y devuelve el momento en milisegundos.
pub fn parse_when(input: &str, now: DateTime<Local>) -> Result<i64> {
    let text = input.trim();
    let wrong =
        || anyhow::anyhow!("no entiendo «{text}»: escribe una hora (03:30) o un plazo (+2h, +45m)");
    let at = if let Ok(time) = NaiveTime::parse_from_str(text, "%H:%M") {
        let today = now.date_naive().and_time(time);
        let local = |naive| Local.from_local_datetime(&naive).earliest();
        match local(today) {
            Some(at) if at > now => at,
            // Esa hora ya pasó hoy: es la de mañana.
            _ => local(today + Duration::days(1)).ok_or_else(wrong)?,
        }
    } else {
        now + Duration::minutes(parse_span(text).ok_or_else(wrong)?)
    };
    let left = at.timestamp_millis() - now.timestamp_millis();
    if left <= 0 {
        bail!("«{text}» no deja tiempo: tiene que ser más adelante");
    }
    if left > HORIZON_MS {
        bail!("«{text}» queda a más de ocho días: es demasiado lejos");
    }
    Ok(at.timestamp_millis())
}

/// Minutos de un plazo: `+2h`, `45m`, `1h30m`, `1h30`.
fn parse_span(text: &str) -> Option<i64> {
    let text = text.strip_prefix('+').unwrap_or(text).trim().to_lowercase();
    let (hours, minutes) = match text.split_once('h') {
        Some((h, rest)) => (h.trim().parse::<i64>().ok()?, rest.trim().to_string()),
        None => (0, text),
    };
    let minutes = match minutes.strip_suffix('m').unwrap_or(&minutes).trim() {
        "" => 0,
        // Sin horas delante, los minutos llevan su letra: `90` solo no dice qué es.
        m if hours > 0 || minutes.ends_with('m') => m.parse::<i64>().ok()?,
        _ => return None,
    };
    let total = hours.checked_mul(60)?.checked_add(minutes)?;
    (hours >= 0 && minutes >= 0 && total > 0).then_some(total)
}

/// Deja el texto en un renglón y dentro del largo permitido.
pub fn clean_text(text: &str) -> Result<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        bail!("no hay texto que escribir");
    }
    if line.chars().count() > TEXT_MAX {
        bail!("el texto pasa de {TEXT_MAX} letras: tiene que ser un renglón corto");
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn nudge(when: When) -> Nudge {
        Nudge {
            id: 1,
            agent: "codex".into(),
            session: "abc".into(),
            title: "t".into(),
            text: "continua".into(),
            when,
            window: None,
            created_at: 0,
            state: State::Pending,
            done_at: None,
            note: None,
        }
    }

    fn limits(windows: Vec<LimitWindow>) -> Limits {
        Limits::new("codex", windows, 0).unwrap()
    }

    #[test]
    fn a_fixed_time_is_due_at_that_time() {
        let n = nudge(When::At(5 * HOUR));
        assert_eq!(n.due_at(None, 0), 5 * HOUR);
        // Los cupos no la mueven.
        let spent = limits(vec![LimitWindow::week(100.0, Some(90 * HOUR))]);
        assert_eq!(n.due_at(Some(&spent), 0), 5 * HOUR);
    }

    #[test]
    fn a_quota_is_due_a_little_after_the_window_renews() {
        let n = nudge(When::Quota { minutes: 300, reset: 2 * HOUR });
        let reading = limits(vec![
            LimitWindow::five_hours(100.0, Some(2 * HOUR)),
            LimitWindow::week(74.0, Some(30 * HOUR)),
        ]);
        assert_eq!(n.due_at(Some(&reading), HOUR), 2 * HOUR + QUOTA_MARGIN_MS);
        // Sin lectura vale la hora que se anotó al programar.
        assert_eq!(n.due_at(None, HOUR), 2 * HOUR + QUOTA_MARGIN_MS);
        // Renovada la ventana, la lectura vieja ya no la frena.
        assert_eq!(n.due_at(Some(&reading), 3 * HOUR), 2 * HOUR + QUOTA_MARGIN_MS);
    }

    #[test]
    fn another_spent_window_holds_it_until_that_one_renews() {
        let n = nudge(When::Quota { minutes: 300, reset: 2 * HOUR });
        let reading = limits(vec![
            LimitWindow::five_hours(100.0, Some(2 * HOUR)),
            LimitWindow::week(99.5, Some(30 * HOUR)),
            // La de un solo modelo no frena al agente entero.
            LimitWindow::week(100.0, Some(60 * HOUR)).scoped("opus"),
        ]);
        assert_eq!(n.due_at(Some(&reading), HOUR), 30 * HOUR + QUOTA_MARGIN_MS);
        assert_eq!(
            n.describe(Some(&reading), HOUR),
            format!("cuando vuelva el cupo de 5h ({})", clock(30 * HOUR + QUOTA_MARGIN_MS, HOUR))
        );
        // Pasada la renovación de la semana, ya no hay nada que esperar.
        assert_eq!(n.due_at(Some(&reading), 31 * HOUR), 2 * HOUR + QUOTA_MARGIN_MS);
    }

    #[test]
    fn the_quota_to_wait_for_is_the_one_that_blocks() {
        let now = HOUR;
        let five = LimitWindow::five_hours(100.0, Some(2 * HOUR));
        let week = LimitWindow::week(40.0, Some(30 * HOUR));
        assert_eq!(
            quota_to_wait(Some(&limits(vec![five.clone(), week.clone()])), now),
            Some(When::Quota { minutes: 300, reset: 2 * HOUR })
        );
        // Nada agotado: la ventana más corta, que es la que se renueva antes.
        let fresh = LimitWindow::five_hours(12.0, Some(2 * HOUR));
        assert_eq!(
            quota_to_wait(Some(&limits(vec![fresh, week])), now),
            Some(When::Quota { minutes: 300, reset: 2 * HOUR })
        );
        // Agotadas las dos: la que tarda más.
        let spent_week = LimitWindow::week(100.0, Some(30 * HOUR));
        assert_eq!(
            quota_to_wait(Some(&limits(vec![five.clone(), spent_week])), now),
            Some(When::Quota { minutes: 10080, reset: 30 * HOUR })
        );
        // Ya renovada, o sin lectura: no hay qué esperar.
        assert_eq!(quota_to_wait(Some(&limits(vec![five])), 3 * HOUR), None);
        assert_eq!(quota_to_wait(None, now), None);
        let unknown = LimitWindow::five_hours(100.0, None);
        assert_eq!(quota_to_wait(Some(&limits(vec![unknown])), now), None);
    }

    #[test]
    fn a_time_is_the_next_time_the_clock_shows_it() {
        let now = Local.with_ymd_and_hms(2026, 12, 10, 22, 15, 0).single().unwrap();
        let at = |text: &str| parse_when(text, now).unwrap() - now.timestamp_millis();
        assert_eq!(at("23:00"), 45 * MIN);
        assert_eq!(at(" 3:30 "), 5 * HOUR + 15 * MIN, "esa hora ya pasó hoy: es mañana");
        assert_eq!(at("22:15"), 24 * HOUR, "la de ahora mismo es la de mañana");
        assert_eq!(at("+2h"), 2 * HOUR);
        assert_eq!(at("+45m"), 45 * MIN);
        assert_eq!(at("1h30m"), 90 * MIN);
        assert_eq!(at("+1h30"), 90 * MIN);
        assert_eq!(at("+ 90m"), 90 * MIN);
        for wrong in ["", "pronto", "25:00", "+0m", "90", "+h", "-2h", "+300h", "1:2:3"] {
            assert!(parse_when(wrong, now).is_err(), "{wrong:?} no es una hora");
        }
    }

    #[test]
    fn the_clock_adds_the_date_when_it_is_far() {
        let now = Local.with_ymd_and_hms(2026, 12, 10, 22, 15, 0).single().unwrap();
        let ms = now.timestamp_millis();
        assert_eq!(clock(ms + 45 * MIN, ms), "23:00");
        assert_eq!(clock(ms + 5 * HOUR + 15 * MIN, ms), "03:30");
        assert_eq!(clock(ms + 53 * HOUR + 15 * MIN, ms), "13/12 03:30");
    }

    #[test]
    fn the_text_is_one_short_line() {
        assert_eq!(clean_text("  continua\n con   lo tuyo ").unwrap(), "continua con lo tuyo");
        assert!(clean_text(" \n ").is_err());
        assert!(clean_text(&"x".repeat(TEXT_MAX + 1)).is_err());
    }

    #[test]
    fn states_survive_being_written_down() {
        for state in [State::Pending, State::Sending, State::Sent, State::Failed, State::Cancelled]
        {
            assert_eq!(State::parse(state.as_str()), state);
        }
        assert_eq!(State::parse("otra cosa"), State::Failed);
    }
}
