//! Tablero de consumo: cuánto gastan los agentes por día, semana o mes, y
//! cómo se reparte por agente, grupo, modelo y tipo de token.
//!
//! Cada agente tiene siempre el mismo color, en la gráfica y en su barra, y
//! el color nunca va solo: lo acompañan el nombre y el valor.

use crate::theme::Theme;
use crate::usage::Filter;
use chrono::{Datelike, Duration, NaiveDate};
use mando_core::groups::GroupResolver;
use mando_core::model::Usage;
use mando_core::store::UsageRow;
use mando_core::util::{fmt_cost, fmt_cost_marked, fmt_tokens, truncate};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::{HashMap, HashSet};

/// Orden fijo de los agentes: decide su color y su lugar en la pila, así
/// que no cambia con el filtro ni con quién gasta más. Uno que no esté
/// aquí va a «otros».
pub const AGENTS: [&str; 6] = ["claude", "codex", "gemini", "opencode", "cursor", "agy"];
/// Lugares de la pila: los agentes y «otros».
pub const SLOTS: usize = AGENTS.len() + 1;
const OTHERS: &str = "otros";
const MONTHS: [&str; 12] =
    ["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"];
/// Bloques de un octavo: hacia arriba para las columnas, hacia la derecha
/// para las barras.
const UP: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
const RIGHT: [&str; 9] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];
/// Línea de referencia: va en el borde de arriba de la celda, justo donde
/// está el valor que marca.
const GRID: &str = "▔";
/// Ancho máximo de una columna con su separación: con pocos tramos se
/// ensanchan para ocupar la gráfica, hasta aquí.
const SLOT_MAX: usize = 12;
/// Renglones de cada reparto (agente, grupo, modelo).
const PART_ROWS: usize = 6;
/// Alto mínimo de la gráfica con su marco.
const CHART_MIN: u16 = 8;
/// Totales, sus nombres y los tipos de token, con el marco.
const SUMMARY_HEIGHT: u16 = 5;
const NAME_MAX: usize = 18;
/// Ancho del porcentaje de un reparto: hasta `100%`.
const SHARE_W: usize = 4;

/// De cuánto es cada columna de la gráfica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Day,
    Week,
    Month,
}

impl Scale {
    pub fn next(self) -> Scale {
        match self {
            Scale::Day => Scale::Week,
            Scale::Week => Scale::Month,
            Scale::Month => Scale::Day,
        }
    }

    /// Cuántos tramos se miran.
    pub fn buckets(self) -> u32 {
        match self {
            Scale::Day => 30,
            Scale::Week | Scale::Month => 12,
        }
    }

    pub fn unit(self) -> &'static str {
        match self {
            Scale::Day => "día",
            Scale::Week => "semana",
            Scale::Month => "mes",
        }
    }

    pub fn span(self) -> &'static str {
        match self {
            Scale::Day => "últimos 30 días",
            Scale::Week => "últimas 12 semanas",
            Scale::Month => "últimos 12 meses",
        }
    }

    fn previous(self) -> &'static str {
        match self {
            Scale::Day => "30 días antes",
            Scale::Week => "12 semanas antes",
            Scale::Month => "12 meses antes",
        }
    }

    /// Primer día del tramo que contiene a `day`. Las semanas empiezan el lunes.
    fn start_of(self, day: NaiveDate) -> NaiveDate {
        match self {
            Scale::Day => day,
            Scale::Week => day - Duration::days(i64::from(day.weekday().num_days_from_monday())),
            Scale::Month => day.with_day(1).unwrap_or(day),
        }
    }

    /// Meses desde el año 0, para restar meses sin tropezar con sus largos.
    fn month_number(day: NaiveDate) -> i32 {
        day.year() * 12 + day.month0() as i32
    }

    /// El comienzo del tramo que está `count` tramos antes del que empieza
    /// en `start`.
    fn back(self, start: NaiveDate, count: u32) -> NaiveDate {
        match self {
            Scale::Day => start - Duration::days(i64::from(count)),
            Scale::Week => start - Duration::days(7 * i64::from(count)),
            Scale::Month => {
                let months = Self::month_number(start) - count as i32;
                NaiveDate::from_ymd_opt(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, 1)
                    .unwrap_or(start)
            }
        }
    }

    /// En qué tramo cae `day`, contando desde el que empieza en `first`.
    /// Negativo si es anterior.
    fn index(self, first: NaiveDate, day: NaiveDate) -> i64 {
        match self {
            Scale::Day => (day - first).num_days(),
            Scale::Week => (day - first).num_days().div_euclid(7),
            Scale::Month => i64::from(Self::month_number(day) - Self::month_number(first)),
        }
    }

    /// Desde qué día hay que leer: el rango que se muestra y otro igual
    /// antes, para comparar.
    pub fn since(self, today: NaiveDate) -> String {
        self.back(self.start_of(today), self.buckets() * 2 - 1).format("%Y-%m-%d").to_string()
    }

    /// Cómo se nombra el tramo que empieza en `start`. Con `year`, un mes
    /// dice también de qué año es.
    fn label(self, start: NaiveDate, year: bool) -> String {
        let month = MONTHS[start.month0() as usize % 12];
        match self {
            Scale::Day | Scale::Week => format!("{} {month}", start.day()),
            Scale::Month if year => format!("{month} {:02}", start.year().rem_euclid(100)),
            Scale::Month => month.to_string(),
        }
    }

    /// Si el tramo lleva su nombre bajo la gráfica cuando hay sitio: de los
    /// días, solo los lunes.
    fn labelled(self, start: NaiveDate) -> bool {
        self != Scale::Day || start.weekday() == chrono::Weekday::Mon
    }
}

/// Qué se mide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// Todos los tokens.
    Tokens,
    /// Sin la lectura de caché, que es casi todo el volumen y casi nada
    /// del trabajo: entrada, salida y escritura de caché.
    Fresh,
    /// Lo que cada agente dice que costó. Los que no lo dicen quedan en cero.
    Cost,
}

