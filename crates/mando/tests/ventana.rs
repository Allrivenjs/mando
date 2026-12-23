//! La ventana única de punta a punta: `mando ventana` corriendo dentro de
//! una terminal emulada, con sus datos en carpetas aparte y un agente de
//! mentira. Nada de esto toca las sesiones ni las ventanas de verdad.
//!
//! Por ahora solo en Unix: los programas de mentira son guiones de sh.
#![cfg(unix)]

use mando_core::host::TerminalHost;
use mando_core::nudge::{State, When};
use mando_core::store::Store;
use mando_core::util::now_ms;
use mando_hosts::panes::PaneHost;
use mando_term::Terminal;
use mando_term::screen::Screen;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

const SOON: Duration = Duration::from_secs(8);
const F1: &str = "\x1bOP";
const F2: &str = "\x1bOQ";
const F3: &str = "\x1bOR";
const CTRL_PAGE_UP: &str = "\x1b[5;5~";
/// La tecla de mando y los cambios de sesión, como los manda una terminal
/// sin teclado moderno.
const CTRL_SPACE: &str = "\0";
const ALT_1: &str = "\x1b1";
const ALT_UP: &str = "\x1b[1;3A";
const ALT_DOWN: &str = "\x1b[1;3B";

/// Un mando aparte: sus carpetas, su agente de mentira y sus paneles.
struct World {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    panes: PaneHost,
}

/// Un «agente» que contesta lo que se le escribe y, como Claude Code, corre
/// lo que empiece por `!`. Si se le pide (`con-sesion` en su carpeta), deja
/// su sesión anotada igual que el de verdad: el archivo con su pid y el
/// transcrito, que es por donde mando la reconoce.
const AGENT: &str = r#"#!/bin/sh
if [ -f "$HOME/con-sesion" ]; then
  id="00000000-0000-4000-8000-$(printf %012d $$)"
  project="$HOME/.claude/projects/$(pwd | sed 's/[^A-Za-z0-9]/-/g')"
  mkdir -p "$HOME/.claude/sessions" "$project"
  printf '{"type":"user","timestamp":"2026-12-10T08:00:00.000Z","cwd":"%s","message":{"role":"user","content":"tarea de prueba"}}\n' "$PWD" > "$project/$id.jsonl"
  printf '{"pid":%d,"sessionId":"%s","cwd":"%s","kind":"interactive","status":"idle"}\n' $$ "$id" "$PWD" > "$HOME/.claude/sessions/$$.json"
fi
echo 'agente falso listo'
while read line; do
  case "$line" in
    '!'*) sh -c "${line#!}" ;;
    *) echo "eco: $line" ;;
  esac
done
"#;

/// Un «agente» como Codex desde la 0.175: su proceso no deja dicho qué sesión
/// corre, y su conversación solo existe en disco desde el primer mensaje.
const SILENT_AGENT: &str = r#"#!/bin/sh
id="01900000-0000-7000-8000-$(printf %012d $$)"
dir="$CODEX_HOME/sessions/2026/12/10"
file="$dir/rollout-2026-12-10T08-00-00-$id.jsonl"
echo 'codex falso listo'
while read line; do
  mkdir -p "$dir"
  [ -f "$file" ] || printf '{"timestamp":"2026-12-10T13:00:00.000Z","type":"session_meta","payload":{"id":"%s","timestamp":"2026-12-10T13:00:00.000Z","cwd":"%s","source":"cli"}}\n' "$id" "$PWD" > "$file"
  printf '{"timestamp":"2026-12-10T13:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"%s","images":[]}}\n' "$line" >> "$file"
  echo "eco: $line"
done
"#;

/// Un programa que le pide a su terminal lo que piden los agentes (pegado
/// en bloque, avisos de foco, teclado moderno), le pregunta lo que ellos
/// preguntan y enseña, tal cual, cada cosa que recibe.
const SPY: &str = r#"#!/usr/bin/env python3
import os, termios, tty
old = termios.tcgetattr(0)
tty.setraw(0)
def out(text):
    os.write(1, text.encode())
out("\x1b[?2004h\x1b[?1004h\x1b[>1u")
out("\x1b[?u\x1b[c\x1b]11;?\x07\x1b[6n")
out("espia lista\r\n")
try:
    while True:
        data = os.read(0, 4096)
        if not data or data == b"q":
            break
        seen = "".join("^[" if b == 27 else chr(b) if 32 <= b < 127 else "<%02x>" % b for b in data)
        out("rx " + seen + "\r\n")
finally:
    out("\x1b[<u\x1b[?1004l\x1b[?2004l")
    termios.tcsetattr(0, termios.TCSADRAIN, old)
    out("espia fuera\r\n")
"#;

impl World {
    fn new() -> World {
        World::build(false)
    }

    /// Con un agente que deja su sesión anotada, para lo que necesita
    /// saber qué sesión corre en cada panel.
    fn with_sessions() -> World {
        World::build(true)
    }

    fn build(sessions: bool) -> World {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["bin", "home", "data", "config"] {
            std::fs::create_dir_all(path(name)).unwrap();
        }
        for (name, script) in [("claude", AGENT), ("espia", SPY)] {
            let file = path("bin").join(name);
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        if sessions {
            std::fs::write(path("home").join("con-sesion"), "").unwrap();
            // Las carpetas temporales no se muestran si no se dice otra cosa.
            let config = format!("roots = [{:?}]\nignore = []\n", dir.path());
            std::fs::write(path("config").join("config.toml"), config).unwrap();
        }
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
            ("PATH".to_string(), search),
            ("SHELL".to_string(), "/bin/sh".to_string()),
            // Ningún kitty de verdad queda al alcance.
            ("MANDO_KITTY_ONLY".to_string(), "1".to_string()),
            // Ninguna prueba pregunta a la red por versiones nuevas.
            ("MANDO_UPDATE_URL".to_string(), "file:///no-existe".to_string()),
        ];
        let panes =
            PaneHost::at(path("data").join("run"), PathBuf::from(env!("CARGO_BIN_EXE_mando")));
        World { dir, env, panes }
    }

    /// Para lo que acaba pidiéndole a kitty una ventana nueva: un `kitty`
    /// de mentira, que solo anota lo que le piden, queda por delante del de
    /// verdad. Y por si acaso, sin pantalla a la que conectarse: nada de
    /// esto puede abrir una ventana en el escritorio.
    fn with_a_fake_kitty(mut self) -> World {
        let fake = self.dir.path().join("bin").join("kitty");
        let script = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/pedidos-a-kitty\"\n\
                      case \"$*\" in\n  *' ls') cat \"$HOME/kitty-ls.json\" 2>/dev/null || echo '[]' ;;\n  \
                      *' launch '*) echo 42 ;;\nesac\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let first = self.env.iter().find(|(name, _)| name == "PATH").unwrap().1.clone();
        assert!(first.starts_with(&self.dir.path().join("bin").display().to_string()));
        self.env.push(("WAYLAND_DISPLAY".into(), "mando-prueba-sin-pantalla".into()));
        self.env.push(("DISPLAY".into(), String::new()));
        self
    }

