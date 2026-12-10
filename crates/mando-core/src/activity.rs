//! Qué está usando un agente ahora: las herramientas que pidió y todavía no
//! le respondieron, y los programas de terminal que usó hace poco.
//!
//! Cada adaptador lo saca del final del transcrito de su agente. Aquí vive
//! lo común: el modelo y cómo se abrevia un comando de terminal hasta el
//! programa que importa (`cd x && npx vercel deploy --prod` → `vercel deploy`).

use serde::{Deserialize, Serialize};

/// Cuántos programas recientes se recuerdan por sesión.
pub const RECENT_MAX: usize = 6;
/// Palabras que acompañan al programa en la etiqueta: `gcloud run deploy`.
const LABEL_EXTRA_WORDS: usize = 2;
/// Una palabra más larga que esto no es un subcomando.
const LABEL_WORD_MAX: usize = 32;
/// Hasta dónde se sigue un `bash -c "…"` dentro de otro.
const SHELL_DEPTH: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    /// Un comando de terminal; `what` es el comando abreviado.
    Shell,
    Read,
    Edit,
    Write,
    Search,
    Web,
    /// Una herramienta de un servidor MCP; `what` es `servidor · herramienta`.
    Mcp,
    /// Otro agente al que le delegó algo.
    Agent,
    /// Una pregunta a la persona.
    Ask,
    /// Cualquier otra; `what` es su nombre.
    Other,
}

/// Una llamada a herramienta que el agente pidió.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub kind: ToolKind,
    /// Sobre qué: el comando abreviado, el archivo, la herramienta MCP…
    pub what: String,
    /// Cómo la explicó el propio agente, si lo hizo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Cuándo la pidió, en milisegundos desde epoch; 0 si no se sabe.
    pub since: i64,
}

impl ToolCall {
    pub fn new(kind: ToolKind, what: impl Into<String>, since: i64) -> ToolCall {
        ToolCall { kind, what: what.into(), note: None, since }
    }

    /// Una llamada a la terminal con ese comando.
    pub fn shell(command: &str, since: i64) -> ToolCall {
        ToolCall::new(ToolKind::Shell, shell_label(command), since)
    }

    /// Una herramienta MCP a partir de su nombre `mcp__servidor__herramienta`.
    pub fn mcp(name: &str, since: i64) -> Option<ToolCall> {
        let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
        Some(ToolCall::new(ToolKind::Mcp, format!("{server} · {tool}"), since))
    }

    /// Con qué nombre cuenta entre lo usado hace poco: el programa de un
    /// comando o el servidor MCP. Las demás herramientas no cuentan, ni los
    /// programas que solo leen o mueven archivos.
    pub fn family(&self) -> Option<String> {
        match self.kind {
            ToolKind::Shell => {
                let program = self.what.split(' ').next().filter(|p| !p.is_empty())?;
                (!PLUMBING.contains(&program)).then(|| program.to_string())
            }
            ToolKind::Mcp => self.what.split(" · ").next().map(|server| format!("mcp {server}")),
            _ => None,
        }
    }
}

/// La llamada en curso que más dice de entre varias: un comando de terminal
/// si lo hay (es lo que tarda y lo que toca cosas fuera), si no la más antigua.
pub fn main_call(running: &[ToolCall]) -> Option<&ToolCall> {
    running.iter().find(|c| c.kind == ToolKind::Shell).or_else(|| running.first())
}

/// Otro agente que el de la sesión lanzó para delegarle algo y que sigue
/// trabajando.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgent {
    pub id: String,
    /// Su tipo o papel: `Explore`, `coder`, `explorer`…
    pub role: String,
    /// Qué le encargaron, en pocas palabras, o el nombre que le dio el agente.
    pub title: String,
    /// 1 si lo lanzó la sesión; 2 si lo lanzó otro subagente; etcétera.
    pub depth: u32,
    /// Última vez que escribió, en milisegundos desde epoch.
    pub last_active: i64,
    /// Lo que está usando él.
    pub running: Vec<ToolCall>,
}

/// Lo que un agente está usando en una sesión.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// Llamadas pedidas que aún no tienen respuesta, de la más antigua a la
    /// más nueva.
    pub running: Vec<ToolCall>,
    /// Programas y servidores usados hace poco, del más reciente al más
    /// antiguo y sin repetir.
    pub recent: Vec<String>,
    /// Subagentes en marcha, del que empezó antes al que empezó después.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<SubAgent>,
}