impl Metric {
    pub fn next(self) -> Metric {
        match self {
            Metric::Tokens => Metric::Fresh,
            Metric::Fresh => Metric::Cost,
            Metric::Cost => Metric::Tokens,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Metric::Tokens => "tokens",
            Metric::Fresh => "tokens sin caché leída",
            Metric::Cost => "costo≈",
        }
    }

    fn of(self, row: &UsageRow) -> f64 {
        let u = &row.usage;
        match self {
            Metric::Tokens => u.total() as f64,
            Metric::Fresh => (u.input + u.output + u.cache_write) as f64,
            Metric::Cost => row.cost_usd.unwrap_or(0.0),
        }
    }

    pub fn fmt(self, value: f64) -> String {
        match self {
            Metric::Cost => fmt_cost(Some(value)),
            _ => fmt_tokens(value.round() as u64),
        }
    }

    /// Valor de una marca del eje: redondo, sin decimales que no dicen nada.
    fn axis(self, value: f64) -> String {
        let (scaled, unit) = match value {
            v if v >= 1e9 => (v / 1e9, "G"),
            v if v >= 1e6 => (v / 1e6, "M"),
            v if v >= 1e3 => (v / 1e3, "k"),
            v => (v, ""),
        };
        let number = format!("{scaled:.2}");
        let number = number.trim_end_matches('0').trim_end_matches('.');
        match self {
            Metric::Cost => format!("${number}{unit}"),
            _ => format!("{number}{unit}"),
        }
    }
}

/// Una parte del consumo: un agente, un grupo, un modelo.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: String,
    pub value: f64,
    pub sessions: usize,
    /// Lugar fijo en la pila, si es un agente: de ahí sale su color.
    pub slot: Option<usize>,
    /// Tuvo consumo sin costo reportado: su costo no es cero, no se sabe.
    pub unpriced: bool,
}

/// Un tramo de la gráfica.
#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    pub start: NaiveDate,
    /// Consumo de cada agente, por su lugar fijo.
    pub values: [f64; SLOTS],
}

impl Bucket {
    pub fn total(&self) -> f64 {
        self.values.iter().sum()
    }
}

/// Todo lo que muestra el tablero, ya sumado.
#[derive(Debug, Clone, PartialEq)]
pub struct Dash {
    pub scale: Scale,
    pub metric: Metric,
    /// Del más viejo al más nuevo; el último es el tramo en curso.
    pub buckets: Vec<Bucket>,
    /// Los agentes con consumo, en su orden fijo.
    pub agents: Vec<Part>,
    /// De mayor a menor.
    pub groups: Vec<Part>,
    pub projects: Vec<Part>,
    pub models: Vec<Part>,
    pub usage: Usage,
    pub cost: Option<f64>,
    /// Hay consumo sin costo reportado: la suma queda corta.
    pub cost_partial: bool,
    pub sessions: usize,
    /// Total del rango, en la métrica elegida.
    pub total: f64,
    /// Lo mismo en el rango anterior, de igual largo.
    pub previous: f64,
    pub today: f64,
    /// Días que cubre el rango hasta hoy.
    pub days: i64,
}

impl Dash {
    /// El tramo de más consumo.
    pub fn peak(&self) -> Option<&Bucket> {
        self.buckets
            .iter()
            .filter(|b| b.total() > 0.0)
            .max_by(|a, b| a.total().total_cmp(&b.total()))
    }

    pub fn average(&self) -> f64 {
        self.total / self.days.max(1) as f64
    }

    /// Cuánto cambió frente al rango anterior: `0.12` es 12 % más.
    pub fn change(&self) -> Option<f64> {
        (self.previous > 0.0).then(|| (self.total - self.previous) / self.previous)
    }
}

fn slot_of(agent: &str) -> usize {
    AGENTS.iter().position(|a| *a == agent).unwrap_or(AGENTS.len())
}

fn slot_name(slot: usize) -> &'static str {
    AGENTS.get(slot).copied().unwrap_or(OTHERS)
}

#[derive(Default)]
struct Tally {
    value: f64,
    sessions: HashSet<(String, String)>,
    unpriced: bool,
}

#[derive(Default)]
struct Tallies(HashMap<String, Tally>);

impl Tallies {
    fn add(&mut self, key: &str, row: &UsageRow, value: f64) {
        let tally = self.0.entry(key.to_string()).or_default();
        tally.value += value;
        tally.unpriced |= row.cost_usd.is_none() && !row.usage.is_zero();
        tally.sessions.insert((row.agent.clone(), row.id.clone()));
    }

    /// De mayor a menor; a igual valor, por nombre.
    fn parts(self) -> Vec<Part> {
        let mut parts: Vec<Part> = self
            .0
            .into_iter()
            .map(|(name, t)| Part {
                name,
                value: t.value,
                sessions: t.sessions.len(),
                slot: None,
                unpriced: t.unpriced,
            })
            .collect();
        parts.sort_by(|a, b| b.value.total_cmp(&a.value).then_with(|| a.name.cmp(&b.name)));
        parts
    }
}

