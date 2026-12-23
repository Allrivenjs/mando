//! El equipo de punta a punta: `mando` de verdad encargando tareas a agentes
//! de mentira, cada uno en su panel, en carpetas aparte. No abre ventanas ni
//! toca las sesiones de nadie.
//!
//! Los agentes son guiones de sh: en Windows se prueba lo que no los necesita.
#![cfg(unix)]

use mando_core::host::TerminalHost;
use mando_hosts::panes::PaneHost;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const MANDO: &str = env!("CARGO_BIN_EXE_mando");
const SOON: Duration = Duration::from_secs(20);

/// Un agente que anota con qué lo abrieron y hace lo que diga su encargo:
/// `ENTREGA <texto>` entrega eso, `FALLA` lo da por perdido, `SE-VA` termina
/// sin entregar y `CORRE <orden>` ejecuta la orden. Después repite lo que le
/// escriban y corre lo que empiece por `!`.
const AGENT: &str = r#"#!/bin/sh
me="$(basename "$0")"
out="$HOME/abiertos/$MANDO_TASK"
mkdir -p "$HOME/abiertos"
{ echo "agente=$me"; echo "carpeta=$PWD"; echo "claudecode=$CLAUDECODE"; echo "llave=$CLAUDE_CODE_MESSAGING_TOKEN"
  echo "credencial=$ANTHROPIC_API_KEY"; } > "$out.entorno"
for last; do :; done
printf '%s\n' "$@" > "$out.argumentos"
printf '%s' "$last" > "$out"
echo 'agente falso listo'
order="$(sed -n '/^## Encargo/,/^## /p' "$out")"
case "$order" in *SE-VA*) exit 0 ;; esac
run="$(printf '%s\n' "$order" | sed -n 's/^CORRE //p' | head -1)"
[ -n "$run" ] && sh -c "$run" > "$out.salida" 2>&1
say="$(printf '%s\n' "$order" | sed -n 's/^ENTREGA //p' | head -1)"
[ -n "$say" ] && mando listo "$MANDO_TASK" "$say"
case "$order" in *FALLA*) mando listo "$MANDO_TASK" --fallo 'no se pudo' ;; esac
while read line; do
  case "$line" in '!'*) sh -c "${line#!}" ;; *) echo "eco: $line" ;; esac
done
"#;

struct World {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    panes: PaneHost,
}

