//! Cupos de uso de un agente: cuánto queda de cada ventana (5 horas, semana).
//!
//! Solo se muestra lo que el propio agente dejó anotado en disco; mando no
//! consulta ningún servicio ni toca credenciales.

use serde::Serialize;

const FIVE_HOURS: u32 = 300;
const WEEK: u32 = 7 * 24 * 60;
/// Letras del nombre de un modelo en la etiqueta corta de su ventana.
const SHORT_SCOPE: usize = 6;

/// Una ventana de uso.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LimitWindow {
    /// Duración en minutos: 300 son 5 horas y 10080 una semana.
    pub minutes: u32,
    /// Porcentaje gastado cuando se tomó la lectura.
    pub used_percent: f64,
    /// Cuándo se renueva, en milisegundos desde epoch.
    pub resets_at: Option<i64>,
    /// A qué se limita, si no es a todo el uso: un modelo (`fable`, `opus`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl LimitWindow {
    pub fn new(minutes: u32, used_percent: f64, resets_at: Option<i64>) -> Self {
        LimitWindow { minutes, used_percent, resets_at, scope: None }
    }

    pub fn five_hours(used_percent: f64, resets_at: Option<i64>) -> Self {
        LimitWindow::new(FIVE_HOURS, used_percent, resets_at)
    }

    pub fn week(used_percent: f64, resets_at: Option<i64>) -> Self {
        LimitWindow::new(WEEK, used_percent, resets_at)
    }

    /// La misma ventana, pero solo de ese modelo o producto.
    pub fn scoped(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_string());
        self
    }

    /// La ventana ya se renovó: la lectura quedó vieja y está entera otra vez.
    pub fn renewed(&self, now: i64) -> bool {
        self.resets_at.is_some_and(|at| at <= now)
    }

    /// Porcentaje que queda, entre 0 y 100.
    pub fn left_percent(&self, now: i64) -> f64 {
        if self.renewed(now) {
            return 100.0;
        }
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }

    /// Milisegundos hasta que se renueva, si se sabe y aún no pasó.
    pub fn renews_in(&self, now: i64) -> Option<i64> {
        self.resets_at.map(|at| at - now).filter(|left| *left > 0)
    }

    /// Nombre corto de la ventana: `5h`, `semana`, `3d`. La de un solo
    /// modelo lleva su nombre: `sem fable`.
    pub fn label(&self) -> String {
        let span = match self.minutes {
            WEEK => "semana".to_string(),
            m if m % (24 * 60) == 0 => format!("{}d", m / (24 * 60)),
            m if m % 60 == 0 => format!("{}h", m / 60),
            m => format!("{m}m"),
        };
        match (&self.scope, self.minutes) {
            (Some(scope), WEEK) => format!("sem {scope}"),
            (Some(scope), _) => format!("{span} {scope}"),
            (None, _) => span,
        }
    }

    /// Lo mismo en pocas letras, para donde no hay sitio: `sem`, o el
    /// nombre del modelo si la ventana es solo suya.
    pub fn short_label(&self) -> String {
        match (&self.scope, self.minutes) {
            (Some(scope), _) => scope.chars().take(SHORT_SCOPE).collect(),
            (None, WEEK) => "sem".to_string(),
            (None, _) => self.label(),
        }
    }
}

/// Lectura de los cupos de un agente.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Limits {
    pub agent: String,
    /// De la ventana más corta a la más larga.
    pub windows: Vec<LimitWindow>,
    /// Cuándo se tomó la lectura, en milisegundos desde epoch. Lo gastado
    /// después, o desde otro equipo, no está incluido.
    pub at: i64,
}

impl Limits {
    pub fn new(agent: &str, mut windows: Vec<LimitWindow>, at: i64) -> Option<Limits> {
        if windows.is_empty() {
            return None;
        }
        // Dentro de una misma duración, primero la de todo el uso.
        windows.sort_by(|a, b| (a.minutes, &a.scope).cmp(&(b.minutes, &b.scope)));
        Some(Limits { agent: agent.to_string(), windows, at })
    }
}

/// Tiempo que falta, compacto: `45m`, `2h 10m`, `6d 4h`.
pub fn fmt_left(ms: i64) -> String {
    let minutes = (ms.max(0) + 59_999) / 60_000;
    let (days, hours, mins) = (minutes / 1440, (minutes % 1440) / 60, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{mins}m"),
        (0, _) if mins == 0 => format!("{hours}h"),
        (0, _) => format!("{hours}h {mins}m"),
        (_, 0) => format!("{days}d"),
        _ => format!("{days}d {hours}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    #[test]
    fn a_window_of_one_model_carries_its_name_and_goes_after_the_general_one() {
        let limits = Limits::new(
            "claude",
            vec![
                LimitWindow::week(40.0, None).scoped("fable"),
                LimitWindow::week(10.0, None),
                LimitWindow::five_hours(5.0, None),
            ],
            0,
        )
        .unwrap();
        let labels: Vec<String> = limits.windows.iter().map(LimitWindow::label).collect();
        assert_eq!(labels, ["5h", "semana", "sem fable"]);
        let short: Vec<String> = limits.windows.iter().map(LimitWindow::short_label).collect();
        assert_eq!(short, ["5h", "sem", "fable"]);
    }

    #[test]
    fn what_is_left_is_the_rest_until_the_window_renews() {
        let w = LimitWindow::five_hours(58.0, Some(10 * HOUR));
        assert_eq!(w.left_percent(8 * HOUR), 42.0);
        assert_eq!(w.renews_in(8 * HOUR), Some(2 * HOUR));
        // Pasada la hora, la lectura vieja ya no vale: está entera.
        assert!(w.renewed(10 * HOUR));
        assert_eq!(w.left_percent(11 * HOUR), 100.0);
        assert_eq!(w.renews_in(11 * HOUR), None);
        // Un agente que reporta de más no deja un resto negativo.
        assert_eq!(LimitWindow::week(104.0, None).left_percent(0), 0.0);
    }

    #[test]
    fn windows_are_named_by_their_length_and_sorted() {
        let limits = Limits::new(
            "codex",
            vec![LimitWindow::week(1.0, None), LimitWindow::five_hours(2.0, None)],
            0,
        )
        .unwrap();
        let labels: Vec<String> = limits.windows.iter().map(LimitWindow::label).collect();
        assert_eq!(labels, ["5h", "semana"]);
        let odd = |minutes| LimitWindow::new(minutes, 0.0, None).label();
        assert_eq!((odd(4320), odd(120), odd(90)), ("3d".into(), "2h".into(), "90m".into()));
        assert_eq!(Limits::new("x", Vec::new(), 0), None);
    }

    #[test]
    fn time_left_is_compact() {
        let min = 60_000;
        assert_eq!(fmt_left(30_000), "1m");
        assert_eq!(fmt_left(45 * min), "45m");
        assert_eq!(fmt_left(2 * HOUR), "2h");
        assert_eq!(fmt_left(2 * HOUR + 10 * min), "2h 10m");
        assert_eq!(fmt_left(6 * 24 * HOUR + 4 * HOUR + 5 * min), "6d 4h");
        assert_eq!(fmt_left(3 * 24 * HOUR), "3d");
        assert_eq!(fmt_left(-5), "0m");
    }
}