/// Suma el uso para el tablero. `rows` debe venir desde [`Scale::since`].
pub fn build(
    rows: &[UsageRow],
    resolver: &GroupResolver,
    filter: Filter,
    scale: Scale,
    metric: Metric,
    today: NaiveDate,
) -> Dash {
    let count = i64::from(scale.buckets());
    let first = scale.back(scale.start_of(today), scale.buckets() - 1);
    let mut buckets: Vec<Bucket> = (0..scale.buckets())
        .rev()
        .map(|back| Bucket { start: scale.back(scale.start_of(today), back), values: [0.0; SLOTS] })
        .collect();
    let (mut groups, mut projects, mut models) =
        (Tallies::default(), Tallies::default(), Tallies::default());
    let mut agents: [Tally; SLOTS] = Default::default();
    let mut sessions: HashSet<(String, String)> = HashSet::new();
    let (mut usage, mut cost, mut cost_partial) = (Usage::default(), None::<f64>, false);
    let (mut total, mut previous, mut today_value) = (0.0, 0.0, 0.0);
    for row in rows {
        // Carpetas ignoradas quedan fuera también del uso.
        let Some(group) = resolver.resolve(&row.cwd) else { continue };
        if filter.group.is_some_and(|g| g != group) || filter.agent.is_some_and(|a| a != row.agent)
        {
            continue;
        }
        let Ok(day) = NaiveDate::parse_from_str(&row.day, "%Y-%m-%d") else { continue };
        let value = metric.of(row);
        let index = scale.index(first, day);
        if index < 0 {
            if index >= -count {
                previous += value;
            }
            continue;
        }
        let Some(bucket) = usize::try_from(index).ok().and_then(|i| buckets.get_mut(i)) else {
            continue;
        };
        let slot = slot_of(&row.agent);
        bucket.values[slot] += value;
        agents[slot].value += value;
        agents[slot].unpriced |= row.cost_usd.is_none() && !row.usage.is_zero();
        agents[slot].sessions.insert((row.agent.clone(), row.id.clone()));
        groups.add(&group, row, value);
        let project = row.cwd.file_name().map(|n| n.to_string_lossy().into_owned());
        projects.add(project.as_deref().unwrap_or("/"), row, value);
        models.add(&row.model, row, value);
        sessions.insert((row.agent.clone(), row.id.clone()));
        usage.add(&row.usage);
        match row.cost_usd {
            Some(c) => cost = Some(cost.unwrap_or(0.0) + c),
            None => cost_partial |= !row.usage.is_zero(),
        }
        cost_partial |= row.cost_partial;
        total += value;
        if day == today {
            today_value += value;
        }
    }
    let agents = agents
        .into_iter()
        .enumerate()
        .filter(|(_, tally)| tally.value > 0.0 || !tally.sessions.is_empty())
        .map(|(slot, tally)| Part {
            name: slot_name(slot).to_string(),
            value: tally.value,
            sessions: tally.sessions.len(),
            slot: Some(slot),
            unpriced: tally.unpriced,
        })
        .collect();
    Dash {
        scale,
        metric,
        buckets,
        agents,
        groups: groups.parts(),
        projects: projects.parts(),
        models: models.parts(),
        usage,
        cost,
        cost_partial,
        sessions: sessions.len(),
        total,
        previous,
        today: today_value,
        days: (today - first).num_days() + 1,
    }
}

// ---- dibujo -----------------------------------------------------------------

fn width_of(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

/// El tope del eje: el primer número redondo que no queda por debajo.
fn nice_ceil(value: f64) -> f64 {
    if value <= 0.0 {
        return 1.0;
    }
    let magnitude = 10f64.powf(value.log10().floor());
    [1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|candidate| *candidate >= value)
        .unwrap_or(value)
}

/// Un tramo de una columna, en octavos de celda desde abajo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    slot: usize,
    start: usize,
    end: usize,
}

/// La pila de un tramo, con `eighths` octavos para el tope del eje.
fn stack(bucket: &Bucket, top: f64, eighths: usize) -> Vec<Segment> {
    let mut segments = Vec::new();
    let (mut sum, mut at) = (0.0, 0);
    let total = bucket.total();
    for (slot, value) in bucket.values.iter().enumerate().filter(|(_, v)| **v > 0.0) {
        sum += value;
        let mut end = ((sum / top) * eighths as f64).round() as usize;
        // Lo que hubo se ve, aunque sea poco: el redondeo no lo borra.
        if sum >= total && end == 0 {
            end = 1;
        }
        let end = end.min(eighths);
        if end > at {
            segments.push(Segment { slot, start: at, end });
            at = end;
        }
    }
    segments
}

/// Qué va en la celda `row` (0 es la de abajo) de una columna: cuántos
/// octavos llenos, de qué serie y, si la pila sigue arriba, qué serie ocupa
/// el resto de la celda.
fn cell(segments: &[Segment], row: usize) -> Option<(usize, usize, Option<usize>)> {
    let (low, high) = (row * 8, row * 8 + 8);
    let inside: Vec<(usize, usize)> = segments
        .iter()
        .filter_map(|s| {
            let (from, to) = (s.start.max(low), s.end.min(high));
            (to > from).then(|| (s.slot, to - from))
        })
        .collect();
    let (first, rest) = inside.split_first()?;
    let covered: usize = inside.iter().map(|(_, len)| len).sum();
    // La que más ocupa; a igual tamaño, la de más abajo.
    let largest = |parts: &[(usize, usize)]| {
        parts.iter().fold(None::<(usize, usize)>, |best, part| match best {
            Some(best) if best.1 >= part.1 => Some(best),
            _ => Some(*part),
        })
    };
    if covered < 8 {
        // La pila termina en esta celda: una sola serie cabe, la que más ocupa.
        return largest(&inside).map(|(slot, _)| (covered, slot, None));
    }
    Some((first.1, first.0, largest(rest).map(|(slot, _)| slot)))
}

