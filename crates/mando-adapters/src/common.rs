//! Piezas que comparten los adaptadores.

use mando_core::activity::{Activity, Tracker};
use mando_core::model::{Usage, UsageBucket};
use mando_core::util::{base_name, local_day, one_line, truncate};
use serde::Deserialize;
use serde::de::{Deserializer, Visitor};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// Largo máximo de un título derivado del primer mensaje.
pub const TITLE_MAX: usize = 80;
/// Cuánto texto de un mensaje se conserva al leer.
const CLIP_CHARS: usize = 400;

/// Huella barata de un archivo: cambia cuando cambia su contenido.
pub fn file_fingerprint(path: &Path) -> Option<String> {
    let meta = path.metadata().ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{mtime}:{}", meta.len()))
}

pub fn mtime_ms(path: &Path) -> Option<i64> {
    let mtime = path.metadata().ok()?.modified().ok()?;
    Some(mtime.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// Título a partir de un mensaje de la persona.
pub fn title_from_prompt(text: &str) -> String {
    truncate(&one_line(text), TITLE_MAX)
}

/// Cuánto del final de un transcrito se lee para saber qué corre ahora.
const TAIL_START: u64 = 512 * 1024;
/// Hasta dónde se amplía si ese final no trae ningún evento reconocible
/// (una sola línea enorme: una imagen, un resumen de la conversación).
const TAIL_MAX: u64 = 8 * 1024 * 1024;

/// El final de un archivo, a partir de un comienzo de línea. El segundo
/// valor dice si lo leído llega hasta el principio del archivo.
pub fn read_tail(path: &Path, bytes: u64) -> Option<(String, bool)> {
    let mut file = fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let from = size.saturating_sub(bytes);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).ok()?;
    if from == 0 {
        return Some((String::from_utf8_lossy(&raw).into_owned(), true));
    }
    // Se entró a mitad de una línea: lo que haya hasta su fin se descarta.
    let start = raw.iter().position(|b| *b == b'\n').map_or(raw.len(), |at| at + 1);
    Some((String::from_utf8_lossy(&raw[start..]).into_owned(), false))
}

/// Sigue las herramientas de un agente en el final de su transcrito. `track`
/// recibe el texto y devuelve lo que encontró y cuántos eventos reconoció;
/// con cero se vuelve a intentar leyendo más atrás.
pub fn track_tail(path: &Path, track: impl Fn(&str) -> (Tracker, usize)) -> Option<Tracker> {
    let mut bytes = TAIL_START;
    loop {
        let (text, whole) = read_tail(path, bytes)?;
        let (tracker, events) = track(&text);
        if events > 0 || whole || bytes >= TAIL_MAX {
            return Some(tracker);
        }
        bytes *= 4;
    }
}

/// Lo mismo, ya resumido en qué corre y qué se usó hace poco.
pub fn activity_in_tail(path: &Path, track: impl Fn(&str) -> (Tracker, usize)) -> Option<Activity> {
    track_tail(path, track).map(Tracker::into_activity)
}

/// Si `name` sirve como nombre de una sola carpeta o archivo: no vacío, sin
/// separadores y sin subir de nivel. Con un id así se arman rutas sin salirse
/// de donde se quiere.
pub fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

/// Nombre de archivo de una ruta, para mostrarlo corto.
pub fn file_name(path: &str) -> String {
    base_name(path).to_string()
}

/// Acumula uso por día local y modelo.
#[derive(Default)]
pub struct Buckets(BTreeMap<(String, String), Usage>);

impl Buckets {
    pub fn add(&mut self, ts_ms: i64, model: &str, usage: &Usage) {
        if usage.is_zero() {
            return;
        }
        self.0.entry((local_day(ts_ms), model.to_string())).or_default().add(usage);
    }

    pub fn total(&self) -> Usage {
        let mut total = Usage::default();
        self.0.values().for_each(|u| total.add(u));
        total
    }

    pub fn into_vec(self) -> Vec<UsageBucket> {
        self.0
            .into_iter()
            .map(|((day, model), usage)| UsageBucket { day, model, usage, cost_usd: None })
            .collect()
    }
}

/// Cadena que al deserializar conserva solo el comienzo. Los transcritos
/// traen mensajes de megabytes y de ellos solo interesa un título.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Clipped(pub String);

impl<'de> Deserialize<'de> for Clipped {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ClipVisitor;
        impl Visitor<'_> for ClipVisitor {
            type Value = Clipped;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("una cadena")
            }
            fn visit_str<E>(self, v: &str) -> Result<Clipped, E> {
                Ok(Clipped(v.chars().take(CLIP_CHARS).collect()))
            }
        }
        d.deserialize_str(ClipVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_group_by_day_and_model() {
        let mut b = Buckets::default();
        let u = Usage { input: 1, output: 2, cache_read: 3, cache_write: 4 };
        let day_ms = 86_400_000;
        b.add(10 * day_ms, "a", &u);
        b.add(10 * day_ms + 1000, "a", &u);
        b.add(10 * day_ms, "b", &u);
        b.add(15 * day_ms, "a", &u);
        b.add(15 * day_ms, "a", &Usage::default());
        assert_eq!(b.total().total(), 40);
        let v = b.into_vec();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].usage.input, 2);
    }

    #[test]
    fn clipped_keeps_only_the_start() {
        let long = format!("\"{}\"", "ñ".repeat(1000));
        let c: Clipped = serde_json::from_str(&long).unwrap();
        assert_eq!(c.0.chars().count(), 400);
        let c: Clipped = serde_json::from_str(r#""a\nb""#).unwrap();
        assert_eq!(c.0, "a\nb");
    }

    #[test]
    fn the_tail_starts_at_a_line_and_knows_when_it_is_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "primera\nsegunda\ntercera\n").unwrap();
        assert_eq!(read_tail(&path, 1000), Some(("primera\nsegunda\ntercera\n".into(), true)));
        // Entra a mitad de «segunda»: esa línea se descarta.
        assert_eq!(read_tail(&path, 12), Some(("tercera\n".into(), false)));
        // Sin ningún fin de línea dentro de lo leído no queda nada.
        assert_eq!(read_tail(&path, 3), Some((String::new(), false)));
        assert_eq!(read_tail(&dir.path().join("no-existe"), 10), None);
    }

    #[test]
    fn a_tail_without_events_is_read_further_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        // Un evento y después una línea más larga que la primera lectura.
        let huge = "x".repeat((TAIL_START + 1000) as usize);
        fs::write(&path, format!("evento\n{huge}\n")).unwrap();
        let activity = activity_in_tail(&path, |text| {
            let mut tracker = Tracker::default();
            let events = text.lines().filter(|line| *line == "evento").count();
            if events > 0 {
                tracker.start("a", mando_core::activity::ToolCall::shell("vercel deploy", 0));
            }
            (tracker, events)
        });
        assert_eq!(activity.map(|a| a.running.len()), Some(1));
    }

    #[test]
    fn titles_are_one_line_and_short() {
        assert_eq!(title_from_prompt("hola\n  mundo"), "hola mundo");
        assert_eq!(title_from_prompt(&"x".repeat(200)).chars().count(), TITLE_MAX);
    }
}