    /// Un kitty «en marcha» con el que hablar: su socket existe y es de un
    /// proceso vivo (esta prueba), y el `kitty` de mentira contesta por él
    /// con el listado que se le deje. El escritorio también es de mentira:
    /// un `hyprctl` que solo anota. El socket vive mientras viva lo devuelto.
    fn with_a_kitty_to_talk_to(mut self) -> (World, std::os::unix::net::UnixListener) {
        let runtime = self.dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let pid = std::process::id();
        let socket = runtime.join(format!("kitty-{pid}"));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let fake = self.dir.path().join("bin").join("hyprctl");
        let script = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/pedidos-a-hyprctl\"\necho '[]'\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (name, value) in [
            ("XDG_RUNTIME_DIR", runtime.display().to_string()),
            ("MANDO_KITTY_ONLY", pid.to_string()),
            ("KITTY_PID", pid.to_string()),
            ("KITTY_LISTEN_ON", format!("unix:{}", socket.display())),
            ("KITTY_WINDOW_ID", "3".to_string()),
            ("HYPRLAND_INSTANCE_SIGNATURE", "mando-prueba-sin-escritorio".to_string()),
        ] {
            self.set(name, &value);
        }
        (self, listener)
    }

    fn set(&mut self, name: &str, value: &str) {
        self.env.retain(|(known, _)| known != name);
        self.env.push((name.to_string(), value.to_string()));
    }

    /// Lo que ese kitty dice tener abierto (la salida de `kitty @ ls`).
    fn kitty_lists(&self, json: &str) {
        std::fs::write(self.dir.path().join("home").join("kitty-ls.json"), json).unwrap();
    }

    /// Los pedidos a kitty que llevan ese texto, olvidando los demás.
    fn asked_to(&self, what: &str) -> Vec<String> {
        self.asked_of_kitty().lines().filter(|l| l.contains(what)).map(str::to_string).collect()
    }

    fn forget_requests(&self) {
        let _ = std::fs::remove_file(self.dir.path().join("home").join("pedidos-a-kitty"));
    }

    /// Lo que se le pidió a ese kitty de mentira, un pedido por renglón.
    fn asked_of_kitty(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("home").join("pedidos-a-kitty"))
            .unwrap_or_default()
    }

    /// Corre `mando` con esos argumentos, como desde otra terminal.
    fn mando(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_mando"))
            .args(args)
            .envs(self.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    /// La ventana de mando, dentro de una terminal emulada de ese tamaño.
    fn window(&self, cols: u16, rows: u16) -> Terminal {
        let argv = [env!("CARGO_BIN_EXE_mando").to_string(), "ventana".to_string()];
        Terminal::spawn_with(&argv, None, &self.env, cols, rows).unwrap()
    }
}

impl Drop for World {
    /// Lo que quede corriendo se cierra, pase lo que pase en la prueba.
    fn drop(&mut self) {
        for window in self.panes.list().unwrap_or_default() {
            let _ = self.panes.close(window.window);
        }
    }
}

fn shows(outer: &mut Terminal, needle: &str) -> bool {
    outer.wait_for(SOON, |screen: &Screen| screen.text().contains(needle))
}

fn press(outer: &mut Terminal, keys: &str) {
    outer.send(keys.as_bytes()).unwrap();
}

#[test]
fn sessions_live_inside_the_window_and_outlive_it() {
    let world = World::new();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());

    // La barra tiene el teclado: `n` abre una sesión nueva, embebida.
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    // Y el teclado pasa al chat: lo que se escribe le llega al agente.
    press(&mut outer, "hola\r");
    assert!(shows(&mut outer, "eco: hola"), "{}", outer.screen.text());

    // F2 lleva a la barra: ahora las teclas son suyas, no del agente.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    // `?` lista todos los atajos: los de la barra y, con otro `?`, lo que
    // abre la tecla de mando.
    press(&mut outer, "?");
    assert!(shows(&mut outer, "continua · quitarlo"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("eco: ?"));
    press(&mut outer, "?");
    assert!(shows(&mut outer, "y después una tecla"), "{}", outer.screen.text());
    // esc cierra la lista, y otro esc devuelve al chat.
    press(&mut outer, "\x1b");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("atajos de mando")));
    press(&mut outer, "\x1b");
    assert!(shows(&mut outer, "ctrl+espacio atajos"), "{}", outer.screen.text());
    press(&mut outer, "otra\r");
    assert!(shows(&mut outer, "eco: otra"), "{}", outer.screen.text());

    // Desde la barra, `f` abre el panel completo encima; `q` lo cierra y
    // todo sigue donde estaba.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"));
    press(&mut outer, "f");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("eco: otra")), "{}", outer.screen.text());
    let panel = outer.screen.text();
    press(&mut outer, "q");
    assert!(shows(&mut outer, "eco: otra"), "panel:\n{panel}\n\ndespués:\n{}", outer.screen.text());
    press(&mut outer, F2);
    assert!(shows(&mut outer, "ctrl+espacio atajos"));

    // F1 abre los comandos; se filtran escribiendo. Una terminal suelta.
    press(&mut outer, F1);
    assert!(shows(&mut outer, "Salir de mando"), "{}", outer.screen.text());
    press(&mut outer, "terminal");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("Salir de mando")));
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "2/2"), "{}", outer.screen.text());
    press(&mut outer, "echo $((6*7)) listo\r");
    assert!(shows(&mut outer, "42 listo"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("eco: otra"));

    // ctrl+RePág vuelve al panel anterior, con todo lo que tenía.
    press(&mut outer, CTRL_PAGE_UP);
    assert!(shows(&mut outer, "1/2"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "eco: otra"), "{}", outer.screen.text());

    // Salir de la ventana no cierra nada de lo que corre dentro.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"));
    press(&mut outer, "q");
    assert!(shows(&mut outer, "¿salir de mando?"));
    press(&mut outer, "s");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed(), "la ventana no cerró");
    let alive = world.panes.list().unwrap();
    assert_eq!(alive.len(), 2, "{alive:#?}");
    let agent = alive.iter().find(|w| w.title.contains("Claude")).unwrap_or(&alive[0]);
    // Mientras nadie mira se le puede seguir escribiendo.
    world.panes.send_text(agent.window, "sin ventana\r").unwrap();

    // Al volver a abrirla se reconecta y muestra lo que se veía.
    let mut outer = world.window(100, 28);
    assert!(shows(&mut outer, "eco: sin ventana"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("eco: hola"), "{}", outer.screen.text());
    press(&mut outer, "tercera\r");
    assert!(shows(&mut outer, "eco: tercera"), "{}", outer.screen.text());
}