/// Las líneas de la gráfica: columnas apiladas por agente, el eje, los
/// nombres de los tramos y la leyenda.
fn chart_lines(theme: &Theme, dash: &Dash, width: usize, height: usize) -> Vec<Line<'static>> {
    let max = dash.buckets.iter().map(Bucket::total).fold(0.0, f64::max);
    if max <= 0.0 {
        let empty = truncate("Sin consumo registrado en este período.", width);
        return vec![Line::styled(empty, theme.muted())];
    }
    let top = nice_ceil(max);
    let (top_label, mid_label) = (dash.metric.axis(top), dash.metric.axis(top / 2.0));
    let axis = top_label.chars().count().max(mid_label.chars().count()) + 1;
    let legend = height >= 6;
    let rows = height.saturating_sub(1 + usize::from(legend));
    // Par: la marca de la mitad cae justo entre dos celdas.
    let rows = rows - rows % 2;
    if rows < 2 || width < axis + 4 {
        return vec![Line::styled(truncate("Falta sitio para la gráfica.", width), theme.muted())];
    }
    let plot = width - axis;
    // Si no caben todos los tramos, quedan los más recientes.
    let shown = dash.buckets.len().min(plot);
    let buckets = &dash.buckets[dash.buckets.len() - shown..];
    let slot = (plot / shown).clamp(1, SLOT_MAX);
    let gap = match slot {
        1 => 0,
        2..=5 => 1,
        _ => 2,
    };
    let bar = slot - gap;
    let stacks: Vec<Vec<Segment>> = buckets.iter().map(|b| stack(b, top, rows * 8)).collect();

    let mut lines = Vec::with_capacity(rows + 2);
    for row in (0..rows).rev() {
        let mark = match row {
            r if r == rows - 1 => Some(&top_label),
            r if r + 1 == rows / 2 => Some(&mid_label),
            _ => None,
        };
        let label = mark.map(String::as_str).unwrap_or_default();
        let mut spans = vec![Span::styled(format!("{label:>w$} ", w = axis - 1), theme.muted())];
        // Donde no hay columna, la línea de referencia en sus renglones.
        let empty = |cells: usize| match mark {
            Some(_) => Span::styled(GRID.repeat(cells), theme.faint()),
            None => Span::raw(" ".repeat(cells)),
        };
        for segments in &stacks {
            match cell(segments, row) {
                Some((level, fg, above)) => {
                    let mut style = theme.series(fg);
                    if let Some(color) = above.and_then(|slot| theme.series(slot).fg) {
                        style = style.bg(color);
                    }
                    spans.push(Span::styled(UP[level.min(8)].repeat(bar), style));
                }
                None => spans.push(empty(bar)),
            }
            spans.push(empty(gap));
        }
        spans.push(empty(plot.saturating_sub(shown * slot)));
        lines.push(Line::from(spans));
    }

    // Nombres de los tramos, donde quepan sin pisarse.
    let mut names = vec![' '; plot];
    let mut free = 0;
    for (i, bucket) in buckets.iter().enumerate() {
        if !dash.scale.labelled(bucket.start) {
            continue;
        }
        let year = i == 0 || bucket.start.month() == 1;
        let label: Vec<char> = dash.scale.label(bucket.start, year).chars().collect();
        let at = i * slot;
        if at >= free && at + label.len() <= plot {
            names[at..at + label.len()].copy_from_slice(&label);
            free = at + label.len() + 1;
        }
    }
    let names: String = names.into_iter().collect();
    lines.push(Line::styled(format!("{}{}", " ".repeat(axis), names.trim_end()), theme.muted()));

    if legend {
        let mut spans = vec![Span::raw(" ".repeat(axis))];
        for part in &dash.agents {
            // Un agente que no dice su costo no costó cero: no se sabe.
            let value = if dash.metric == Metric::Cost && part.value == 0.0 && part.unpriced {
                "no lo reporta".to_string()
            } else {
                dash.metric.fmt(part.value)
            };
            let entry = [
                Span::styled("■ ", part.slot.map_or(theme.neutral(), |slot| theme.series(slot))),
                Span::raw(part.name.clone()),
                Span::styled(format!(" {value}   "), theme.muted()),
            ];
            if width_of(&spans) + width_of(&entry) > width {
                break;
            }
            spans.extend(entry);
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Las cifras de arriba: valor en grande y debajo qué es.
fn tiles(dash: &Dash) -> Vec<(String, String)> {
    let metric = dash.metric;
    let cost = fmt_cost_marked(dash.cost, dash.cost_partial);
    let mut tiles = match metric {
        Metric::Cost => vec![
            (cost, metric.label().to_string()),
            (fmt_tokens(dash.usage.total()), "tokens".to_string()),
        ],
        _ => {
            vec![(metric.fmt(dash.total), metric.label().to_string()), (cost, "costo≈".to_string())]
        }
    };
    tiles.push((dash.sessions.to_string(), "sesiones".into()));
    tiles.push((metric.fmt(dash.today), "hoy".into()));
    tiles.push((metric.fmt(dash.average()), "promedio por día".into()));
    if let Some(peak) = dash.peak() {
        let when = dash.scale.label(peak.start, dash.scale == Scale::Month);
        tiles.push((metric.fmt(peak.total()), format!("pico · {when}")));
    }
    if let Some(change) = dash.change() {
        // La flecha y el signo dicen hacia dónde; no depende del color.
        let arrow = if change >= 0.0 { "▲ +" } else { "▼ −" };
        tiles.push((
            format!("{arrow}{:.0} %", change.abs() * 100.0),
            format!("vs. {}", dash.scale.previous()),
        ));
    }
    tiles
}

fn share(value: f64, total: f64) -> String {
    if total <= 0.0 {
        return "—".into();
    }
    match value * 100.0 / total {
        p if p > 0.0 && p < 0.5 => "<1%".into(),
        p => format!("{p:.0}%"),
    }
}

/// Cómo se reparten los tokens por tipo, en una línea: con cantidades si
/// caben, solo los porcentajes si no.
fn kinds_line(theme: &Theme, usage: &Usage, width: usize) -> Line<'static> {
    let total = usage.total() as f64;
    let kinds = [
        ("entrada", usage.input),
        ("salida", usage.output),
        ("caché leída", usage.cache_read),
        ("caché escrita", usage.cache_write),
    ];
    let build = |amounts: bool| {
        let mut spans = Vec::new();
        for (i, (name, tokens)) in kinds.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled("  ·  ", theme.faint()));
            }
            spans.push(Span::styled(format!("{name} "), theme.muted()));
            if amounts {
                spans.push(Span::raw(format!("{} ", fmt_tokens(*tokens))));
            }
            spans.push(Span::styled(share(*tokens as f64, total), theme.muted()));
        }
        spans
    };
    let fit = [build(true), build(false)].into_iter().find(|spans| width_of(spans) <= width);
    Line::from(fit.unwrap_or_default())
}

