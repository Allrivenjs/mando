use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Tokens consumidos. Cada adaptador traduce el formato de su agente a esto.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }

    pub fn is_zero(&self) -> bool {
        self.total() == 0
    }

    /// Peso relativo de costo, para repartir el costo total de una sesión
    /// entre sus días. Usa las proporciones habituales entre tipos de token
    /// (salida 5x, escritura de caché 1.25x, lectura de caché 0.1x); no es un
    /// precio, solo sirve para prorratear un total ya conocido.
    pub fn cost_weight(&self) -> f64 {
        self.input as f64
            + self.output as f64 * 5.0
            + self.cache_write as f64 * 1.25
            + self.cache_read as f64 * 0.1
    }
}

/// Uso de una sesión en un día (hora local) con un modelo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub day: String,
    pub model: String,
    pub usage: Usage,
    pub cost_usd: Option<f64>,
}

/// Una sesión de un agente, tal como quedó guardada en disco.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Id del adaptador: "claude", "codex"…
    pub agent: String,
    /// Id nativo de la sesión en ese agente (el que acepta su `resume`).
    pub id: String,
    /// Carpeta desde la que se lanzó; ahí hay que reanudarla.
    pub cwd: PathBuf,
    pub title: String,
    pub last_prompt: Option<String>,
    pub branch: Option<String>,
    pub model: Option<String>,
    /// Milisegundos desde epoch.
    pub started_at: i64,
    pub last_active: i64,
    /// Mensajes escritos por la persona.
    pub messages: u32,
    pub usage: Usage,
    /// Costo equivalente por API, solo si el propio agente lo reporta.
    pub cost_usd: Option<f64>,
    /// El costo reportado no cubre toda la sesión: el agente lo anotó antes
    /// de la última actividad. El valor real es mayor.
    #[serde(default)]
    pub cost_partial: bool,
    pub buckets: Vec<UsageBucket>,
    /// Archivo o base de la que salió.
    pub source: PathBuf,
}

impl SessionMeta {
    /// Clave estable para etiquetar ventanas y cruzar tablas: `agente:id`.
    pub fn tag(&self) -> String {
        format!("{}:{}", self.agent, self.id)
    }

    /// Reparte `cost_usd` entre los buckets según su peso. Los adaptadores lo
    /// llaman al final del parseo cuando conocen el costo total de la sesión.
    pub fn prorate_cost(&mut self) {
        let Some(total) = self.cost_usd else { return };
        let weight: f64 = self.buckets.iter().map(|b| b.usage.cost_weight()).sum();
        if weight <= 0.0 {
            return;
        }
        for b in &mut self.buckets {
            b.cost_usd = Some(total * b.usage.cost_weight() / weight);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prorate_splits_total_by_weight() {
        let u = |output| Usage { output, ..Default::default() };
        let bucket = |day: &str, output| UsageBucket {
            day: day.into(),
            model: "m".into(),
            usage: u(output),
            cost_usd: None,
        };
        let mut s = SessionMeta {
            agent: "a".into(),
            id: "1".into(),
            cwd: "/x".into(),
            title: String::new(),
            last_prompt: None,
            branch: None,
            model: None,
            started_at: 0,
            last_active: 0,
            messages: 0,
            usage: u(400),
            cost_usd: Some(8.0),
            cost_partial: false,
            buckets: vec![bucket("2026-01-01", 100), bucket("2026-01-02", 300)],
            source: "/x".into(),
        };
        s.prorate_cost();
        assert_eq!(s.buckets[0].cost_usd, Some(2.0));
        assert_eq!(s.buckets[1].cost_usd, Some(6.0));
    }
}