#[test]
fn dragging_over_the_chat_copies_and_the_wheel_shows_what_scrolled_away() {
    let world = World::new();
    let mut outer = world.window(120, 16);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"));
    press(&mut outer, "una frase para copiar\r");
    assert!(shows(&mut outer, "eco: una frase para copiar"), "{}", outer.screen.text());

    // Arrastrar sobre «frase para» lo deja en el portapapeles.
    let lines = outer.screen.lines();
    let row = lines.iter().position(|line| line.contains("eco: una frase")).unwrap();
    let col = lines[row].chars().position(|c| c == 'f').unwrap();
    let (x, y) = (col + 1, row + 1);
    press(&mut outer, &format!("\x1b[<0;{x};{y}M"));
    press(&mut outer, &format!("\x1b[<32;{};{y}M", x + 9));
    press(&mut outer, &format!("\x1b[<0;{};{y}m", x + 9));
    assert!(shows(&mut outer, "copiado: 10 caracteres"), "{}", outer.screen.text());
    assert_eq!(outer.screen.take_copied(), ["frase para"]);

    // Con más de lo que cabe, la rueda trae lo de atrás y lo dice arriba.
    for n in 0..20 {
        press(&mut outer, &format!("renglón {n}\r"));
    }
    assert!(shows(&mut outer, "eco: renglón 19"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("agente falso listo"));
    for _ in 0..20 {
        press(&mut outer, &format!("\x1b[<64;{x};{y}M"));
    }
    assert!(shows(&mut outer, "renglones atrás"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    // Buscar en lo escrito: va al hallazgo anterior y lo trae a la vista.
    press(&mut outer, "fin de la rueda\r");
    assert!(shows(&mut outer, "eco: fin de la rueda"));
    assert!(!outer.screen.text().contains("agente falso listo"));
    press(&mut outer, F1);
    assert!(shows(&mut outer, "Ir a la barra de sesiones"), "{}", outer.screen.text());
    press(&mut outer, "buscar\r");
    assert!(shows(&mut outer, "buscar: ▏"), "{}", outer.screen.text());
    press(&mut outer, "FALSO\r");
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "no aparece más atrás"), "{}", outer.screen.text());
    press(&mut outer, "\x1b");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("buscar:")));

    // Escribir vuelve al final.
    press(&mut outer, "fin\r");
    assert!(shows(&mut outer, "eco: fin"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("renglones atrás"));
}

#[test]
fn a_full_screen_editor_survives_closing_and_reopening_the_window() {
    let world = World::new();
    let mut outer = world.window(110, 24);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    // Una terminal suelta, desde los comandos, y vim dentro.
    press(&mut outer, F1);
    assert!(shows(&mut outer, "Ir a la barra de sesiones"));
    press(&mut outer, "terminal");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("Ir a la barra de sesiones")));
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "· terminal"), "{}", outer.screen.text());
    press(&mut outer, "vim -u NONE -N -i NONE\r");
    assert!(outer.wait_for(SOON, |s| s.lines().iter().filter(|l| l.ends_with("│~")).count() > 5));
    press(&mut outer, "iescrito en vim\x1b");
    assert!(shows(&mut outer, "escrito en vim"), "{}", outer.screen.text());

    // Se cierra la ventana con el editor abierto…
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"));
    press(&mut outer, "q");
    assert!(shows(&mut outer, "¿salir de mando?"));
    press(&mut outer, "s");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed());

    // Sin ventana, el editor sigue abierto bajo su guardián.
    let pane = world.panes.list().unwrap()[0].window;
    assert!(world.panes.read_text(pane, false).unwrap().starts_with("escrito en vim"));

    // …y al reabrirla, de otro tamaño, el editor está como se dejó y sigue
    // siendo un editor: se puede seguir escribiendo en él.
    let mut outer = world.window(100, 20);
    assert!(shows(&mut outer, "escrito en vim"), "{}", outer.screen.text());
    assert!(outer.wait_for(SOON, |s| s.lines().iter().filter(|l| l.ends_with("│~")).count() > 5));
    press(&mut outer, "A y sigue\x1b");
    assert!(shows(&mut outer, "escrito en vim y sigue"), "{}", outer.screen.text());
    // El editor sabe el tamaño de su panel: 100 columnas menos la barra (30)
    // y el borde, y un renglón menos por la franja de arriba.
    press(&mut outer, ":set columns? lines?\r");
    assert!(shows(&mut outer, "columns=69"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "lines=19"), "{}", outer.screen.text());
    // Al salir del editor vuelve la terminal que había debajo.
    press(&mut outer, ":q!\r");
    // Hasta que no salió no se escribe más: el editor se lleva consigo lo
    // que haya leído de más.
    assert!(shows(&mut outer, "vim -u NONE"), "{}", outer.screen.text());
    press(&mut outer, "echo fuera-$((1+1))\r");
    assert!(shows(&mut outer, "fuera-2"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("vim -u NONE"), "{}", outer.screen.text());
}

/// Abre los comandos, escribe para filtrar y elige el que queda.
/// `n` pregunta en qué carpeta; ↵ acepta la primera que se ofrece, que es
/// la de la sesión bajo el cursor (o la de la persona, si no hay ninguna).
fn new_here(outer: &mut Terminal) {
    press(outer, "n");
    assert!(shows(outer, "¿en qué carpeta?"), "{}", outer.screen.text());
    press(outer, "\r");
}

fn command(outer: &mut Terminal, filter: &str) {
    press(outer, F1);
    assert!(shows(outer, "Ir a la barra de sesiones"), "{}", outer.screen.text());
    press(outer, filter);
    assert!(outer.wait_for(SOON, |s| !s.text().contains("Ir a la barra de sesiones")));
    press(outer, "\r");
}

