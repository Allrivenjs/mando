//! `mando clean` de punta a punta: corre el binario de verdad sobre sesiones
//! inventadas, en carpetas aparte. Comprueba lo que más importa de un comando
//! que borra: qué se lleva, qué deja y que no hace nada sin que se le diga.

use mando_term::Terminal;
use mando_term::screen::Screen;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

const MANDO: &str = env!("CARGO_BIN_EXE_mando");
/// Holgado: en Windows, arrancar una consola tarda.
const SOON: Duration = Duration::from_secs(40);

const OLD: &str = "11111111-aaaa-4aaa-8aaa-000000000001";
const WEEK: &str = "22222222-aaaa-4aaa-8aaa-000000000002";
const NOW: &str = "33333333-aaaa-4aaa-8aaa-000000000003";
const CODEX_OLD: &str = "44444444-aaaa-4aaa-8aaa-000000000004";
const EMPTY_OLD: &str = "55555555-aaaa-4aaa-8aaa-000000000005";

struct World {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
}

/// Esa fecha, como la escriben los agentes, y como hora de archivo.
fn days_ago(days: u64) -> (String, SystemTime) {
    let at = SystemTime::now() - Duration::from_secs(days * 86_400);
    let text = chrono::DateTime::<chrono::Utc>::from(at)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    (text, at)
}