impl Activity {
    pub fn is_empty(&self) -> bool {
        self.running.is_empty() && self.recent.is_empty() && self.agents.is_empty()
    }

    /// La llamada en curso que más dice; ver [`main_call`].
    pub fn main(&self) -> Option<&ToolCall> {
        main_call(&self.running)
    }
}

/// Arma la actividad a medida que se lee un transcrito de arriba abajo.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Llamadas abiertas con el id que las cierra. Varias pueden compartir
    /// id cuando el agente pide varias herramientas en una sola llamada.
    open: Vec<(String, ToolCall)>,
    recent: Vec<String>,
}

impl Tracker {
    pub fn start(&mut self, id: &str, call: ToolCall) {
        if let Some(family) = call.family() {
            self.recent.retain(|known| known != &family);
            self.recent.push(family);
        }
        self.open.push((id.to_string(), call));
    }

    /// Llegó la respuesta de esa llamada.
    pub fn finish(&mut self, id: &str) {
        self.open.retain(|(open, _)| open != id);
    }

    /// Esa llamada sigue sin respuesta.
    pub fn is_open(&self, id: &str) -> bool {
        self.open.iter().any(|(open, _)| open == id)
    }

    /// Empezó o terminó un turno: lo que quedara abierto ya no corre.
    pub fn turn_boundary(&mut self) {
        self.open.clear();
    }

    pub fn into_activity(self) -> Activity {
        Activity {
            running: self.open.into_iter().map(|(_, call)| call).collect(),
            recent: self.recent.into_iter().rev().take(RECENT_MAX).collect(),
            agents: Vec::new(),
        }
    }
}

// ---- comandos de terminal ---------------------------------------------------

/// Órdenes que preparan el terreno y no dicen qué se está usando.
const NOISE: &[&str] = &[
    "cd", "pushd", "popd", "export", "unset", "set", "source", ".", "echo", "printf", "true",
    "false", ":", "sleep", "wait", "test", "[", "[[", "umask", "ulimit", "read", "local",
    "declare", "typeset", "alias", "shopt", "trap", "return", "exit",
];

/// Palabras de la shell que no corren nada: la cabecera de un bucle, el
/// cierre de un bloque. Nunca nombran lo que se está usando.
const SYNTAX: &[&str] =
    &["for", "case", "select", "done", "fi", "esac", "}", ")", "break", "continue", "function"];

/// Palabras de la shell tras las que viene la orden de verdad.
const KEYWORDS: &[&str] = &["if", "then", "else", "elif", "do", "while", "until", "!", "{", "("];

/// Órdenes que lanzan a otra: lo que se usa es lo que viene después.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "time", "nohup", "exec", "command", "builtin", "nice", "ionice",
    "setsid", "stdbuf", "unbuffer", "timeout", "xargs", "watch",
];

/// Opciones de esas órdenes que llevan un valor aparte.
const WRAPPER_VALUE_FLAGS: &[&str] = &[
    "-u", "-g", "-C", "-D", "-h", "-p", "-U", "-n", "-I", "-P", "-L", "-s", "-k", "-c", "-i", "-o",
    "-e",
];

/// Lanzadores de paquetes: `npx vercel` es `vercel`.
const RUNNERS: &[&str] = &["npx", "pnpx", "bunx", "uvx", "pipx"];

/// Gestores con un subcomando que lanza un paquete: `pnpm dlx vercel`.
const MANAGERS: &[&str] = &["npm", "pnpm", "yarn", "bun"];
const MANAGER_RUN: &[&str] = &["exec", "dlx", "x"];

const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "fish"];

/// Opciones generales que van antes del subcomando y llevan un valor.
const GLOBAL_VALUE_FLAGS: &[(&str, &[&str])] = &[
    ("git", &["-C", "-c", "--git-dir", "--work-tree"]),
    ("kubectl", &["-n", "--namespace", "--context", "--kubeconfig"]),
    ("docker", &["--context", "-H", "--host"]),
    ("gcloud", &["--project", "--account", "--configuration"]),
    ("aws", &["--profile", "--region"]),
    ("pnpm", &["--filter", "-F", "-C", "--dir"]),
    ("npm", &["--prefix", "-w", "--workspace"]),
    ("cargo", &["-C", "--manifest-path"]),
    ("make", &["-C", "-f"]),
];