#[test]
fn two_sessions_can_be_on_screen_at_once() {
    let world = World::new();
    let mut outer = world.window(150, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "primera\r");
    assert!(shows(&mut outer, "eco: primera"));
    command(&mut outer, "terminal");
    assert!(shows(&mut outer, "2/2"), "{}", outer.screen.text());
    press(&mut outer, "echo $((6*7)) listo\r");
    assert!(shows(&mut outer, "42 listo"));
    assert!(!outer.screen.text().contains("eco: primera"));

    // Las dos a la vez: la terminal sigue con el teclado y el agente queda
    // a la vista al lado.
    command(&mut outer, "dos sesiones");
    let both = |s: &Screen| s.text().contains("42 listo") && s.text().contains("eco: primera");
    assert!(outer.wait_for(SOON, both), "{}", outer.screen.text());
    assert!(shows(&mut outer, "pasar aquí"), "{}", outer.screen.text());
    // Cada programa sabe el tamaño de su mitad: de 150 columnas, 30 son de
    // la barra y dos de los bordes.
    press(&mut outer, "stty size\r");
    assert!(shows(&mut outer, "29 59"), "{}", outer.screen.text());

    // F3 pasa el teclado a la otra, sin mover ninguna de su sitio.
    press(&mut outer, F3);
    press(&mut outer, "segunda\r");
    assert!(shows(&mut outer, "eco: segunda"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("42 listo"));
    let row = |s: &Screen, needle: &str| s.lines().iter().position(|l| l.contains(needle));
    let agent = outer.screen.lines().iter().find(|l| l.contains("eco: segunda")).cloned().unwrap();
    assert!(agent.find("eco: segunda") > agent.find("│"), "{agent}");
    assert!(row(&outer.screen, "42 listo").is_some());
    press(&mut outer, F3);
    press(&mut outer, "echo vuelta-$((2+2))\r");
    assert!(shows(&mut outer, "vuelta-4"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("eco: echo vuelta"));

    // Y de vuelta a una sola, que recupera todo el ancho.
    command(&mut outer, "dos sesiones");
    assert!(
        outer.wait_for(SOON, |s| !s.text().contains("eco: segunda")),
        "{}",
        outer.screen.text()
    );
    press(&mut outer, "stty size\r");
    assert!(shows(&mut outer, "29 119"), "{}", outer.screen.text());
}

#[test]
fn a_program_gets_from_its_panel_what_an_agent_asks_of_a_terminal() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("sin python3: no se prueba");
        return;
    }
    let world = World::new();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    command(&mut outer, "terminal");
    assert!(shows(&mut outer, "· terminal"), "{}", outer.screen.text());
    press(&mut outer, "espia\r");
    assert!(shows(&mut outer, "espia lista"), "{}", outer.screen.text());
    // Lo que preguntó tiene respuesta: el teclado moderno que pidió, qué
    // terminal es, el color de fondo y dónde está el cursor.
    for answer in ["^[[?1u", "^[[?6", "^[]11;rgb:", "R"] {
        assert!(shows(&mut outer, answer), "falta {answer}:\n{}", outer.screen.text());
    }
    // mayús+enter llega distinguible de enter, como lo esperan los agentes.
    press(&mut outer, "\x1b[13;2u");
    assert!(shows(&mut outer, "rx ^[[13;2u"), "{}", outer.screen.text());
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "rx <0d>"), "{}", outer.screen.text());
    // Un pegado llega entero y marcado como pegado.
    press(&mut outer, "\x1b[200~pegado en bloque\x1b[201~");
    assert!(shows(&mut outer, "rx ^[[200~pegado en bloque^[[201~"), "{}", outer.screen.text());
    // Al pasar el teclado a la barra y volver, el programa se entera.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "rx ^[[O"), "{}", outer.screen.text());
    press(&mut outer, F2);
    assert!(shows(&mut outer, "rx ^[[I"), "{}", outer.screen.text());
    press(&mut outer, "q");
    assert!(shows(&mut outer, "espia fuera"), "{}", outer.screen.text());
}