/// Deja un archivo como si no se hubiera tocado desde entonces.
fn backdate(path: &Path, at: SystemTime) {
    fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["home", "data", "config"] {
            fs::create_dir_all(path(name)).unwrap();
        }
        let config =
            format!("roots = [{:?}]\nignore = []\n\n[terminal]\nhost = \"mando\"\n", dir.path());
        fs::write(path("config").join("config.toml"), config).unwrap();
        let var = |name: &str, value: PathBuf| (name.to_string(), value.display().to_string());
        let env = vec![
            var("HOME", path("home")),
            var("USERPROFILE", path("home")),
            var("XDG_CONFIG_HOME", path("home").join(".config")),
            var("XDG_DATA_HOME", path("home").join(".local").join("share")),
            var("CLAUDE_CONFIG_DIR", path("home").join(".claude")),
            var("CODEX_HOME", path("home").join(".codex")),
            var("GEMINI_CLI_HOME", path("home")),
            var("MANDO_DATA_DIR", path("data")),
            var("MANDO_CONFIG_DIR", path("config")),
            ("MANDO_KITTY_ONLY".to_string(), "1".to_string()),
            // Ninguna prueba pregunta a la red por versiones nuevas.
            ("MANDO_UPDATE_URL".to_string(), "file:///no-existe".to_string()),
        ];
        World { dir, env }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn project(&self, name: &str) -> PathBuf {
        let cwd = self.home().join("proyectos").join(name);
        fs::create_dir_all(&cwd).unwrap();
        cwd
    }

    /// Carpeta donde Claude Code guarda las sesiones de un proyecto.
    fn claude_dir(&self, cwd: &Path) -> PathBuf {
        let slug: String = cwd
            .display()
            .to_string()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = self.home().join(".claude").join("projects").join(slug);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Una sesión de Claude Code con todo lo que deja alrededor. Devuelve
    /// cada ruta que es suya.
    fn claude(&self, id: &str, project: &str, days: u64, task: &str) -> Vec<PathBuf> {
        let cwd = self.project(project);
        let (ts, at) = days_ago(days);
        let dir = self.claude_dir(&cwd);
        let lines = [
            json!({"type": "user", "timestamp": ts, "cwd": cwd, "gitBranch": "main",
                   "message": {"role": "user", "content": task}}),
            json!({"type": "assistant", "timestamp": ts, "cwd": cwd, "gitBranch": "main",
                   "message": {"id": format!("msg-{id}"), "role": "assistant", "model": "modelo-a",
                     "content": [{"type": "text", "text": "hecho"}],
                     "usage": {"input_tokens": 1000, "output_tokens": 500,
                               "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let transcript = dir.join(format!("{id}.jsonl"));
        let twin = dir.join(id);
        let history = self.home().join(".claude").join("file-history").join(id);
        let env = self.home().join(".claude").join("session-env").join(id);
        fs::create_dir_all(twin.join("tool-results")).unwrap();
        fs::create_dir_all(&history).unwrap();
        fs::create_dir_all(&env).unwrap();
        let files = [
            transcript.clone(),
            twin.join("tool-results").join("salida.txt"),
            history.join("copia@v1"),
        ];
        fs::write(&files[0], text).unwrap();
        fs::write(&files[1], "x".repeat(4000)).unwrap();
        fs::write(&files[2], "antes de editar").unwrap();
        files.iter().for_each(|file| backdate(file, at));
        vec![transcript, twin, history, env]
    }

    /// Un transcrito de Claude Code sin conversación: mando no lo lista.
    fn claude_empty(&self, id: &str, project: &str, days: u64) -> PathBuf {
        let file = self.claude_dir(&self.project(project)).join(format!("{id}.jsonl"));
        fs::write(&file, "{\"type\":\"summary\",\"summary\":\"nada\"}\n").unwrap();
        backdate(&file, days_ago(days).1);
        file
    }

    /// Una sesión de Codex: un solo archivo.
    fn codex(&self, id: &str, project: &str, days: u64, task: &str) -> PathBuf {
        let cwd = json!(self.project(project)).to_string();
        let (ts, at) = days_ago(days);
        let usage = r#"{"input_tokens":300,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":200,"total_tokens":500}"#;
        let line = |kind: &str, payload: String| {
            format!("{{\"timestamp\":\"{ts}\",\"type\":\"{kind}\",\"payload\":{payload}}}\n")
        };
        let text = [
            line(
                "session_meta",
                format!(r#"{{"id":"{id}","timestamp":"{ts}","cwd":{cwd},"source":"cli"}}"#),
            ),
            line("turn_context", format!(r#"{{"cwd":{cwd},"model":"modelo-b"}}"#)),
            line(
                "event_msg",
                format!(r#"{{"type":"user_message","message":"{task}","images":[]}}"#),
            ),
            line(
                "event_msg",
                format!(
                    r#"{{"type":"token_count","info":{{"total_token_usage":{usage},"last_token_usage":{usage}}},"rate_limits":{{}}}}"#
                ),
            ),
        ]
        .concat();
        let dir = self.home().join(".codex").join("sessions").join("2026").join("01").join("02");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("rollout-2026-01-02T10-00-00-{id}.jsonl"));
        fs::write(&file, text).unwrap();
        backdate(&file, at);
        file
    }

    /// Corre `mando` como lo haría un guion: sin nadie delante.
    fn mando(&self, args: &[&str]) -> Output {
        Command::new(MANDO)
            .args(args)
            .envs(self.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    /// `mando` con esos argumentos dentro de una terminal emulada: ahí sí
    /// hay alguien a quien preguntar.
    fn terminal(&self, args: &[&str]) -> Terminal {
        let argv: Vec<String> =
            std::iter::once(MANDO).chain(args.iter().copied()).map(String::from).collect();
        Terminal::spawn_with(&argv, None, &self.env, 120, 30).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.mando(args);
        assert!(out.status.success(), "{}", said(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Ids de lo que `mando ls` muestra.
    fn listed(&self) -> Vec<String> {
        self.json(&["ls", "--json", "-n", "0"])
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect()
    }
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn shows(terminal: &mut Terminal, needle: &str) -> bool {
    terminal.wait_for(SOON, |screen: &Screen| screen.text().contains(needle))
}

fn all_exist(paths: &[PathBuf]) -> bool {
    paths.iter().all(|path| path.exists())
}

fn none_exist(paths: &[PathBuf]) -> bool {
    paths.iter().all(|path| !path.exists())
}

#[test]
fn old_sessions_are_shown_first_and_only_then_deleted() {
    let world = World::new();
    let old = world.claude(OLD, "andes-api", 200, "migrar la base de datos");
    let week = world.claude(WEEK, "andes-api", 2, "tarea de esta semana");
    let now = world.claude(NOW, "andes-web", 0, "lo que estoy haciendo");
    let codex_old = world.codex(CODEX_OLD, "andes-web", 120, "ajustar el despliegue");
    let empty_old = world.claude_empty(EMPTY_OLD, "andes-api", 300);
    // Algo del proyecto que no es de ninguna sesión.
    let notes = world.claude_dir(&world.project("andes-api")).join("memory").join("notas.md");
    fs::create_dir_all(notes.parent().unwrap()).unwrap();
    fs::write(&notes, "se queda").unwrap();
    backdate(&notes, days_ago(400).1);
    let everything = || {
        all_exist(&old)
            && all_exist(&week)
            && all_exist(&now)
            && codex_old.exists()
            && empty_old.exists()
            && notes.exists()
    };

    let mut ids = world.listed();
    ids.sort();
    assert_eq!(ids, [OLD, WEEK, NOW, CODEX_OLD], "las cuatro conversaciones, no la vacía");
    let usage_before = world.json(&["usage", "--since", "todo", "--json"])["total"].clone();
    assert_eq!(usage_before["sessions"], 4, "{usage_before}");

    // Sin nada: cuenta lo que hay y dice cómo limpiar. No borra.
    let out = world.mando(&["clean"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    for needle in ["Claude Code", "Codex", "más de 90 días", "1 transcrito que mando no lista"] {
        assert!(text.contains(needle), "falta «{needle}» en:\n{text}");
    }
    assert!(text.contains("mando clean --older-than 90d"), "{text}");
    assert!(everything(), "el resumen no borra nada");

    // Con criterio y --dry-run: muestra qué se iría. No borra.
    let out = world.mando(&["clean", "--older-than", "30d", "--dry-run"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("Para borrar: 2 sesiones"), "{text}");
    assert!(text.contains("migrar la base de datos"), "{text}");
    assert!(text.contains("ajustar el despliegue"), "{text}");
    assert!(!text.contains("tarea de esta semana"), "{text}");
    assert!(text.contains("Nada se borró (--dry-run)"), "{text}");
    assert!(everything(), "--dry-run no borra nada");

    // Sin --yes y sin nadie a quien preguntar: tampoco.
    let out = world.mando(&["clean", "--older-than", "30d"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("agrega --yes"), "{text}");
    assert!(everything(), "sin confirmar no se borra nada");

    // Con --yes se van las dos viejas, con todo lo suyo, y nada más.
    let out = world.mando(&["clean", "--older-than", "30d", "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("2 borradas"), "{text}");
    assert!(none_exist(&old), "la vieja de Claude Code se va entera: {old:?}");
    assert!(!codex_old.exists(), "y la vieja de Codex");
    assert!(all_exist(&week) && all_exist(&now), "las recientes se quedan");
    assert!(empty_old.exists(), "lo que mando no lista no entra si no se pide");
    assert!(notes.exists(), "lo que no es de una sesión no se toca");
    let mut ids = world.listed();
    ids.sort();
    assert_eq!(ids, [WEEK, NOW]);
    let usage_after = world.json(&["usage", "--since", "todo", "--json"])["total"].clone();
    assert_eq!(usage_after, usage_before, "lo gastado por las borradas se sigue contando");

    // Lo que no se lista entra pidiéndolo.
    let out = world.mando(&["clean", "--older-than", "30d", "--unlisted", "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 transcrito sin listar"), "{text}");
    assert!(!empty_old.exists());
    assert!(all_exist(&week) && all_exist(&now) && notes.exists());

    // Una por su id. La que se acaba de usar no se borra ni pidiéndola.
    let out = world.mando(&["clean", &NOW[..8], "--yes"]);
    let text = said(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("se usó hace menos de 15 minutos"), "{text}");
    assert!(all_exist(&now));

    let out = world.mando(&["clean", &WEEK[..8], "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 borrada"), "{text}");
    assert!(none_exist(&week));
    assert!(all_exist(&now) && notes.exists());
    assert_eq!(world.listed(), [NOW]);
}

#[test]
fn a_folder_can_be_cleaned_whatever_the_age_and_criteria_do_not_mix_with_ids() {
    let world = World::new();
    let api = world.claude(OLD, "andes-api", 3, "una de la api");
    let web = world.claude(WEEK, "andes-web", 3, "una de la web");

    let dir = world.project("andes-api");
    let out = world.mando(&["clean", "--dir", &dir.display().to_string(), "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 borrada"), "{text}");
    assert!(none_exist(&api) && all_exist(&web));

    // Con un criterio que no casa con nada no hay error ni borrado.
    let out = world.mando(&["clean", "--older-than", "1y", "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("No hay nada que borrar"), "{text}");
    assert!(all_exist(&web));

    // Pedidos que no se entienden no borran nada.
    for wrong in [
        vec!["clean", "--older-than", "pronto", "--yes"],
        vec!["clean", &WEEK[..8], "--older-than", "1d", "--yes"],
        vec!["clean", "--unlisted", "--yes"],
        vec!["clean", "no-existe", "--yes"],
        vec!["clean", "--agent", "ninguno", "--older-than", "0d", "--yes"],
    ] {
        let out = world.mando(&wrong);
        assert!(!out.status.success(), "`mando {}` debió fallar", wrong.join(" "));
        assert!(all_exist(&web), "`mando {}` borró algo", wrong.join(" "));
    }
}

#[test]
fn with_someone_at_the_keyboard_it_deletes_only_after_the_word_is_typed() {
    let world = World::new();
    let old = world.claude(OLD, "andes-api", 200, "migrar la base de datos");
    let week = world.claude(WEEK, "andes-api", 2, "tarea de esta semana");

    // Cualquier otra respuesta, y también un enter a secas, es un no.
    for answer in ["si\r", "\r"] {
        let mut terminal = world.terminal(&["clean", "--older-than", "30d"]);
        assert!(
            shows(&mut terminal, "Escribe «borrar» para continuar"),
            "{}",
            terminal.screen.text()
        );
        assert!(terminal.screen.text().contains("Esto no se puede deshacer"));
        assert!(all_exist(&old), "preguntar no borra");
        terminal.send(answer.as_bytes()).unwrap();
        assert!(shows(&mut terminal, "Nada se borró"), "{}", terminal.screen.text());
        assert!(all_exist(&old), "{answer:?} no es la palabra");
    }

    let mut terminal = world.terminal(&["clean", "--older-than", "30d"]);
    assert!(shows(&mut terminal, "Escribe «borrar» para continuar"), "{}", terminal.screen.text());
    terminal.send(b"borrar\r").unwrap();
    assert!(shows(&mut terminal, "1 borrada"), "{}", terminal.screen.text());
    assert!(none_exist(&old) && all_exist(&week));
}