/// Programas que solo leen, buscan o mueven archivos. Se muestran mientras
/// corren, pero no se cuentan entre lo usado hace poco.
const PLUMBING: &[&str] = &[
    "ls", "cat", "sed", "awk", "grep", "rg", "head", "tail", "find", "fd", "wc", "sort", "uniq",
    "cut", "tr", "tee", "jq", "nl", "diff", "cmp", "stat", "file", "mkdir", "rm", "cp", "mv",
    "touch", "chmod", "chown", "ln", "pwd", "which", "date", "basename", "dirname", "realpath",
    "tree", "du", "df", "xxd", "column", "env", "printenv", "kill", "pgrep", "ps", "terminal",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    /// Sin comillas con espacios ni expansiones: puede ser un subcomando.
    plain: bool,
}

/// Parte un comando en órdenes simples (lo que separan `;`, `&&`, `|`…) y
/// cada una en palabras. No es una shell: basta para dar con el programa.
fn simple_commands(command: &str) -> Vec<Vec<Word>> {
    let mut commands: Vec<Vec<Word>> = vec![Vec::new()];
    let mut text = String::new();
    let mut plain = true;
    let mut started = false;
    let mut skip_next = false;
    let mut chars = command.chars().peekable();

    fn flush(
        commands: &mut [Vec<Word>],
        text: &mut String,
        plain: &mut bool,
        started: &mut bool,
        skip_next: &mut bool,
    ) {
        if *started {
            let word = Word { text: std::mem::take(text), plain: *plain };
            if *skip_next {
                *skip_next = false;
            } else if let Some(current) = commands.last_mut() {
                current.push(word);
            }
        }
        *plain = true;
        *started = false;
    }

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => flush(&mut commands, &mut text, &mut plain, &mut started, &mut skip_next),
            '\n' | ';' | '|' | '&' => {
                flush(&mut commands, &mut text, &mut plain, &mut started, &mut skip_next);
                skip_next = false;
                commands.push(Vec::new());
            }
            '#' if !started => {
                // Comentario hasta el fin de la línea.
                while chars.peek().is_some_and(|n| *n != '\n') {
                    chars.next();
                }
            }
            '<' if chars.peek() == Some(&'<') => {
                // Documento incrustado: lo que sigue es texto, no órdenes.
                flush(&mut commands, &mut text, &mut plain, &mut started, &mut skip_next);
                break;
            }
            '>' | '<' => {
                // Redirección: ni el descriptor ni el destino son palabras.
                if started && text.chars().all(|d| d.is_ascii_digit()) {
                    text.clear();
                    started = false;
                }
                flush(&mut commands, &mut text, &mut plain, &mut started, &mut skip_next);
                while chars.peek().is_some_and(|n| matches!(n, '>' | '&' | '|')) {
                    chars.next();
                }
                skip_next = true;
            }
            '\'' => {
                started = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    plain &= !q.is_whitespace();
                    text.push(q);
                }
            }
            '"' => {
                started = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => text.extend(chars.next()),
                        '$' | '`' => {
                            plain = false;
                            text.push(q);
                        }
                        _ => {
                            plain &= !q.is_whitespace();
                            text.push(q);
                        }
                    }
                }
            }
            '\\' => {
                // Una barra al final de la línea la continúa.
                match chars.next() {
                    Some('\n') | None => {}
                    Some(escaped) => {
                        started = true;
                        text.push(escaped);
                    }
                }
            }
            '$' | '`' => {
                started = true;
                plain = false;
                text.push(c);
                // `$( … )` y `` ` … ` `` se toman enteros, con sus espacios.
                let close = match (c, chars.peek()) {
                    ('$', Some('(')) => Some(')'),
                    ('`', _) => Some('`'),
                    _ => None,
                };
                if let Some(close) = close {
                    let mut depth = 0usize;
                    for inner in chars.by_ref() {
                        text.push(inner);
                        match inner {
                            '(' if close == ')' => depth += 1,
                            ')' if close == ')' => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    break;
                                }
                            }
                            '`' if close == '`' => break,
                            _ => {}
                        }
                    }
                }
            }
            _ => {
                started = true;
                text.push(c);
            }
        }
    }
    flush(&mut commands, &mut text, &mut plain, &mut started, &mut skip_next);
    commands.retain(|words| !words.is_empty());
    commands
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Nombre de un paquete sin su versión: `vercel@latest` → `vercel`. Los que
/// llevan organización la conservan (`@angular/cli`): sin ella no dicen nada.
fn package_name(word: &str) -> &str {
    let name = if word.starts_with('@') { word } else { base_name(word) };
    match name.rfind('@') {
        Some(at) if at > 0 => &name[..at],
        _ => name,
    }
}