#[test]
fn a_scheduled_continua_is_typed_into_an_embedded_session() {
    let world = World::with_sessions();
    let mando = env!("CARGO_BIN_EXE_mando");
    let mut outer = world.window(130, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    // Como al escribir `! mando continua . +1m` en el chat del agente: mando
    // reconoce la sesión desde la que se le llama.
    press(&mut outer, &format!("!{mando} continua . +1m\r"));
    assert!(shows(&mut outer, "se escribirá en"), "{}", outer.screen.text());

    // Lo programado apunta al panel donde corre esa sesión.
    let store = Store::open(&world.dir.path().join("data").join("mando.db")).unwrap();
    let pane = world.panes.list().unwrap()[0].window;
    let pending = store.nudges(now_ms()).unwrap();
    let mut nudge = pending.into_iter().find(|n| n.state == State::Pending).unwrap();
    assert_eq!(nudge.window, Some(pane));
    assert_eq!(nudge.text, "continua");
    // No se espera el minuto: se adelanta a ya. La ventana lo escribe, y
    // solo al verlo en la entrada del agente pulsa Enter.
    nudge.when = When::At(now_ms() + 200);
    store.add_nudge(&nudge).unwrap();
    assert!(shows(&mut outer, "eco: continua"), "{}", outer.screen.text());
    let done = store.nudges(0).unwrap();
    assert!(done.iter().any(|n| n.state == State::Sent), "{done:#?}");

    // Sin ventana lo escribe el vigilante, que llega al panel por su guardián.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"));
    press(&mut outer, "q");
    assert!(shows(&mut outer, "¿salir de mando?"));
    press(&mut outer, "s");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed(), "la ventana no cerró");
    nudge.when = When::At(now_ms() + 200);
    store.add_nudge(&nudge).unwrap();
    let mut watcher = std::process::Command::new(mando)
        .args(["watch", "--interval", "2"])
        .envs(world.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let typed = |text: &str| text.matches("eco: continua").count() == 2;
    let start = std::time::Instant::now();
    let mut seen = String::new();
    while start.elapsed() < SOON * 2 && !typed(&seen) {
        std::thread::sleep(Duration::from_millis(100));
        seen = world.panes.read_text(pane, true).unwrap_or_default();
    }
    let _ = watcher.kill();
    let _ = watcher.wait();
    assert!(typed(&seen), "{seen}");
}

#[test]
fn the_window_works_on_the_real_kitty_engine() {
    // kitty de verdad pero sin ventana: su intérprete de Python trae el
    // lector de escapes y el codificador de teclas con que trabaja. Lo que
    // se comprueba está en `kitty_engine.py`.
    if std::process::Command::new("kitty").arg("--version").output().is_err() {
        eprintln!("sin kitty: no se prueba");
        return;
    }
    let world = World::new();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/kitty_engine.py");
    let mando = env!("CARGO_BIN_EXE_mando");
    let code = format!(
        "import runpy, sys; sys.argv = [{script:?}, {mando:?}]; \
         runpy.run_path({script:?}, run_name='__main__')"
    );
    let out = std::process::Command::new("kitty")
        .args(["+runpy", &code])
        .envs(world.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .env_remove("KITTY_LISTEN_ON")
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    if out.status.code() == Some(77) {
        eprintln!("{report}");
        return;
    }
    let errors = String::from_utf8_lossy(&out.stderr);
    eprintln!("{report}");
    assert!(out.status.success(), "{report}\n{errors}");
    assert!(report.lines().filter(|line| line.starts_with("ok")).count() >= 25, "{report}");
}

#[test]
fn the_watcher_moves_on_to_a_newly_installed_binary() {
    use std::os::unix::fs::MetadataExt;
    let world = World::new();
    let installed = world.dir.path().join("bin").join("mando");
    std::fs::copy(env!("CARGO_BIN_EXE_mando"), &installed).unwrap();
    // Recién copiado, el ejecutable puede dar «archivo ocupado» si otra
    // prueba lanzó un proceso mientras se escribía: se reintenta.
    let spawn = || {
        std::process::Command::new(&installed)
            .args(["watch", "--interval", "2"])
            .envs(world.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    let mut tries = 0;
    let mut watcher = loop {
        match spawn() {
            Ok(child) => break child,
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("no pude lanzar el vigilante: {e}"),
        }
    };
    // El archivo que corre el proceso y el que hay en su ruta.
    let running = PathBuf::from(format!("/proc/{}/exe", watcher.id()));
    let current = || match (std::fs::metadata(&running), std::fs::metadata(&installed)) {
        (Ok(a), Ok(b)) => a.ino() == b.ino(),
        _ => false,
    };
    assert!(current());
    // Una actualización: otro archivo, puesto de golpe en el mismo sitio.
    let fresh = installed.with_extension("nuevo");
    std::fs::copy(env!("CARGO_BIN_EXE_mando"), &fresh).unwrap();
    std::fs::rename(&fresh, &installed).unwrap();
    let start = std::time::Instant::now();
    while start.elapsed() < SOON && !current() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let moved = current();
    let _ = watcher.kill();
    let _ = watcher.wait();
    assert!(moved, "el vigilante siguió con el ejecutable anterior");
}

#[test]
fn a_crossterm_program_runs_inside_a_panel() {
    // Codex está hecho con las mismas piezas que mando (ratatui y crossterm).
    // El banco de pruebas de mando, corriendo dentro de un panel, es un
    // programa de esa familia: pantalla alterna, ratón, y el teclado moderno
    // que le pregunta a su terminal si existe antes de pedirlo.
    let world = World::new();
    let mando = env!("CARGO_BIN_EXE_mando");
    let mut outer = world.window(130, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    command(&mut outer, "terminal");
    assert!(shows(&mut outer, "· terminal"), "{}", outer.screen.text());
    press(&mut outer, &format!("{mando} term -- sh\r"));
    assert!(shows(&mut outer, "F12    salir"), "{}", outer.screen.text());
    // Lo que se teclea atraviesa las dos capas y llega a la shell de dentro.
    press(&mut outer, "echo dentro-$((3*3))\r");
    assert!(shows(&mut outer, "dentro-9"), "{}", outer.screen.text());
    // F12 sale del programa, y lo que había debajo vuelve como estaba.
    press(&mut outer, "\x1b[24~");
    assert!(
        outer.wait_for(SOON, |s| !s.text().contains("F12    salir")),
        "{}",
        outer.screen.text()
    );
    press(&mut outer, "echo fuera-$((2*2))\r");
    assert!(shows(&mut outer, "fuera-4"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("term -- sh"), "{}", outer.screen.text());
}

/// Sale de la ventana desde el chat, o desde la barra si no hay nada abierto.
fn quit(outer: &mut Terminal) {
    press(outer, F2);
    let at_side = |screen: &Screen| {
        let text = screen.text();
        text.contains("teclado en la barra") || text.contains("Nada abierto en esta ventana")
    };
    assert!(outer.wait_for(SOON, at_side), "{}", outer.screen.text());
    press(outer, "q");
    assert!(shows(outer, "¿salir de mando?"));
    press(outer, "s");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed(), "la ventana no cerró");
}

#[test]
fn going_to_an_embedded_session_with_no_window_open_asks_for_the_window() {
    let world = World::with_sessions().with_a_fake_kitty();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    // Lo último que se mostró es una terminal suelta, no la sesión.
    command(&mut outer, "terminal");
    assert!(shows(&mut outer, "2/2"), "{}", outer.screen.text());
    quit(&mut outer);
    assert_eq!(world.asked_of_kitty(), "");

    // Desde otra terminal se pide ir a la sesión: no hay ventana que la
    // muestre, así que mando le pide a kitty una con `mando ventana`.
    let out = world.mando(&["open", "00000000"]);
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{said}");
    let asked = world.asked_of_kitty();
    assert_eq!(asked.lines().count(), 1, "{asked}");
    assert!(asked.contains("--detach") && asked.contains("--class mando"), "{asked}");
    assert!(asked.trim_end().ends_with("mando ventana"), "{asked}");

    // Y esa ventana, al abrirse, muestra la sesión pedida, no lo último.
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "1/2"), "{}", outer.screen.text());
    press(&mut outer, "sigo aqui\r");
    assert!(shows(&mut outer, "eco: sigo aqui"), "{}", outer.screen.text());
}

#[test]
fn with_the_window_as_the_host_everything_opens_embedded() {
    let world = World::with_sessions().with_a_fake_kitty();
    let config = world.dir.path().join("config").join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[terminal]\nhost = \"mando\"\n");
    std::fs::write(&config, text).unwrap();
    let home = world.dir.path().join("home");

    // Sin ventana abierta, `mando app` (el atajo del escritorio) pide una.
    let out = world.mando(&["app"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let asked = world.asked_of_kitty();
    assert!(asked.trim_end().ends_with("mando ventana"), "{asked}");

    // `mando` a secas es la ventana única.
    let argv = [env!("CARGO_BIN_EXE_mando").to_string()];
    let mut outer = Terminal::spawn_with(&argv, None, &world.env, 120, 30).unwrap();
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());

    // Una sesión nueva pedida desde otra terminal se abre embebida, y la
    // ventana la muestra sin que nadie se lo diga. A kitty no se le pide nada.
    let out = world.mando(&["new", &home.display().to_string()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "desde fuera\r");
    assert!(shows(&mut outer, "eco: desde fuera"), "{}", outer.screen.text());
    assert_eq!(world.asked_of_kitty(), asked);
    assert_eq!(world.panes.list().unwrap().len(), 1);

    // Una segunda ventana no se abre: ya hay una.
    let out = world.mando(&["ventana"]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(said.contains("ya tiene su ventana abierta") || !out.status.success(), "{said}");
    quit(&mut outer);
    assert_eq!(world.panes.list().unwrap().len(), 1);
}

#[test]
fn the_shortcut_opens_the_window_through_a_kitty_that_is_running() {
    let (mut world, _socket) = World::with_sessions().with_a_fake_kitty().with_a_kitty_to_talk_to();
    let config = world.dir.path().join("config").join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[terminal]\nhost = \"mando\"\n");
    std::fs::write(&config, text).unwrap();
    let said = |out: &std::process::Output| {
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };

    // Sin nada de mando en ese kitty: una ventana del sistema propia, con la
    // clase de mando, y al frente.
    world.kitty_lists("[]");
    let out = world.mando(&["app"]);
    assert!(out.status.success(), "{}", said(&out));
    let launches = world.asked_to(" launch ");
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert!(launches[0].contains("--type=os-window"), "{launches:?}");
    assert!(launches[0].contains("--os-window-class=mando"), "{launches:?}");
    assert!(launches[0].trim_end().ends_with("mando ventana"), "{launches:?}");
    let focused = world.asked_to(" focus-window ");
    assert_eq!(focused.len(), 1, "{focused:?}");
    assert!(focused[0].contains("--match=id:42"), "{focused:?}");

    // Con el panel de antes todavía abierto (la pestaña 6): la ventana única
    // va como pestaña nueva de esa misma ventana de kitty, no a otra parte.
    world.forget_requests();
    world.kitty_lists(
        r#"[{"id": 1, "tabs": [{"id": 6, "windows": [
            {"id": 7, "user_vars": {"mando_app": "home"},
             "foreground_processes": [{"cmdline": ["/home/u/.local/bin/mando"]}]}]}]}]"#,
    );
    let out = world.mando(&["app"]);
    assert!(out.status.success(), "{}", said(&out));
    let launches = world.asked_to(" launch ");
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert!(launches[0].contains("--type=tab"), "{launches:?}");
    assert!(launches[0].contains("--match=id:6"), "{launches:?}");
    assert!(launches[0].trim_end().ends_with("mando ventana"), "{launches:?}");

    // Y con la ventana única ya abierta en una ventana de kitty (la 9), el
    // atajo no abre otra: trae esa al frente.
    world.set("KITTY_WINDOW_ID", "9");
    let argv = [env!("CARGO_BIN_EXE_mando").to_string(), "ventana".to_string()];
    let mut outer = Terminal::spawn_with(&argv, None, &world.env, 120, 30).unwrap();
    assert!(shows(&mut outer, "ctrl+espacio atajos"), "{}", outer.screen.text());
    world.set("KITTY_WINDOW_ID", "3");
    world.forget_requests();
    let out = world.mando(&["app"]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(world.asked_to(" launch ").is_empty(), "{:?}", world.asked_to(" launch "));
    let focused = world.asked_to(" focus-window ");
    assert_eq!(focused.len(), 1, "{focused:?}");
    assert!(focused[0].contains("--match=id:9"), "{focused:?}");
    quit(&mut outer);
}