impl World {
    fn new(config: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["bin", "home", "data", "config", "repo"] {
            std::fs::create_dir_all(path(name)).unwrap();
        }
        for name in ["claude", "codex", "opencode"] {
            let file = path("bin").join(name);
            std::fs::write(&file, AGENT).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(MANDO, path("bin").join("mando")).unwrap();
        std::fs::write(path("config").join("config.toml"), format!("ignore = []\n{config}"))
            .unwrap();
        let search = format!("{}:{}", path("bin").display(), std::env::var("PATH").unwrap());
        let var = |name: &str, value: PathBuf| (name.to_string(), value.display().to_string());
        let env = vec![
            var("HOME", path("home")),
            // Donde guardan lo suyo los agentes de verdad: quien corre la prueba
            // puede tenerlo en otra parte, y no es asunto de estas pruebas.
            var("XDG_CONFIG_HOME", path("home").join(".config")),
            var("XDG_DATA_HOME", path("home").join(".local/share")),
            var("CLAUDE_CONFIG_DIR", path("home").join(".claude")),
            var("GEMINI_CLI_HOME", path("home")),
            var("CODEX_HOME", path("home").join(".codex")),
            var("MANDO_DATA_DIR", path("data")),
            var("MANDO_CONFIG_DIR", path("config")),
            ("PATH".into(), search),
            ("SHELL".into(), "/bin/sh".into()),
            ("MANDO_KITTY_ONLY".into(), "1".into()),
            ("MANDO_UPDATE_URL".into(), "file:///no-existe".into()),
            // Como si encargara una sesión de Claude Code.
            ("CLAUDECODE".into(), "1".into()),
            ("CLAUDE_CODE_MESSAGING_TOKEN".into(), "secreto".into()),
            ("ANTHROPIC_API_KEY".into(), "la-de-la-persona".into()),
        ];
        let panes = PaneHost::at(path("data").join("run"), PathBuf::from(MANDO));
        World { dir, env, panes }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(MANDO)
            .args(args)
            .current_dir(self.path("repo"))
            // Por si las pruebas las corre un agente.
            .env_remove("CODEX_THREAD_ID")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env_remove("MANDO_TASK")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{args:?}: {text}{}", String::from_utf8_lossy(&out.stderr));
        text
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} no debía poder");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Lo que quedó anotado al abrir una tarea.
    fn noted(&self, name: &str) -> String {
        let file = self.path("home/abiertos").join(name);
        let start = Instant::now();
        loop {
            match std::fs::read_to_string(&file) {
                Ok(text) if !text.is_empty() => return text,
                _ if start.elapsed() > SOON => panic!("no apareció {}", file.display()),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn git(&self, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=prueba", "-c", "user.email=prueba@example.com"])
            .args(args)
            .current_dir(self.path("repo"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    }

    fn with_a_repo(self) -> World {
        self.git(&["init", "-q"]);
        std::fs::write(self.path("repo/a.txt"), "a\n").unwrap();
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "uno"]);
        self
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for window in self.panes.list().unwrap_or_default() {
            let _ = self.panes.close(window.window);
        }
    }
}

#[test]
fn a_task_gets_its_brief_and_whoever_waits_gets_what_it_delivers() {
    let world = World::new("");
    // Comillas, signos y guiones llegan como se escribieron.
    let request = "--no 'soy' una \"opción\" $HOME `date` !!\nENTREGA hecho: 'todo' bien";
    let made = world.ok(&["lanzar", "-r", "explorador", "--titulo", "mirar", "--", request]);
    assert!(made.contains("tarea 1 · claude · explorador"), "{made}");
    let got = world.ok(&["esperar", "1", "--max", "20"]);
    assert!(got.contains("hecho: 'todo' bien") && got.contains("terminaron todas"), "{got}");
    let brief = world.noted("1");
    assert!(brief.contains(request.lines().next().unwrap()), "{brief}");
    assert!(brief.contains("Formato de la entrega: informe"), "{brief}");
    // No hereda nada de la conversación que la encargó, sí lo de la persona.
    let env = world.noted("1.entorno");
    assert!(env.contains("claudecode=\n") && env.contains("llave=\n"), "{env}");
    assert!(env.contains("credencial=la-de-la-persona"), "{env}");
    assert!(world.ok(&["tarea", "1"]).contains("lista"));
    assert!(world.ok(&["equipo"]).contains("mirar"));
    let json = world.ok(&["equipo", "--json"]);
    assert!(json.contains("\"state\": \"done\""), "{json}");
    // Terminada, su sesión sigue ahí hasta que se cierra.
    assert_eq!(world.panes.list().unwrap().len(), 1);
    world.ok(&["equipo", "cerrar"]);
    let start = Instant::now();
    while !world.panes.list().unwrap().is_empty() && start.elapsed() < SOON {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(world.panes.list().unwrap().is_empty());
}

#[test]
fn whoever_does_a_task_cannot_hand_out_more() {
    let world = World::new("");
    let request = "CORRE mando lanzar 'otra más'; mando cancelar 1; mando listo 7 x\nENTREGA fin";
    world.ok(&["lanzar", "--", request]);
    world.ok(&["esperar", "1", "--max", "20"]);
    let said = world.noted("1.salida");
    assert_eq!(said.matches("esta sesión hace la tarea 1").count(), 3, "{said}");
    assert!(world.fails(&["tarea", "2"]).contains("no hay una tarea 2"));
}

#[test]
fn only_so_many_work_at_once_and_the_rest_take_their_turn() {
    let world = World::new("[equipo]\nmax = 1\n");
    world.ok(&["lanzar", "sin entregar"]);
    let second = world.ok(&["lanzar", "ENTREGA segunda"]);
    assert!(second.contains("en cola"), "{second}");
    let third = world.ok(&["lanzar", "--despues", "2", "ENTREGA tercera"]);
    assert!(third.contains("en cola"), "{third}");
    world.noted("1");
    assert!(world.ok(&["cancelar", "1"]).contains("cancelada la tarea 1"));
    // Al entregar la segunda empieza sola la tercera.
    let got = world.ok(&["esperar", "2", "3", "--max", "30"]);
    assert!(got.contains("segunda") && got.contains("tercera"), "{got}");
    assert!(world.noted("3").contains("### Tarea 2"));
}

#[test]
fn what_fails_or_leaves_without_delivering_blocks_the_next_until_retried() {
    let world = World::new("[terminal]\nlaunch_via_shell = false\n");
    world.ok(&["lanzar", "SE-VA"]);
    world.ok(&["lanzar", "FALLA"]);
    world.ok(&["lanzar", "--despues", "1", "ENTREGA nunca"]);
    let got = world.ok(&["esperar", "1", "2", "--max", "20"]);
    assert!(got.contains("se cerró sin entregar") && got.contains("no se pudo"), "{got}");
    let stuck = world.ok(&["esperar", "3", "--max", "20"]);
    assert!(stuck.contains("bloqueada por 1"), "{stuck}");
    let again = world.ok(&["reintentar", "1"]);
    assert!(again.contains("tarea 1: "), "{again}");
    assert!(world.fails(&["reintentar", "2"]).contains("mando pedir 2"));
}

#[test]
fn an_agent_that_left_its_shell_behind_is_noticed_and_a_silent_one_is_left_alone() {
    let mut world = World::new("");
    world.env.push(("MANDO_TASK_GRACE_MS".into(), "1500".into()));
    world.ok(&["lanzar", "SE-VA"]);
    world.ok(&["lanzar", "sigue trabajando"]);
    let got = world.ok(&["esperar", "1", "2", "--max", "6"]);
    assert!(got.contains("se cerró sin entregar"), "{got}");
    // El panel de la primera sigue abierto, con la shell.
    assert_eq!(world.panes.list().unwrap().len(), 2);
    assert!(world.ok(&["tarea", "2"]).contains("trabajando"));
}

#[test]
fn a_brief_too_long_for_an_argument_is_read_apart() {
    let world = World::new("");
    // Cada comilla ocupa cuatro letras una vez entrecomillada.
    let long = format!("{}\nfin", "'".repeat(40_000));
    world.ok(&["lanzar", "--", &long]);
    assert!(world.noted("1").contains("tarea 1 --encargo"));
    assert!(world.ok(&["tarea", "1", "--encargo"]).contains(&long));
}

#[test]
fn a_flow_goes_step_by_step_in_its_own_copy() {
    let world = World::new("").with_a_repo();
    let flow = r#"
[rol.escribe]
agents = ["codex", "claude"]
model = "modelo-x"
apart = true
text = "Escribe."
[rol.mira]
agents = ["no-existe", "opencode"]
text = "Mira."
[flujo.corto]
step = [
  { id = "uno", role = "escribe", task = "{encargo}\nCORRE echo b > b.txt\nENTREGA listo uno" },
  { id = "dos", role = "mira", after = ["uno"], in = "uno", task = "revisa {encargo}\nENTREGA listo dos" },
]
"#;
    std::fs::create_dir_all(world.path("repo/.mando")).unwrap();
    std::fs::write(world.path("repo/.mando/equipo.toml"), flow).unwrap();
    assert!(world.ok(&["flujo"]).contains("corto"));
    let made = world.ok(&["flujo", "corto", "agrega b"]);
    assert!(made.contains("tarea 1 · codex · escribe"), "{made}");
    assert!(made.contains("tarea 2 · opencode · mira"), "{made}");
    let got = world.ok(&["esperar", "1", "2", "--max", "30"]);
    assert!(got.contains("listo uno") && got.contains("listo dos"), "{got}");
    // El segundo trabajó donde el primero, y el repositorio quedó igual.
    let copy = world.path("repo/.mando/aparte/1").canonicalize().unwrap();
    assert!(copy.join("b.txt").exists() && !world.path("repo/b.txt").exists());
    assert!(world.noted("2.entorno").contains(&format!("carpeta={}", copy.display())));
    assert!(world.noted("2").contains("Rama: mando/1-uno-agrega-b"));
    // Cada agente recibe el encargo y el modelo a su manera.
    assert!(world.noted("1.argumentos").starts_with("--model\nmodelo-x\nEres la tarea 1"));
    assert!(world.noted("2.argumentos").starts_with("--prompt\nEres la tarea 2"));
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(world.path("repo"))
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&status.stdout).contains("aparte"));
    // Cerrar deja la copia en disco y dice dónde está.
    assert!(world.ok(&["equipo", "cerrar"]).contains("mando/1-uno-agrega-b"));
    assert!(copy.join("b.txt").exists());
}

#[test]
fn more_can_be_asked_in_the_same_session() {
    let world = World::new("");
    world.ok(&["lanzar", "ENTREGA primera"]);
    world.ok(&["esperar", "1", "--max", "20"]);
    world.ok(&["pedir", "1", "!mando listo 1 corregido #"]);
    let got = world.ok(&["esperar", "1", "--max", "20"]);
    assert!(got.contains("corregido"), "{got}");
}

#[test]
fn the_guide_is_installed_without_stepping_on_another_skill() {
    let world = World::new("").with_a_repo();
    let guide = world.ok(&["guia"]);
    assert!(guide.contains("mando lanzar") && guide.contains("desarrollo"), "{guide}");
    let other = world.path("repo/.agents/skills/mando");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("SKILL.md"), "de otro").unwrap();
    let said = world.ok(&["guia", "--instalar"]);
    assert!(said.contains("no es la de mando"), "{said}");
    assert_eq!(std::fs::read_to_string(other.join("SKILL.md")).unwrap(), "de otro");
    let own = std::fs::read_to_string(world.path("repo/.claude/skills/mando/SKILL.md")).unwrap();
    assert!(own.starts_with("---\nname: mando\n"));
    world.ok(&["equipo", "iniciar"]);
    assert!(world.ok(&["equipo", "definiciones"]).contains("revisor"));
    assert!(world.fails(&["equipo", "iniciar"]).contains("ya existe"));
}

/// Codex corre sus órdenes encerradas en la carpeta y desde un servicio suyo:
/// sin escribir en los datos de mando y sin las variables de su terminal.
#[test]
fn a_task_that_cannot_write_our_data_leaves_its_delivery_in_its_folder() {
    let world = World::new("");
    let data = world.dir.path().join("data");
    let repo = world.dir.path().join("repo");
    let left = repo.join(".mando/entregas/1");
    // Una que ya estuviera ahí no vale.
    std::fs::create_dir_all(left.parent().unwrap()).unwrap();
    std::fs::write(&left, "done\nfalsa").unwrap();
    world.ok(&["lanzar", "-a", "codex", "algo"]);
    assert!(!left.exists());

    let lock = |file: u32, dir: u32| {
        for entry in std::fs::read_dir(&data).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("mando.db") {
                let mode = std::fs::Permissions::from_mode(file);
                std::fs::set_permissions(entry.path(), mode).unwrap();
            }
        }
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(dir)).unwrap();
    };
    // Alguien la tiene abierta, como el vigilante.
    let watcher = mando_core::store::Store::open(&data.join("mando.db")).unwrap();
    lock(0o444, 0o555);
    let brief = world.run(&["tarea", "1", "--encargo"]);
    let done = world.run(&["listo", "1", "desde adentro"]);
    lock(0o644, 0o755);
    drop(watcher);
    assert!(brief.status.success() && said(&brief).contains("algo"), "{}", said(&brief));
    assert!(done.status.success() && left.exists(), "{}", said(&done));