/// Salta las opciones que hay en `words[from..]` y devuelve dónde sigue.
fn skip_flags(words: &[Word], mut from: usize, with_value: &[&str]) -> usize {
    while let Some(word) = words.get(from) {
        if word.text == "--" {
            return from + 1;
        }
        if !word.text.starts_with('-') {
            break;
        }
        from += if with_value.contains(&word.text.as_str()) { 2 } else { 1 };
    }
    from
}

/// El programa de una orden simple y dónde empiezan sus argumentos.
/// `None` si la orden no corre nada (solo asigna variables).
fn program(words: &[Word]) -> Option<(String, usize)> {
    let mut at = 0;
    loop {
        let word = words.get(at)?;
        let name = base_name(&word.text);
        if SYNTAX.contains(&name) {
            return None;
        }
        if is_assignment(&word.text) || KEYWORDS.contains(&name) {
            at += 1;
        } else if WRAPPERS.contains(&name) {
            at = skip_flags(words, at + 1, WRAPPER_VALUE_FLAGS);
            // `env A=1 B=2 orden`, `timeout 60 orden`.
            while words.get(at).is_some_and(|w| {
                is_assignment(&w.text) || w.text.chars().next().is_some_and(|c| c.is_ascii_digit())
            }) {
                at += 1;
            }
        } else if RUNNERS.contains(&name) {
            let next = skip_flags(words, at + 1, &["-p", "--package", "--from", "--with"]);
            return match words.get(next) {
                Some(package) => Some((package_name(&package.text).to_string(), next + 1)),
                None => Some((name.to_string(), next)),
            };
        } else if MANAGERS.contains(&name)
            && words.get(at + 1).is_some_and(|w| MANAGER_RUN.contains(&w.text.as_str()))
        {
            let next = skip_flags(words, at + 2, &[]);
            return match words.get(next) {
                Some(package) => Some((package_name(&package.text).to_string(), next + 1)),
                None => Some((name.to_string(), next)),
            };
        } else {
            return Some((name.to_string(), at + 1));
        }
    }
}

/// `programa subcomando…` de una orden simple, sin opciones ni valores.
fn label_of(name: &str, args: &[Word]) -> String {
    let with_value = GLOBAL_VALUE_FLAGS
        .iter()
        .find(|(program, _)| *program == name)
        .map(|(_, flags)| *flags)
        .unwrap_or(&[]);
    let mut label = name.to_string();
    let mut taken = 0;
    let mut at = 0;
    while taken < LABEL_EXTRA_WORDS {
        let Some(word) = args.get(at) else { break };
        // Las opciones generales van antes del subcomando: se saltan.
        if taken == 0 && with_value.contains(&word.text.as_str()) {
            at += 2;
            continue;
        }
        let text = word.text.as_str();
        // Una ruta solo dice algo como primer argumento (el guion que se
        // corre); más allá es un dato, no un subcomando.
        let subcommand = word.plain
            && !text.starts_with('-')
            && !text.contains('=')
            && !text.contains("://")
            && !(taken > 0 && text.contains('/'))
            && text.chars().any(char::is_alphanumeric)
            && text.chars().count() <= LABEL_WORD_MAX;
        if !subcommand {
            break;
        }
        label.push(' ');
        label.push_str(base_name(text));
        taken += 1;
        at += 1;
    }
    label
}

/// Si la orden define una función de shell (`g() { gcloud "$@"; }`,
/// `function g { … }`), su nombre y las palabras con que empieza su cuerpo.
fn function_definition(words: &[Word]) -> Option<(String, &[Word])> {
    let first = words.first()?;
    let (name, mut body) = if first.text == "function" {
        (words.get(1)?.text.trim_end_matches("()").to_string(), &words[2..])
    } else if let Some((name, _)) = first.text.split_once("()") {
        (name.to_string(), &words[1..])
    } else if words.get(1).is_some_and(|w| w.text.starts_with("()")) {
        (first.text.clone(), &words[2..])
    } else {
        return None;
    };
    while body.first().is_some_and(|w| matches!(w.text.as_str(), "{" | "()" | "(){")) {
        body = &body[1..];
    }
    (!name.is_empty()).then_some((name, body))
}

/// Lo que envuelve una función de la shell: el programa y los argumentos
/// que ya le pone.
type Wrapped = (String, Vec<Word>);