#[test]
fn a_key_mando_keeps_for_itself_can_be_passed_on_to_the_program() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("sin python3: no se prueba");
        return;
    }
    let world = World::new();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    command(&mut outer, "terminal");
    assert!(shows(&mut outer, "· terminal"), "{}", outer.screen.text());
    press(&mut outer, "espia\r");
    assert!(shows(&mut outer, "espia lista"), "{}", outer.screen.text());
    // F2 es de mando: lleva a la barra y vuelve, y el programa no la ve.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    press(&mut outer, F2);
    assert!(shows(&mut outer, "ctrl+espacio atajos"), "{}", outer.screen.text());
    assert!(!outer.screen.text().contains("rx ^[[Q"), "{}", outer.screen.text());
    // Pedida para el programa (Codex usa F2 para sus avisos), la siguiente
    // le llega tal como la manda kitty, y mando no cambia de sitio.
    command(&mut outer, "tecla al programa");
    assert!(shows(&mut outer, "pulsa la tecla para el programa"), "{}", outer.screen.text());
    press(&mut outer, F2);
    assert!(shows(&mut outer, "rx ^[[Q"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("ctrl+espacio atajos"), "{}", outer.screen.text());
    // Solo esa: la siguiente F2 vuelve a ser de mando.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
}

#[test]
fn a_session_whose_agent_does_not_say_which_one_it_runs_shows_up_by_itself() {
    let mut world = World::with_sessions();
    let config = world.dir.path().join("config").join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[terminal]\nhost = \"mando\"\n");
    std::fs::write(&config, text).unwrap();
    let home = world.dir.path().join("home");
    world.set("CODEX_HOME", &home.join(".codex").display().to_string());
    let codex = world.dir.path().join("bin").join("codex");
    std::fs::write(&codex, SILENT_AGENT).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Lo que la barra lista: las primeras columnas de cada renglón.
    let listed = |screen: &Screen, title: &str| {
        screen.text().lines().any(|row| row.chars().take(30).collect::<String>().contains(title))
    };

    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());
    let out = world.mando(&["new", "--agent", "codex", &home.display().to_string()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(shows(&mut outer, "codex falso listo"), "{}", outer.screen.text());

    // Con su primer mensaje aparece la conversación en disco. Nadie relee el
    // índice por ella (no hay vigilante ni `mando ls`): la barra la encuentra.
    press(&mut outer, "tarea sin dueño\r");
    assert!(shows(&mut outer, "eco: tarea sin dueño"), "{}", outer.screen.text());
    let found = outer.wait_for(Duration::from_secs(25), |screen| listed(screen, "tarea sin dueño"));
    assert!(found, "{}", outer.screen.text());
    quit(&mut outer);
}

#[test]
fn every_shortcut_is_reachable_without_function_keys() {
    // Con sesiones que la barra pueda listar: de ahí sale su número.
    let world = World::with_sessions();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "ctrl+espacio   todos los atajos"), "{}", outer.screen.text());
    new_here(&mut outer);
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "hola\r");
    assert!(shows(&mut outer, "eco: hola"), "{}", outer.screen.text());

    // ctrl+espacio lista los atajos desde el chat; `?` pasa a las teclas de
    // la barra y del chat, y ctrl+espacio otra vez la cierra.
    press(&mut outer, CTRL_SPACE);
    assert!(shows(&mut outer, "y después una tecla"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "Ir a la sesión con ese número"), "{}", outer.screen.text());
    press(&mut outer, "?");
    assert!(shows(&mut outer, "En la barra de sesiones"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "mayús+arrastrar"), "{}", outer.screen.text());
    press(&mut outer, CTRL_SPACE);
    assert!(outer.wait_for(SOON, |s| !s.text().contains("atajos de mando")));

    // Tras ctrl+espacio, una letra hace lo suyo: `t` abre una terminal.
    press(&mut outer, CTRL_SPACE);
    assert!(shows(&mut outer, "y después una tecla"), "{}", outer.screen.text());
    press(&mut outer, "t");
    assert!(shows(&mut outer, "2/2"), "{}", outer.screen.text());
    press(&mut outer, "echo $((6*7)) listo\r");
    assert!(shows(&mut outer, "42 listo"), "{}", outer.screen.text());

    // alt con el número lleva a esa sesión; alt con las flechas, a la de al
    // lado. La sesión es la primera: va antes que la terminal suelta.
    press(&mut outer, ALT_1);
    assert!(shows(&mut outer, "1/2"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "eco: hola"), "{}", outer.screen.text());
    press(&mut outer, ALT_DOWN);
    assert!(shows(&mut outer, "2/2"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "42 listo"), "{}", outer.screen.text());
    press(&mut outer, ALT_UP);
    assert!(shows(&mut outer, "1/2"), "{}", outer.screen.text());
    // En la barra, la sesión lleva ese número al final de su título.
    let numbered = |screen: &Screen| {
        screen.text().lines().any(|line| {
            let side: String = line.chars().take(29).collect();
            side.contains('●') && side.trim_end().ends_with(" 1")
        })
    };
    assert!(outer.wait_for(SOON, numbered), "{}", outer.screen.text());
    // Y con el teclado en el chat, el pie de la barra dice cómo cambiar.
    assert!(shows(&mut outer, "alt+1…9"), "{}", outer.screen.text());

    // ctrl+espacio y `b` pasan el teclado a la barra. Lo que ahí no hace
    // nada lo dice, y ctrl+c no cierra la ventana.
    press(&mut outer, CTRL_SPACE);
    assert!(shows(&mut outer, "y después una tecla"), "{}", outer.screen.text());
    press(&mut outer, "b");
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    press(&mut outer, "z");
    assert!(shows(&mut outer, "esc: al chat"), "{}", outer.screen.text());
    press(&mut outer, "\x03");
    // `q` pregunta antes de salir, y cualquier otra tecla lo deja.
    press(&mut outer, "q");
    assert!(shows(&mut outer, "¿salir de mando?"), "{}", outer.screen.text());
    press(&mut outer, "\x1b");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("¿salir de mando?")));
    assert!(!outer.closed(), "la ventana se cerró sin confirmar");
    press(&mut outer, "\x1b");
    assert!(shows(&mut outer, "ctrl+espacio atajos"), "{}", outer.screen.text());

    // Y lo escrito sigue llegando al agente, sin restos de esas teclas.
    press(&mut outer, "sigo\r");
    assert!(shows(&mut outer, "eco: sigo"), "{}", outer.screen.text());

    // ctrl+espacio y `q` salen; lo abierto sigue corriendo.
    press(&mut outer, CTRL_SPACE);
    assert!(shows(&mut outer, "y después una tecla"), "{}", outer.screen.text());
    press(&mut outer, "q");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed(), "la ventana no cerró");
    assert_eq!(world.panes.list().unwrap().len(), 2);
}

