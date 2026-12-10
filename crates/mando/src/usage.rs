//! Resumen de uso por grupo, agente, modelo, proyecto o día.

use mando_core::groups::GroupResolver;
use mando_core::model::Usage;
use mando_core::store::UsageRow;
use mando_core::util::{day_back, tildify};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum By {
    Group,
    Agent,
    Model,
    Project,
    Day,
}

impl By {
    pub fn label(self) -> &'static str {
        match self {
            By::Group => "grupo",
            By::Agent => "agente",
            By::Model => "modelo",
            By::Project => "proyecto",
            By::Day => "día",
        }
    }

    pub fn next(self) -> By {
        match self {
            By::Group => By::Agent,
            By::Agent => By::Model,
            By::Model => By::Project,
            By::Project => By::Day,
            By::Day => By::Group,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Today,
    Week,
    Month,
    All,
}

impl Period {
    /// Primer día incluido, o `None` para todo el historial.
    pub fn since(self) -> Option<String> {
        match self {
            Period::Today => Some(day_back(0)),
            Period::Week => Some(day_back(6)),
            Period::Month => Some(day_back(29)),
            Period::All => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Period::Today => "hoy",
            Period::Week => "últimos 7 días",
            Period::Month => "últimos 30 días",
            Period::All => "todo el historial",
        }
    }

    pub fn next(self) -> Period {
        match self {
            Period::Today => Period::Week,
            Period::Week => Period::Month,
            Period::Month => Period::All,
            Period::All => Period::Today,
        }
    }

    pub fn parse(s: &str) -> Option<Period> {
        match s {
            "hoy" | "today" | "1d" => Some(Period::Today),
            "7d" | "semana" | "week" => Some(Period::Week),
            "30d" | "mes" | "month" => Some(Period::Month),
            "todo" | "all" => Some(Period::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageLine {
    pub key: String,
    pub sessions: usize,
    #[serde(flatten)]
    pub usage: Usage,
    /// Suma de los costos que los agentes reportan; `None` si ninguno lo hizo.
    pub cost_usd: Option<f64>,
    /// Hay uso sin costo reportado o con costo incompleto: la suma queda corta.
    pub cost_partial: bool,
}

#[derive(Default)]
struct Bucket {
    sessions: HashSet<(String, String)>,
    usage: Usage,
    cost: Option<f64>,
    partial: bool,
}

impl Bucket {
    fn add(&mut self, row: &UsageRow) {
        self.sessions.insert((row.agent.clone(), row.id.clone()));
        self.usage.add(&row.usage);
        match row.cost_usd {
            Some(c) => self.cost = Some(self.cost.unwrap_or(0.0) + c),
            None => self.partial |= !row.usage.is_zero(),
        }
        self.partial |= row.cost_partial;
    }

    fn line(self, key: String) -> UsageLine {
        UsageLine {
            key,
            sessions: self.sessions.len(),
            usage: self.usage,
            cost_usd: self.cost,
            cost_partial: self.partial,
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct Filter<'a> {
    pub group: Option<&'a str>,
    pub agent: Option<&'a str>,
}

/// Agrupa el uso. Devuelve las líneas (la de más peso primero; por día, la
/// más reciente primero) y el total con sesiones contadas una sola vez.
pub fn aggregate(
    rows: &[UsageRow],
    resolver: &GroupResolver,
    by: By,
    filter: Filter,
) -> (Vec<UsageLine>, UsageLine) {
    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut total = Bucket::default();
    for row in rows {
        // Carpetas ignoradas quedan fuera también del uso.
        let Some(group) = resolver.resolve(&row.cwd) else { continue };
        if filter.group.is_some_and(|g| g != group) || filter.agent.is_some_and(|a| a != row.agent)
        {
            continue;
        }
        let key = match by {
            By::Group => group,
            By::Agent => row.agent.clone(),
            By::Model => row.model.clone(),
            By::Project => tildify(&row.cwd),
            By::Day => row.day.clone(),
        };
        buckets.entry(key).or_default().add(row);
        total.add(row);
    }
    let mut lines: Vec<UsageLine> = buckets.into_iter().map(|(key, b)| b.line(key)).collect();
    match by {
        By::Day => lines.reverse(),
        _ => lines.sort_by(|a, b| b.usage.cost_weight().total_cmp(&a.usage.cost_weight())),
    }
    (lines, total.line("total".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mando_core::config::{Config, GroupRule};

    fn row(
        agent: &str,
        id: &str,
        cwd: &str,
        day: &str,
        model: &str,
        output: u64,
        cost: Option<f64>,
    ) -> UsageRow {
        UsageRow {
            agent: agent.into(),
            id: id.into(),
            cwd: cwd.into(),
            day: day.into(),
            model: model.into(),
            usage: Usage { output, ..Default::default() },
            cost_usd: cost,
            cost_partial: false,
        }
    }

    fn fixture() -> (Vec<UsageRow>, GroupResolver) {
        let cfg = Config {
            ignore: vec!["/cache".into()],
            groups: vec![GroupRule { name: "andes".into(), paths: vec!["/p/andes-*".into()] }],
            ..Config::default()
        };
        let rows = vec![
            row("claude", "a", "/p/andes-cl", "2026-12-01", "opus", 100, Some(1.0)),
            row("claude", "a", "/p/andes-cl", "2026-12-02", "opus", 50, Some(0.5)),
            row("claude", "b", "/p/andes-mx", "2026-12-02", "sonnet", 10, None),
            row("codex", "c", "/p/otro", "2026-12-02", "gpt", 500, None),
            row("claude", "z", "/cache/tmp", "2026-12-02", "opus", 9999, Some(99.0)),
        ];
        (rows, GroupResolver::new(&cfg, vec![]).unwrap())
    }

    #[test]
    fn by_group_sorts_by_weight_and_counts_sessions_once() {
        let (rows, resolver) = fixture();
        let (lines, total) = aggregate(&rows, &resolver, By::Group, Filter::default());
        assert_eq!(lines.iter().map(|l| l.key.as_str()).collect::<Vec<_>>(), ["otros", "andes"]);
        let andes = &lines[1];
        assert_eq!((andes.sessions, andes.usage.output, andes.cost_usd), (2, 160, Some(1.5)));
        // Una de sus sesiones no trae costo: la suma queda corta y se marca.
        assert!(andes.cost_partial);
        assert_eq!(lines[0].cost_usd, None);
        // La carpeta ignorada no cuenta.
        assert_eq!((total.sessions, total.usage.output), (3, 660));
    }

    #[test]
    fn by_day_is_newest_first_and_filters_apply() {
        let (rows, resolver) = fixture();
        let filter = Filter { group: Some("andes"), agent: None };
        let (lines, total) = aggregate(&rows, &resolver, By::Day, filter);
        assert_eq!(
            lines.iter().map(|l| l.key.as_str()).collect::<Vec<_>>(),
            ["2026-12-02", "2026-12-01"]
        );
        assert_eq!(lines[0].sessions, 2);
        // Una sesión activa dos días es una sola en el total.
        assert_eq!(total.sessions, 2);

        // Con todas las filas con costo, la suma no se marca.
        let (by_project, _) = aggregate(&rows, &resolver, By::Project, filter);
        let cl = by_project.iter().find(|l| l.key.ends_with("andes-cl")).unwrap();
        assert_eq!((cl.cost_usd, cl.cost_partial), (Some(1.5), false));

        let only_codex = Filter { group: None, agent: Some("codex") };
        let (lines, _) = aggregate(&rows, &resolver, By::Model, only_codex);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].key, "gpt");
    }

    #[test]
    fn periods() {
        assert_eq!(Period::parse("7d"), Some(Period::Week));
        assert_eq!(Period::parse("todo"), Some(Period::All));
        assert_eq!(Period::parse("x"), None);
        assert_eq!(Period::All.since(), None);
        assert!(Period::Week.since().unwrap() < Period::Today.since().unwrap());
    }
}