fn shell_label_at(command: &str, depth: usize) -> Option<String> {
    let commands = simple_commands(command);
    // Funciones definidas en el propio comando: llamarlas es correr lo que
    // envuelven (`g sql instances` es `gcloud sql instances`).
    let mut functions: Vec<(String, Option<Wrapped>)> = Vec::new();
    let mut programs: Vec<(String, Vec<Word>)> = Vec::new();
    // Lo que una función envuelve: lo primero que corre en su cuerpo.
    let wrapped = |body: &[Word]| {
        let (name, at) = program(body).filter(|(name, _)| !NOISE.contains(&name.as_str()))?;
        let passed = |w: &&Word| !matches!(w.text.as_str(), "$@" | "$*" | "}");
        let args: Vec<Word> = body[at.min(body.len())..].iter().filter(passed).cloned().collect();
        Some((name, args))
    };
    // La función cuyo cuerpo se está leyendo, si sigue en otras líneas.
    let mut open: Option<usize> = None;
    for words in &commands {
        let closes = words.iter().any(|w| w.text == "}");
        if let Some(index) = open {
            if let Some(function) = functions.get_mut(index)
                && function.1.is_none()
            {
                function.1 = wrapped(words);
            }
            if closes {
                open = None;
            }
            continue;
        }
        if let Some((function, body)) = function_definition(words) {
            functions.push((function, wrapped(body)));
            if !closes {
                open = Some(functions.len() - 1);
            }
            continue;
        }
        let Some((name, at)) = program(words) else { continue };
        let args = &words[at.min(words.len())..];
        match functions.iter().find(|(function, _)| *function == name) {
            Some((_, Some((wrapped, before)))) => {
                programs.push((wrapped.clone(), before.iter().chain(args).cloned().collect()));
            }
            // Una función propia de la que no se sabe qué envuelve: su
            // nombre no le dice nada a nadie.
            Some((_, None)) => {}
            None => programs.push((name, args.to_vec())),
        }
    }
    let (name, args) =
        programs.iter().find(|(name, _)| !NOISE.contains(&name.as_str())).or(programs.first())?;
    // `bash -lc "…"`: lo que importa es lo que corre dentro.
    if depth < SHELL_DEPTH
        && SHELLS.contains(&name.as_str())
        && let Some(flag) = args.iter().position(|w| {
            w.text.starts_with('-') && !w.text.starts_with("--") && w.text.contains('c')
        })
        && let Some(script) = args.get(flag + 1)
        && let Some(inner) = shell_label_at(&script.text, depth + 1)
    {
        return Some(inner);
    }
    Some(label_of(name, args))
}