fn summary_lines(theme: &Theme, dash: &Dash, width: usize) -> Vec<Line<'static>> {
    let (mut values, mut names) = (Vec::new(), Vec::new());
    let mut used = 0;
    for (value, name) in tiles(dash) {
        let cells = value.chars().count().max(name.chars().count()) + 3;
        if used + cells > width {
            break;
        }
        used += cells;
        values.push(Span::styled(format!("{value:<cells$}"), theme.strong()));
        names.push(Span::styled(format!("{name:<cells$}"), theme.muted()));
    }
    vec![Line::from(values), Line::from(names), kinds_line(theme, &dash.usage, width)]
}

/// Un reparto en barras: nombre, barra, valor y qué parte del total es.
/// Lo que no cabe en `rows` renglones se suma en «otros».
fn part_lines(
    theme: &Theme,
    parts: &[Part],
    metric: Metric,
    width: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let total: f64 = parts.iter().map(|p| p.value).sum();
    let mut shown: Vec<Part> = parts.iter().filter(|p| p.value > 0.0).cloned().collect();
    if shown.is_empty() || rows == 0 {
        let why = if metric == Metric::Cost && parts.iter().any(|p| p.unpriced) {
            "Sin costo reportado."
        } else {
            "Sin consumo."
        };
        return vec![Line::styled(truncate(why, width), theme.muted())];
    }
    if shown.len() > rows {
        let rest = shown.split_off(rows - 1);
        shown.push(Part {
            name: format!("{OTHERS} ({})", rest.len()),
            value: rest.iter().map(|p| p.value).sum(),
            sessions: rest.iter().map(|p| p.sessions).sum(),
            slot: None,
            unpriced: rest.iter().any(|p| p.unpriced),
        });
    }
    let longest = |text: &dyn Fn(&Part) -> String| {
        shown.iter().map(|p| text(p).chars().count()).max().unwrap_or(0)
    };
    let value_w = longest(&|p| metric.fmt(p.value));
    // Nombre y valor, y el porcentaje si se pide: lo que no puede faltar.
    let fixed =
        |name_w: usize, share: bool| name_w + 1 + value_w + usize::from(share) * (1 + SHARE_W);
    let wanted = longest(&|p| p.name.clone()).min(NAME_MAX).min((width / 3).max(4));
    // Con poco ancho se va primero el porcentaje y después se corta el nombre.
    let (name_w, with_share) = if fixed(wanted, true) <= width {
        (wanted, true)
    } else if fixed(wanted, false) <= width {
        (wanted, false)
    } else {
        (width.saturating_sub(value_w + 1), false)
    };
    if name_w == 0 {
        return shown
            .iter()
            .map(|part| Line::raw(truncate(&metric.fmt(part.value), width)))
            .collect();
    }
    // Lo que sobra, menos su separación, es de la barra.
    let bar_w = width.saturating_sub(fixed(name_w, with_share) + 1);
    let max = shown.iter().map(|p| p.value).fold(0.0, f64::max);
    shown
        .iter()
        .map(|part| {
            let mut spans = vec![Span::raw(format!(
                "{:<name_w$} ",
                truncate(&part.name, name_w),
                name_w = name_w
            ))];
            if bar_w >= 4 {
                let eighths = ((part.value / max) * (bar_w * 8) as f64).round() as usize;
                let eighths = eighths.clamp(1, bar_w * 8);
                let (full, rest) = (eighths / 8, eighths % 8);
                let mut bar = "█".repeat(full);
                if rest > 0 {
                    bar.push_str(RIGHT[rest]);
                }
                let style: Style = part.slot.map_or(theme.neutral(), |slot| theme.series(slot));
                spans.push(Span::styled(format!("{bar:<bar_w$} "), style));
            }
            spans.push(Span::raw(format!("{:>value_w$}", metric.fmt(part.value))));
            if with_share {
                spans.push(Span::styled(
                    format!(" {:>SHARE_W$}", share(part.value, total)),
                    theme.muted(),
                ));
            }
            Line::from(spans)
        })
        .collect()
}