#[test]
fn a_new_session_asks_where_and_offers_the_folders_already_used() {
    let world = World::with_sessions();
    let projects = world.dir.path().join("home").join("proyectos");
    for name in ["alfa", "beta"] {
        std::fs::create_dir_all(projects.join(name)).unwrap();
    }
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));

    // `n` no abre nada todavía: pregunta dónde, con la carpeta de siempre
    // por delante.
    press(&mut outer, "n");
    assert!(shows(&mut outer, "sesión nueva de Claude Code: ¿en qué carpeta?"));
    assert!(shows(&mut outer, "aquí"), "{}", outer.screen.text());
    // Una ruta escrita lista lo que hay en el disco, y tab entra en la
    // carpeta elegida.
    press(&mut outer, "~/pro");
    assert!(shows(&mut outer, "~/proyectos"), "{}", outer.screen.text());
    press(&mut outer, "\t");
    assert!(shows(&mut outer, "alfa"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "beta"), "{}", outer.screen.text());
    press(&mut outer, "be");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("alfa")), "{}", outer.screen.text());
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "beta · Claude Code"), "{}", outer.screen.text());

    // Esa carpeta ya tuvo una sesión: la próxima vez se ofrece sin escribir
    // nada, y con escribir un trozo de su nombre basta.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    // (En cuanto mando lee la conversación que el agente dejó en disco.)
    assert!(shows(&mut outer, "tarea de prueba"), "{}", outer.screen.text());
    press(&mut outer, "n");
    assert!(shows(&mut outer, "¿en qué carpeta?"), "{}", outer.screen.text());
    press(&mut outer, "bet");
    assert!(shows(&mut outer, "carpetas que casan"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "~/proyectos/beta"), "{}", outer.screen.text());
    // esc lo deja sin abrir nada.
    press(&mut outer, "\x1b");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("¿en qué carpeta?")));
    assert_eq!(world.panes.list().unwrap().len(), 1);
}

#[test]
fn a_new_version_is_announced_in_the_bar_as_soon_as_the_window_opens() {
    let mut world = World::with_sessions();
    // Las versiones salen de una carpeta, no de la red.
    let releases = world.dir.path().join("versiones");
    std::fs::create_dir_all(releases.join("latest")).unwrap();
    std::fs::write(releases.join("latest").join("VERSION"), "v999.0.0\n").unwrap();
    let url = format!("file://{}", releases.display());
    world.env.retain(|(name, _)| name != "MANDO_UPDATE_URL");
    world.env.push(("MANDO_UPDATE_URL".to_string(), url));

    // Sin haber preguntado, nada que anunciar.
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    assert!(!outer.screen.text().contains("mando update"), "{}", outer.screen.text());
    press(&mut outer, CTRL_SPACE);
    press(&mut outer, "q");
    assert!(outer.wait_for(SOON, |_| false) || outer.closed(), "la ventana no cerró");

    // Ya se sabe que hay una: la barra lo dice desde que abre.
    let out = world.mando(&["update", "--check"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("999.0.0"), "{out:?}");
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "↑ mando 999.0.0: mando update"), "{}", outer.screen.text());
}

#[test]
fn a_folder_opens_with_its_own_agent_and_the_rest_with_the_usual_one() {
    let world = World::with_sessions();
    let agy = world.dir.path().join("bin").join("agy");
    std::fs::write(&agy, AGENT).unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let projects = world.dir.path().join("home").join("proyectos");
    for name in ["alfa", "beta"] {
        std::fs::create_dir_all(projects.join(name)).unwrap();
    }
    let said = |args: &[&str]| {
        let out = world.mando(args);
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let beta = projects.join("beta").display().to_string();

    // Una carpeta con agente propio; el de siempre sigue siendo el otro.
    let (ok, text) = said(&["agent", "agy", "--dir", &beta]);
    assert!(ok && text.contains("lo nuevo se abre con Antigravity"), "{text}");
    let (_, text) = said(&["agent"]);
    assert!(text.contains("agente de siempre: Claude Code (claude)"), "{text}");
    assert!(text.contains("beta") && text.contains("Antigravity (agy)"), "{text}");
    let (ok, text) = said(&["agent", "nadie"]);
    assert!(!ok && text.contains("no conozco el agente `nadie`"), "{text}");

    // En el cuadro, el agente sigue a la carpeta elegida.
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    press(&mut outer, "n");
    assert!(shows(&mut outer, "sesión nueva de Claude Code: ¿en qué carpeta?"));
    press(&mut outer, "~/pro");
    assert!(shows(&mut outer, "~/proyectos"), "{}", outer.screen.text());
    press(&mut outer, "\t");
    assert!(shows(&mut outer, "alfa"), "{}", outer.screen.text());
    press(&mut outer, "be");
    assert!(
        shows(&mut outer, "sesión nueva de Antigravity: ¿en qué carpeta?"),
        "{}",
        outer.screen.text()
    );
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "beta · Antigravity"), "{}", outer.screen.text());

    // Se quita, y el de siempre también se cambia y se devuelve.
    let (_, text) = said(&["agent", "--unset", "--dir", &beta]);
    assert!(text.contains("sin agente propio, usa Claude Code"), "{text}");
    let (_, text) = said(&["agent", "agy"]);
    assert!(text.contains("agente de siempre: Antigravity"), "{text}");
    let (_, text) = said(&["agent"]);
    assert!(text.contains("agente de siempre: Antigravity (agy)"), "{text}");
    assert!(text.contains("ninguna carpeta tiene agente propio"), "{text}");
    let (_, text) = said(&["agent", "--unset"]);
    assert!(text.contains("agente de siempre: Claude Code (el de la configuración)"), "{text}");
}

