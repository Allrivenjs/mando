//! La shell desde la que se lanzan los agentes: la de la persona, para que
//! hereden el entorno de cuando los escribe a mano.

use crate::util::{base_name, program_name, ps_join, sh_join, sh_quote, which};

/// Cómo se le habla a cada shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// sh, bash, zsh, fish… También el bash de Git en Windows.
    Posix,
    PowerShell,
    Cmd,
}

pub fn kind_of(shell: &str) -> Kind {
    match program_name(base_name(shell)).to_ascii_lowercase().as_str() {
        "pwsh" | "powershell" => Kind::PowerShell,
        "cmd" => Kind::Cmd,
        _ => Kind::Posix,
    }
}

/// La shell que vale: la de la configuración; si no dice, `$SHELL`; y si
/// tampoco, la del sistema.
pub fn pick(configured: &str) -> String {
    let env = std::env::var("SHELL").ok();
    choose(configured, env.as_deref(), cfg!(windows), &|bin| which(bin).is_some())
}

/// En Windows `$SHELL` solo existe dentro de Git Bash y puede no ser una
/// ruta que Windows entienda: vale si lleva a un programa. Sin ella queda
/// PowerShell, la 7 si está instalada.
fn choose(
    configured: &str,
    env: Option<&str>,
    windows: bool,
    installed: &dyn Fn(&str) -> bool,
) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    match (windows, env.filter(|shell| !shell.is_empty())) {
        (false, Some(shell)) => shell.to_string(),
        (false, None) => "/bin/sh".into(),
        (true, Some(shell)) if installed(shell) => shell.to_string(),
        (true, _) if installed("pwsh") => "pwsh".into(),
        (true, _) => "powershell".into(),
    }
}

/// Una palabra para una línea de `cmd`. No tiene comillas de fiar: con
/// espacios va entre comillas dobles, y hasta ahí llega.
fn cmd_quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./\\=:+~,@".contains(c));
    if safe { word.to_string() } else { format!("\"{}\"", word.replace('"', "\"\"")) }
}

/// Corre `argv` dentro de esa shell, interactiva, y deja la shell al
/// terminar.
pub fn wrap(argv: &[String], shell: &str) -> Vec<String> {
    let own = shell.to_string();
    match kind_of(shell) {
        Kind::Posix => {
            let line = format!("{}; exec {} -i", sh_join(argv), sh_quote(shell));
            vec![own, "-ic".into(), line]
        }
        Kind::PowerShell => {
            vec![own, "-NoLogo".into(), "-NoExit".into(), "-Command".into(), ps_join(argv)]
        }
        Kind::Cmd => {
            let words: Vec<String> = argv.iter().map(|word| cmd_quote(word)).collect();
            vec![own, "/K".into(), words.join(" ")]
        }
    }
}

/// Esa shell sola, interactiva: lo que abre «terminal».
pub fn interactive(shell: &str) -> Vec<String> {
    match kind_of(shell) {
        Kind::PowerShell => vec![shell.to_string(), "-NoLogo".into()],
        Kind::Posix | Kind::Cmd => vec![shell.to_string()],
    }
}

/// Con qué se corre una línea suelta, sin terminal (los atajos propios):
/// `sh -c`, y en Windows PowerShell.
pub fn line_command(line: &str) -> Vec<String> {
    line_argv(line, cfg!(windows))
}

fn line_argv(line: &str, windows: bool) -> Vec<String> {
    let words: &[&str] = match windows {
        true => &["powershell", "-NoProfile", "-NonInteractive", "-Command", line],
        false => &["sh", "-c", line],
    };
    words.iter().map(|word| word.to_string()).collect()
}

/// Una palabra de esas líneas, entre las comillas de la shell que la corre.
pub fn line_quote(word: &str) -> String {
    if cfg!(windows) { crate::util::ps_quote(word) } else { sh_quote(word) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv() -> Vec<String> {
        ["claude", "--resume", "id con espacio", "it's"].map(String::from).to_vec()
    }

    #[test]
    fn a_shell_is_known_by_its_program() {
        assert_eq!(kind_of("/usr/bin/zsh"), Kind::Posix);
        assert_eq!(kind_of(r"C:\Program Files\Git\usr\bin\bash.exe"), Kind::Posix);
        assert_eq!(kind_of("pwsh"), Kind::PowerShell);
        assert_eq!(
            kind_of(r"C:\Windows\System32\WindowsPowerShell\v1.0\PowerShell.EXE"),
            Kind::PowerShell
        );
        assert_eq!(kind_of(r"C:\Windows\system32\cmd.exe"), Kind::Cmd);
    }

    #[test]
    fn a_posix_shell_runs_the_agent_and_stays() {
        assert_eq!(
            wrap(&argv(), "/usr/bin/zsh"),
            [
                "/usr/bin/zsh",
                "-ic",
                r"claude --resume 'id con espacio' 'it'\''s'; exec /usr/bin/zsh -i"
            ]
        );
        assert_eq!(interactive("/usr/bin/zsh"), ["/usr/bin/zsh"]);
    }

    #[test]
    fn powershell_runs_the_agent_and_stays() {
        assert_eq!(
            wrap(&argv(), "pwsh"),
            [
                "pwsh",
                "-NoLogo",
                "-NoExit",
                "-Command",
                "& claude --resume 'id con espacio' 'it''s'"
            ]
        );
        assert_eq!(interactive("powershell"), ["powershell", "-NoLogo"]);
    }

    #[test]
    fn cmd_runs_the_agent_and_stays() {
        assert_eq!(
            wrap(&argv(), "cmd.exe"),
            ["cmd.exe", "/K", "claude --resume \"id con espacio\" \"it's\""]
        );
    }

    #[test]
    fn a_loose_line_runs_in_the_shell_of_the_system() {
        assert_eq!(line_argv("code {cwd}", false), ["sh", "-c", "code {cwd}"]);
        assert_eq!(line_argv("code {cwd}", true)[3..], ["-Command", "code {cwd}"]);
    }

    #[test]
    fn the_shell_is_the_configured_one_then_the_one_of_the_system() {
        let none = |_: &str| false;
        let pwsh = |bin: &str| bin == "pwsh";
        assert_eq!(choose(" fish ", Some("/bin/zsh"), false, &none), "fish");
        assert_eq!(choose("", Some("/bin/zsh"), false, &none), "/bin/zsh");
        assert_eq!(choose("", None, false, &none), "/bin/sh");
        assert_eq!(choose("", Some(""), false, &none), "/bin/sh");
        // En Windows, PowerShell: la 7 si está.
        assert_eq!(choose("", None, true, &none), "powershell");
        assert_eq!(choose("", None, true, &pwsh), "pwsh");
        // `$SHELL` de Git Bash vale si Windows la encuentra.
        let bash = |bin: &str| bin == r"C:\Git\usr\bin\bash.exe";
        assert_eq!(
            choose("", Some(r"C:\Git\usr\bin\bash.exe"), true, &bash),
            r"C:\Git\usr\bin\bash.exe"
        );
        assert_eq!(choose("", Some("/usr/bin/bash"), true, &pwsh), "pwsh");
        assert_eq!(choose("cmd", Some("/usr/bin/bash"), true, &pwsh), "cmd");
    }
}