/// Dibuja el tablero. `scope` dice a qué se limita (grupo, agente), ya con
/// su separador, o va vacío.
pub fn draw(frame: &mut Frame, area: Rect, theme: &Theme, dash: &Dash, scope: &str) {
    let parts_height = PART_ROWS as u16 + 2;
    let with_parts = area.height >= SUMMARY_HEIGHT + CHART_MIN + parts_height;
    let [summary, chart, parts] = Layout::vertical([
        Constraint::Length(SUMMARY_HEIGHT),
        Constraint::Min(0),
        Constraint::Length(if with_parts { parts_height } else { 0 }),
    ])
    .areas(area);

    let block = theme.pane(format!("Tablero · {}{scope}", dash.scale.span()));
    let inner = block.inner(summary);
    let lines = summary_lines(theme, dash, usize::from(inner.width));
    frame.render_widget(Paragraph::new(lines).block(block), summary);

    let block = theme.pane(format!("Por {} · {}", dash.scale.unit(), dash.metric.label()));
    let inner = block.inner(chart);
    let lines = chart_lines(theme, dash, usize::from(inner.width), usize::from(inner.height));
    frame.render_widget(Paragraph::new(lines).block(block), chart);

    if !with_parts {
        return;
    }
    // Filtrando por un grupo, su reparto interesante es por proyecto.
    let (second_title, second) = if dash.groups.len() > 1 {
        ("Por grupo", &dash.groups)
    } else {
        ("Por proyecto", &dash.projects)
    };
    let panes: Vec<(&str, &Vec<Part>)> =
        vec![("Por agente", &dash.agents), (second_title, second), ("Por modelo", &dash.models)];
    let count = match parts.width {
        0..=69 => 1,
        70..=119 => 2,
        _ => 3,
    };
    let areas = Layout::horizontal(vec![Constraint::Ratio(1, count as u32); count]).split(parts);
    for ((title, list), area) in panes.into_iter().zip(areas.iter()) {
        let block = theme.pane(title);
        let inner = block.inner(*area);
        let lines = part_lines(theme, list, dash.metric, usize::from(inner.width), PART_ROWS);
        frame.render_widget(Paragraph::new(lines).block(block), *area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mando_core::config::Config;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    fn row(
        agent: &str,
        id: &str,
        cwd: &str,
        date: &str,
        tokens: u64,
        cost: Option<f64>,
    ) -> UsageRow {
        UsageRow {
            agent: agent.into(),
            id: id.into(),
            cwd: cwd.into(),
            day: date.into(),
            model: format!("{agent}-modelo"),
            usage: Usage {
                input: tokens / 10,
                output: tokens / 10,
                cache_read: tokens * 8 / 10,
                cache_write: 0,
            },
            cost_usd: cost,
            cost_partial: false,
        }
    }

    fn resolver() -> GroupResolver {
        GroupResolver::new(&Config::default(), Vec::new()).unwrap()
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Hoy es miércoles 9 de diciembre de 2026.
    const TODAY: &str = "2026-12-09";

    fn fixture() -> Vec<UsageRow> {
        vec![
            row("claude", "a", "/p/hub", "2026-12-09", 400, Some(4.0)),
            row("claude", "a", "/p/hub", "2026-12-08", 200, Some(2.0)),
            row("codex", "b", "/p/api", "2026-12-08", 100, None),
            row("claude", "c", "/p/hub", "2026-11-30", 300, Some(3.0)),
            row("aider", "d", "/p/api", "2026-11-12", 50, None),
            // El rango anterior: del 11 de octubre al 9 de noviembre.
            row("claude", "e", "/p/hub", "2026-11-01", 500, Some(5.0)),
            // Más viejo que eso no cuenta para nada.
            row("claude", "f", "/p/hub", "2026-09-01", 9_000, Some(90.0)),
        ]
    }

    /// Color de una celda como lo pintaría la terminal de referencia.
    fn css(color: ratatui::style::Color, fallback: &str) -> String {
        use ratatui::style::Color;
        match color {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Color::Blue => "#89b4fa".into(),
            Color::Green => "#a6e3a1".into(),
            Color::Yellow => "#f9e2af".into(),
            Color::Red | Color::LightRed => "#f38ba8".into(),
            Color::Magenta => "#f5c2e7".into(),
            Color::Cyan => "#94e2d5".into(),
            _ => fallback.into(),
        }
    }

    /// Dibuja el tablero con datos reales, sin terminal:
    /// `MANDO_DASH_DB=/ruta/copia.db MANDO_DASH_OUT=/carpeta cargo test -p mando real_board -- --ignored --nocapture`.
    /// Deja el texto en la salida y, con `MANDO_DASH_OUT`, una página por
    /// vista con los colores.
    #[test]
    #[ignore]
    fn real_board() {
        use mando_core::host::TermColors;
        use mando_core::store::Store;
        use ratatui::style::Modifier;
        let Some(path) = std::env::var_os("MANDO_DASH_DB") else { return };
        let store = Store::open(std::path::Path::new(&path)).unwrap();
        let cfg = Config::load().unwrap();
        let resolver = GroupResolver::new(&cfg, store.group_overrides().unwrap()).unwrap();
        let (fg, bg) = ("#cdd6f4", "#1e1e2e");
        let theme = Theme::new(Some(TermColors { fg: (0xCD, 0xD6, 0xF4), bg: (0x1E, 0x1E, 0x2E) }));
        let today = chrono::Local::now().date_naive();
        let size = |name: &str, default: u16| {
            std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let (width, height) = (size("MANDO_DASH_COLS", 150), size("MANDO_DASH_ROWS", 40));
        let views = [
            ("dia-tokens", Scale::Day, Metric::Tokens),
            ("semana-sin-cache", Scale::Week, Metric::Fresh),
            ("mes-costo", Scale::Month, Metric::Cost),
        ];
        for (name, scale, metric) in views {
            let rows = store.usage_rows(Some(&scale.since(today))).unwrap();
            let dash = build(&rows, &resolver, Filter::default(), scale, metric, today);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, frame.area(), &theme, &dash, "")).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let mut page = format!(
                "<!DOCTYPE html><meta charset=utf-8><body style=\"margin:0;background:{bg}\">\
                 <pre style=\"margin:12px;color:{fg};background:{bg};line-height:1.0;\
                 font:16px 'CaskaydiaCove Nerd Font Mono','JetBrains Mono',monospace\">"
            );
            for y in 0..height {
                let mut line = String::new();
                for x in 0..width {
                    let cell = &buffer[(x, y)];
                    line.push_str(cell.symbol());
                    let style = cell.style();
                    let color = style.fg.map_or(fg.to_string(), |c| css(c, fg));
                    let back = style.bg.map_or(bg.to_string(), |c| css(c, bg));
                    let bold = if style.add_modifier.contains(Modifier::BOLD) {
                        ";font-weight:700"
                    } else {
                        ""
                    };
                    page.push_str(&format!(
                        "<span style=\"color:{color};background:{back}{bold}\">{}</span>",
                        cell.symbol().replace('&', "&amp;").replace('<', "&lt;")
                    ));
                }
                page.push('\n');
                println!("{}", line.trim_end());
            }
            page.push_str("</pre>");
            if let Some(out) = std::env::var_os("MANDO_DASH_OUT") {
                let file = std::path::Path::new(&out).join(format!("tablero-{name}.html"));
                std::fs::write(file, page).unwrap();
            }
            println!();
        }
    }

    #[test]
    fn each_scale_cuts_time_in_its_own_pieces() {
        let today = day(TODAY);
        assert_eq!(Scale::Day.start_of(today), today);
        // Las semanas empiezan el lunes.
        assert_eq!(Scale::Week.start_of(today), day("2026-12-07"));
        assert_eq!(Scale::Month.start_of(today), day("2026-12-01"));
        assert_eq!(Scale::Month.back(day("2026-12-01"), 11), day("2026-01-01"));
        assert_eq!(Scale::Month.back(day("2026-02-01"), 3), day("2025-11-01"));
        assert_eq!(Scale::Week.index(day("2026-12-07"), day("2026-12-13")), 0);
        assert_eq!(Scale::Week.index(day("2026-12-07"), day("2026-12-06")), -1);
        assert_eq!(Scale::Month.index(day("2026-01-01"), day("2025-11-20")), -2);
        // Se lee el rango y otro igual antes, para comparar.
        assert_eq!(Scale::Day.since(today), "2026-10-11");
        assert_eq!(Scale::Week.since(today), "2026-06-29");
        assert_eq!(Scale::Month.since(today), "2025-01-01");
        assert_eq!(Scale::Day.label(day("2026-12-07"), false), "7 dic");
        assert_eq!(Scale::Month.label(day("2026-01-01"), true), "ene 26");
        assert_eq!(Scale::Month.label(day("2026-03-01"), false), "mar");
    }

    #[test]
    fn the_board_adds_up_the_range_and_compares_it_with_the_one_before() {
        let dash = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Day,
            Metric::Tokens,
            day(TODAY),
        );
        assert_eq!(dash.buckets.len(), 30);
        assert_eq!(dash.buckets[0].start, day("2026-11-10"));
        assert_eq!(dash.buckets[29].start, day(TODAY));
        assert_eq!(dash.total, 1050.0);
        assert_eq!(dash.previous, 500.0);
        assert_eq!(dash.today, 400.0);
        assert_eq!(dash.days, 30);
        assert_eq!(dash.sessions, 4);
        assert_eq!(dash.change(), Some(1.1));
        assert_eq!(dash.peak().map(|b| b.start), Some(day(TODAY)));
        // El de ayer tiene a claude abajo y a codex encima.
        assert_eq!(dash.buckets[28].values[..2], [200.0, 100.0]);
        // Cada agente en su lugar fijo; el que mando no conoce va a «otros».
        let agents: Vec<(&str, f64, Option<usize>)> =
            dash.agents.iter().map(|p| (p.name.as_str(), p.value, p.slot)).collect();
        assert_eq!(
            agents,
            [
                ("claude", 900.0, Some(0)),
                ("codex", 100.0, Some(1)),
                ("otros", 50.0, Some(AGENTS.len()))
            ]
        );
        // El costo es lo que se reportó: codex no lo dice y la suma queda corta.
        assert_eq!(dash.cost, Some(9.0));
        assert!(dash.cost_partial);

        let cost =
            build(&fixture(), &resolver(), Filter::default(), Scale::Day, Metric::Cost, day(TODAY));
        assert_eq!((cost.total, cost.previous), (9.0, 5.0));
        // Sin la lectura de caché queda la quinta parte.
        let fresh = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Day,
            Metric::Fresh,
            day(TODAY),
        );
        assert_eq!(fresh.total, 210.0);

        let only = Filter { agent: Some("codex"), ..Default::default() };
        let codex = build(&fixture(), &resolver(), only, Scale::Day, Metric::Tokens, day(TODAY));
        assert_eq!((codex.total, codex.sessions, codex.agents.len()), (100.0, 1, 1));
        // El color sigue al agente, no a su posición en la lista.
        assert_eq!(codex.agents[0].slot, Some(1));
    }

    #[test]
    fn weeks_and_months_group_the_same_days() {
        let week = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Week,
            Metric::Tokens,
            day(TODAY),
        );
        assert_eq!(week.buckets.len(), 12);
        assert_eq!(week.buckets[11].start, day("2026-12-07"));
        assert_eq!(week.buckets[11].total(), 700.0);
        // El 30 de noviembre es lunes: abre la semana anterior.
        assert_eq!(week.buckets[10].total(), 300.0);
        let month = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Month,
            Metric::Tokens,
            day(TODAY),
        );
        assert_eq!(month.buckets[11].total(), 700.0);
        assert_eq!(month.buckets[10].total(), 850.0);
        assert_eq!(month.buckets[8].total(), 9_000.0);
        assert_eq!(month.total, 10_550.0);
    }

    #[test]
    fn the_axis_tops_at_a_round_number() {
        for (value, top) in
            [(0.0, 1.0), (7.0, 8.0), (797.7e6, 800e6), (1.21e9, 1.5e9), (10.0, 10.0)]
        {
            assert_eq!(nice_ceil(value), top, "{value}");
        }
        assert_eq!(Metric::Tokens.axis(800e6), "800M");
        assert_eq!(Metric::Tokens.axis(1.5e9), "1.5G");
        assert_eq!(Metric::Tokens.axis(750.0), "750");
        assert_eq!(Metric::Cost.axis(250.0), "$250");
        assert_eq!(Metric::Cost.axis(1500.0), "$1.5k");
    }

    #[test]
    fn a_column_stacks_its_agents_in_eighths_of_a_cell() {
        let mut bucket = Bucket { start: day(TODAY), values: [0.0; SLOTS] };
        bucket.values[0] = 50.0;
        bucket.values[1] = 25.0;
        // Dos renglones: 16 octavos para 100.
        let segments = stack(&bucket, 100.0, 16);
        assert_eq!(
            segments,
            [Segment { slot: 0, start: 0, end: 8 }, Segment { slot: 1, start: 8, end: 12 }]
        );
        // Abajo, llena del primero; arriba, media celda del segundo.
        assert_eq!(cell(&segments, 0), Some((8, 0, None)));
        assert_eq!(cell(&segments, 1), Some((4, 1, None)));
        assert_eq!(cell(&segments, 2), None);

        // Dos series en una misma celda llena: la de abajo y, de fondo, la otra.
        bucket.values = [0.0; SLOTS];
        bucket.values[0] = 20.0;
        bucket.values[3] = 80.0;
        let segments = stack(&bucket, 100.0, 16);
        assert_eq!(cell(&segments, 0), Some((3, 0, Some(3))));
        assert_eq!(cell(&segments, 1), Some((8, 3, None)));

        // Lo que hubo se ve aunque sea ínfimo.
        bucket.values = [0.0; SLOTS];
        bucket.values[1] = 0.001;
        assert_eq!(stack(&bucket, 100.0, 16), [Segment { slot: 1, start: 0, end: 1 }]);
        assert_eq!(stack(&Bucket { start: day(TODAY), values: [0.0; SLOTS] }, 100.0, 16), []);
    }

    #[test]
    fn the_chart_draws_columns_axis_names_and_legend() {
        let theme = Theme::new(None);
        let dash = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Day,
            Metric::Tokens,
            day(TODAY),
        );
        let lines: Vec<String> = chart_lines(&theme, &dash, 100, 8).iter().map(text).collect();
        println!("{}", lines.join("\n"));
        // Seis renglones de gráfica, los nombres de los tramos y la leyenda.
        assert_eq!(lines.len(), 8);
        // El tope del eje y su mitad, a la izquierda.
        assert!(lines[0].starts_with("400 "), "{:?}", lines[0]);
        assert!(lines[3].starts_with("200 "), "{:?}", lines[3]);
        // Treinta columnas de dos celdas y una de aire, tras el eje. Hoy
        // llega al tope: la última está llena hasta arriba; ayer, a 300,
        // queda media celda por debajo de la línea.
        let column =
            |line: &str, i: usize| -> String { line.chars().skip(4 + i * 3).take(2).collect() };
        assert_eq!(column(&lines[0], 29), "██");
        assert_eq!(column(&lines[0], 28), "▔▔");
        assert_eq!(column(&lines[1], 28), "▄▄");
        assert_eq!(column(&lines[5], 27), "  ");
        // Bajo la gráfica, los lunes.
        assert!(lines[6].contains("16 nov") && lines[6].contains("7 dic"), "{:?}", lines[6]);
        assert!(
            lines[7].contains("■ claude 900") && lines[7].contains("■ codex 100"),
            "{:?}",
            lines[7]
        );
        for width in [20usize, 34, 61, 100, 180] {
            for height in [2usize, 4, 7, 12] {
                for line in chart_lines(&theme, &dash, width, height) {
                    let len = text(&line).chars().count();
                    assert!(len <= width, "{width}x{height}: {len} {:?}", text(&line));
                }
            }
        }
        // En costo, el que no lo reporta lo dice: no es que haya costado cero.
        let cost =
            build(&fixture(), &resolver(), Filter::default(), Scale::Day, Metric::Cost, day(TODAY));
        let legend = text(chart_lines(&theme, &cost, 100, 8).last().unwrap());
        assert!(
            legend.contains("■ claude $9.00") && legend.contains("■ codex no lo reporta"),
            "{legend:?}"
        );
        // Con pocos tramos las columnas se ensanchan para ocupar la gráfica.
        let month = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Month,
            Metric::Tokens,
            day(TODAY),
        );
        let top = text(&chart_lines(&theme, &month, 150, 8)[1]);
        assert!(top.contains(&"█".repeat(10)) && !top.contains(&"█".repeat(11)), "{top:?}");
        let empty =
            build(&[], &resolver(), Filter::default(), Scale::Week, Metric::Cost, day(TODAY));
        assert_eq!(
            text(&chart_lines(&theme, &empty, 80, 10)[0]),
            "Sin consumo registrado en este período."
        );
    }

    #[test]
    fn the_figures_on_top_fit_the_width_and_say_which_way_it_moved() {
        let theme = Theme::new(None);
        let dash = build(
            &fixture(),
            &resolver(),
            Filter::default(),
            Scale::Day,
            Metric::Tokens,
            day(TODAY),
        );
        let lines: Vec<String> = summary_lines(&theme, &dash, 120).iter().map(text).collect();
        println!("{}", lines.join("\n"));
        assert!(lines[0].starts_with("1.1k"), "{:?}", lines[0]);
        assert!(lines[0].contains("$9.00+") && lines[0].contains("▲ +110 %"), "{:?}", lines[0]);
        assert!(
            lines[1].contains("pico · 9 dic") && lines[1].contains("vs. 30 días antes"),
            "{:?}",
            lines[1]
        );
        assert!(lines[2].contains("caché leída 840 80%"), "{:?}", lines[2]);
        for width in [10usize, 30, 52, 80] {
            for line in summary_lines(&theme, &dash, width) {
                let len = text(&line).chars().count();
                assert!(len <= width, "{width}: {len} {:?}", text(&line));
            }
        }
    }

    #[test]
    fn a_breakdown_shows_bars_values_and_shares_and_folds_the_tail() {
        let theme = Theme::new(None);
        let part = |name: &str, value: f64| Part {
            name: name.into(),
            value,
            sessions: 1,
            slot: None,
            unpriced: false,
        };
        let parts = vec![
            part("andes", 600.0),
            part("giunti", 300.0),
            part("personal", 90.0),
            part("x", 10.0),
        ];
        let lines: Vec<String> =
            part_lines(&theme, &parts, Metric::Tokens, 40, 6).iter().map(text).collect();
        println!("{}", lines.join("\n"));
        assert_eq!(lines.len(), 4);
        assert!(
            lines[0].starts_with("andes    █") && lines[0].ends_with("600  60%"),
            "{:?}",
            lines[0]
        );
        assert!(lines[1].ends_with("300  30%"), "{:?}", lines[1]);
        // La barra de la mitad mide la mitad.
        let bar = |line: &str| line.chars().filter(|c| *c == '█').count();
        assert_eq!(bar(&lines[0]), 2 * bar(&lines[1]));
        // Con menos renglones, la cola se suma.
        let folded: Vec<String> =
            part_lines(&theme, &parts, Metric::Tokens, 40, 3).iter().map(text).collect();
        assert_eq!(folded.len(), 3);
        assert!(
            folded[2].starts_with("otros (2)") && folded[2].ends_with("100  10%"),
            "{:?}",
            folded[2]
        );
        for width in [8usize, 16, 24, 40, 70] {
            for line in part_lines(&theme, &parts, Metric::Cost, width, 6) {
                let len = text(&line).chars().count();
                assert!(len <= width, "{width}: {len} {:?}", text(&line));
            }
        }
        assert_eq!(share(1.0, 1000.0), "<1%");
        assert_eq!(share(0.0, 1000.0), "0%");
    }
}