#[test]
fn the_new_session_box_switches_to_another_installed_agent() {
    let world = World::with_sessions();
    // Otro agente instalado: basta con que su programa esté en el PATH.
    let agy = world.dir.path().join("bin").join("agy");
    std::fs::write(&agy, AGENT).unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    press(&mut outer, "n");
    assert!(shows(&mut outer, "sesión nueva de Claude Code: ¿en qué carpeta?"));
    assert!(shows(&mut outer, "ctrl+a agente"), "{}", outer.screen.text());

    // ctrl+a pasa al siguiente instalado y da la vuelta. Cuántos hay antes
    // de Antigravity depende de la máquina: se avanza hasta llegar.
    let title =
        |text: &str| text.lines().find(|l| l.contains("sesión nueva de")).map(str::to_string);
    let mut reached = false;
    for _ in 0..8 {
        let before = title(&outer.screen.text());
        press(&mut outer, "\x01");
        assert!(outer.wait_for(SOON, |s| title(&s.text()) != before), "{}", outer.screen.text());
        if outer.screen.text().contains("sesión nueva de Antigravity") {
            reached = true;
            break;
        }
    }
    assert!(reached, "{}", outer.screen.text());
    // Lo escrito sigue filtrando, y la sesión se abre con ese agente.
    press(&mut outer, "\r");
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    assert!(shows(&mut outer, "· Antigravity"), "{}", outer.screen.text());
}

/// Antes de empezar, un agente puede preguntar si se confía en la carpeta, y
/// entonces todavía no hay sesión: la tarea se tiene que ver igual.
#[test]
fn a_task_that_has_not_started_is_listed_and_can_be_entered() {
    let mut world = World::new();
    world.set("MANDO_TASK_GRACE_MS", "60000");
    let config =
        format!("roots = [{:?}]\nignore = []\n\n[terminal]\nhost = \"mando\"\n", world.dir.path());
    std::fs::write(world.dir.path().join("config/config.toml"), config).unwrap();
    let mut outer = world.window(130, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));
    let home = world.dir.path().join("home").display().to_string();
    // Delante hay otra, que es la que se sigue viendo.
    assert!(world.mando(&["new", "--agent", "claude", &home]).status.success());
    assert!(shows(&mut outer, "agente falso listo"), "{}", outer.screen.text());
    press(&mut outer, "la de antes\r");
    assert!(shows(&mut outer, "eco: la de antes"), "{}", outer.screen.text());
    let out = world.mando(&["lanzar", "--dir", &home, "--titulo", "con dudas", "algo"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(shows(&mut outer, "nº 1 · sin empezar"), "{}", outer.screen.text());
    assert!(outer.screen.text().contains("eco: la de antes"), "{}", outer.screen.text());
    // Se entra como a cualquier otra.
    press(&mut outer, ALT_1);
    let entered = outer.wait_for(SOON, |s| !s.text().contains("eco: la de antes"));
    assert!(entered, "{}", outer.screen.text());
}

#[test]
fn a_session_is_closed_with_one_key_and_asks_only_if_it_may_be_busy() {
    let world = World::with_sessions();
    let config = world.dir.path().join("config").join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[terminal]\nhost = \"mando\"\n");
    std::fs::write(&config, text).unwrap();
    let home = world.dir.path().join("home");
    let notes = home.join(".claude/sessions");
    let pids = || -> Vec<String> {
        let files = std::fs::read_dir(&notes).into_iter().flatten().flatten();
        let names = files.map(|f| f.file_name().to_string_lossy().replace(".json", ""));
        names.filter(|pid| std::path::Path::new("/proc").join(pid).exists()).collect()
    };
    let open = |outer: &mut Terminal| {
        assert!(
            world.mando(&["new", "--agent", "claude", home.to_str().unwrap()]).status.success()
        );
        assert!(shows(outer, "agente falso listo"), "{}", outer.screen.text());
        assert!(shows(outer, "home · esperándote"), "{}", outer.screen.text());
        assert_eq!(pids().len(), 1);
    };
    let gone = || {
        let end = std::time::Instant::now() + SOON;
        while std::time::Instant::now() < end {
            if pids().is_empty() && world.panes.list().unwrap().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    let busy = || {
        let note = notes.join(format!("{}.json", pids()[0]));
        let text = std::fs::read_to_string(&note).unwrap();
        std::fs::write(&note, text.replace("idle", "busy")).unwrap();
    };
    let mut outer = world.window(120, 30);
    assert!(shows(&mut outer, "Nada abierto en esta ventana"));

    // Quieta: se va de una vez, con su agente y su terminal.
    open(&mut outer);
    press(&mut outer, "\x1bx");
    assert!(gone(), "{}", outer.screen.text());
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());

    // Se cerró a propósito: no queda como algo que restaurar.
    std::thread::sleep(Duration::from_secs(3));
    assert!(world.mando(&["ls"]).status.success());
    let store = mando_core::store::Store::open(&world.dir.path().join("data/mando.db")).unwrap();
    assert!(store.restore_set().unwrap().is_empty());

    // Trabajando: pregunta, y otra tecla la deja como estaba.
    open(&mut outer);
    busy();
    press(&mut outer, "\x1bx");
    assert!(shows(&mut outer, "¿Cerrar «"), "{}", outer.screen.text());
    press(&mut outer, "n");
    assert!(outer.wait_for(SOON, |s| !s.text().contains("¿Cerrar «")));
    assert_eq!(pids().len(), 1);
    // Desde la barra, la que está bajo el cursor.
    press(&mut outer, F2);
    assert!(shows(&mut outer, "teclado en la barra"), "{}", outer.screen.text());
    press(&mut outer, "x");
    assert!(shows(&mut outer, "¿Cerrar «"), "{}", outer.screen.text());
    press(&mut outer, "s");
    assert!(gone(), "{}", outer.screen.text());

    // Desde una terminal: sin nadie a quien preguntar, no corta nada.
    assert!(shows(&mut outer, "Nada abierto en esta ventana"), "{}", outer.screen.text());
    open(&mut outer);
    busy();
    let id = format!("00000000-0000-4000-8000-{:0>12}", pids()[0]);
    let refused = world.mando(&["close", &id]);
    assert!(!refused.status.success() && pids().len() == 1);
    let done = world.mando(&["cerrar", &id, "--yes"]);
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    assert!(gone());
    assert!(store.restore_set().unwrap().is_empty());
}