    let got = world.ok(&["esperar", "1", "--max", "5"]);
    assert!(got.contains("desde adentro") && got.contains("lista"), "{got}");
    assert!(!left.exists());
}

#[test]
fn a_flow_can_be_given_a_title() {
    let world = World::new("");
    world.ok(&["flujo", "revision", "--titulo", "envíos", "un encargo que empieza largo"]);
    let list = world.ok(&["equipo"]);
    assert!(list.contains("una: envíos") && list.contains("junta: envíos"), "{list}");
}

#[test]
fn a_codex_task_is_known_by_its_conversation_and_told_its_instance() {
    let mut world = World::new("");
    world.env.push(("MANDO_INSTANCE".into(), "otra".into()));
    world.ok(&["lanzar", "-a", "codex", "algo"]);
    assert!(world.noted("1").contains("mando --instance otra listo 1"), "{}", world.noted("1"));

    let db = world.dir.path().join("data/mando.db");
    let store = mando_core::store::Store::open(&db).unwrap();
    store.set_task_session(1, "codex:hilo-1").unwrap();
    world.env.push(("CODEX_THREAD_ID".into(), "hilo-1".into()));
    let refused = world.run(&["lanzar", "otra más"]);
    assert!(!refused.status.success() && said(&refused).contains("tarea 1"), "{}", said(&refused));
    // Quien no hace una tarea sí puede, y queda como quien la encargó.
    world.env.push(("CODEX_THREAD_ID".into(), "hilo-2".into()));
    world.ok(&["lanzar", "otra más"]);
    let parent = store.tasks(0).unwrap().iter().find(|t| t.id == 2).unwrap().parent.clone();
    assert_eq!(parent.as_deref(), Some("codex:hilo-2"));
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}