/// Abrevia un comando de terminal al programa que corre y su subcomando:
/// `cd api && GOOGLE_PROJECT=x gcloud run deploy api --region us` →
/// `gcloud run deploy`. Deja fuera opciones y valores, que pueden traer
/// secretos. Si no se entiende, `terminal`.
pub fn shell_label(command: &str) -> String {
    shell_label_at(command, 0).unwrap_or_else(|| "terminal".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_named_by_the_program_that_matters() {
        let cases = [
            ("vercel deploy --prod", "vercel deploy"),
            ("cd apps/web && npx vercel@latest deploy --prod --token abc", "vercel deploy"),
            ("GOOGLE_PROJECT=x gcloud run deploy api --region us-central1", "gcloud run deploy"),
            ("gcloud --project mi-proyecto run deploy api", "gcloud run deploy"),
            ("gh pr list --json number | jq '.[].number'", "gh pr list"),
            ("git -C ../api_siath branch -r; git status", "git branch"),
            ("sudo -E docker compose up -d", "docker compose up"),
            ("timeout 60 kubectl -n prod get pods", "kubectl get pods"),
            ("pnpm dlx @angular/cli@19 new tienda", "@angular/cli new tienda"),
            ("cargo test --workspace 2>&1 | tail -5", "cargo test"),
            ("export A=1; source .env; echo hola", "export"),
            (
                "f=$(ls -t *.json | head -1); echo \"$f\"; python3 scripts/leer.py \"$f\"",
                "python3 leer.py",
            ),
            ("for f in *.json; do jq . \"$f\"; done", "jq"),
            ("bash -lc 'cd /repo && terraform apply -auto-approve'", "terraform apply"),
            ("curl -s https://api.example.com/v1?token=secreto", "curl"),
            ("psql \"postgres://usuario:clave@host/db\" -c 'select 1'", "psql"),
            ("cat > nota.txt <<'EOF'\nvercel deploy\nEOF", "cat"),
            ("npm run build > /tmp/salida.log 2>&1", "npm run build"),
            ("# despliega\n./scripts/deploy.sh staging", "deploy.sh staging"),
            ("ssh prod 'systemctl status api'", "ssh prod"),
            ("gh api repos/acme/web/pulls", "gh api"),
            ("G(){ gcloud \"$@\"; }; G sql instances list", "gcloud sql instances"),
            ("P() { docker exec db psql -U app \"$@\"; }\nP -c 'select 1'", "docker exec db"),
            ("function nap { python3 -c 'import time'; echo ya; }; nap; vercel logs", "python3"),
            ("for i in 1 2; do curl -s x || break; done", "curl"),
            // La cabecera de un bucle no es lo que corre.
            ("for f in a b; do echo $f; done", "echo"),
            ("for f in *.rs; do rustfmt \"$f\"; done", "rustfmt"),
            // Una función con el cuerpo en otras líneas es lo que envuelve…
            ("K() {\n  kitty @ --to unix:/x \"$@\"\n}\nK ls", "kitty"),
            // …y si no se sabe qué envuelve, su nombre no se muestra.
            ("m() {\n  local x=1\n}\nm ls; cargo test", "cargo test"),
            ("m() { :; }; m ls", "terminal"),
            ("find . -name '*.rs'", "find"),
            ("git add src/main.rs", "git add"),
            ("", "terminal"),
            ("A=1", "terminal"),
        ];
        for (command, expected) in cases {
            assert_eq!(shell_label(command), expected, "{command:?}");
        }
    }

    #[test]
    fn secrets_in_options_and_values_stay_out_of_the_label() {
        for command in [
            "vercel deploy --token s3cr3to",
            "TOKEN=s3cr3to vercel deploy",
            "vercel deploy \"nota con s3cr3to dentro\"",
            "vercel deploy $(cat s3cr3to)",
            "vercel deploy https://usuario:s3cr3to@host/",
        ] {
            assert_eq!(shell_label(command), "vercel deploy", "{command:?}");
        }
    }

    fn call(kind: ToolKind, what: &str) -> ToolCall {
        ToolCall::new(kind, what, 0)
    }

    #[test]
    fn the_tracker_keeps_what_has_no_answer_yet() {
        let mut tracker = Tracker::default();
        tracker.start("a", ToolCall::shell("gcloud run deploy api", 1));
        tracker.start("b", call(ToolKind::Read, "main.rs"));
        tracker.start("c", ToolCall::shell("gh pr list", 3));
        tracker.finish("a");
        tracker.finish("c");
        tracker.start("d", ToolCall::shell("vercel deploy --prod", 4));
        let activity = tracker.into_activity();
        let running: Vec<&str> = activity.running.iter().map(|c| c.what.as_str()).collect();
        assert_eq!(running, ["main.rs", "vercel deploy"]);
        // Aunque la lectura sea más antigua, se destaca el comando.
        assert_eq!(activity.main().map(|c| c.what.as_str()), Some("vercel deploy"));
        assert_eq!(activity.recent, ["vercel", "gh", "gcloud"]);
    }

    #[test]
    fn a_new_turn_drops_what_was_left_open() {
        let mut tracker = Tracker::default();
        tracker.start("a", ToolCall::shell("vercel deploy", 1));
        tracker.turn_boundary();
        let activity = tracker.into_activity();
        assert!(activity.running.is_empty());
        assert_eq!(activity.recent, ["vercel"]);
    }

    #[test]
    fn recent_tools_skip_plumbing_and_do_not_repeat() {
        let mut tracker = Tracker::default();
        for (id, command) in
            [("1", "ls -la"), ("2", "gh pr view"), ("3", "sed -n 1,5p x"), ("4", "gh pr list")]
        {
            tracker.start(id, ToolCall::shell(command, 0));
            tracker.finish(id);
        }
        if let Some(mcp) = ToolCall::mcp("mcp__hub-ti__crear_tarea", 0) {
            tracker.start("5", mcp);
        }
        let activity = tracker.into_activity();
        assert_eq!(activity.recent, ["mcp hub-ti", "gh"]);
        assert_eq!(activity.running[0].what, "hub-ti · crear_tarea");
    }

    #[test]
    fn only_well_formed_mcp_names_are_mcp_calls() {
        assert!(ToolCall::mcp("mcp__cortex__search_knowledge", 0).is_some());
        assert!(ToolCall::mcp("mcp__suelto", 0).is_none());
        assert!(ToolCall::mcp("Bash", 0).is_none());
    }
}
