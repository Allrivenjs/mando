use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use std::path::{Path, PathBuf};

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Marca de tiempo ISO 8601 / RFC 3339 a milisegundos desde epoch.
pub fn parse_ts(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis())
}

/// Día y hora locales, `DD/MM HH:MM`.
pub fn local_minute(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%d/%m %H:%M").to_string())
        .unwrap_or_default()
}

/// Día en hora local, `AAAA-MM-DD`.
pub fn local_day(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// El día local de hace `days_back` días (0 = hoy).
pub fn day_back(days_back: i64) -> String {
    (Local::now() - Duration::days(days_back)).format("%Y-%m-%d").to_string()
}

/// "ahora", "5m", "3h", "2d", "3sem" o la fecha si es más viejo.
pub fn rel_time(ms: i64, now: i64) -> String {
    let secs = (now - ms).max(0) / 1000;
    match secs {
        0..=59 => "ahora".into(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        86_400..=1_209_599 => format!("{}d", secs / 86_400),
        1_209_600..=5_183_999 => format!("{}sem", secs / 604_800),
        _ => local_day(ms),
    }
}

/// Como [`rel_time`], pero siempre corto: lo viejo va en meses o años en
/// vez de una fecha, para que quepa en una columna angosta.
pub fn rel_short(ms: i64, now: i64) -> String {
    let days = (now - ms).max(0) / 86_400_000;
    match days {
        0..=59 => rel_time(ms, now),
        60..=729 => format!("{}mes", days / 30),
        _ => format!("{}a", days / 365),
    }
}

pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.1}M", n as f64 / 1e6),
        _ => format!("{:.2}G", n as f64 / 1e9),
    }
}

/// Memoria en corto, para columnas: `391M`, `1.3G`.
pub fn fmt_mem(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb < 999.5 { format!("{mb:.0}M") } else { format!("{:.1}G", mb / 1024.0) }
}

/// Espacio en disco, para leerlo: `812 B`, `40 KB`, `391 MB`, `1.3 GB`.
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 | 1 => format!("{value:.0} {}", UNITS[unit]),
        _ => format!("{value:.1} {}", UNITS[unit]),
    }
}

pub fn fmt_cost(cost: Option<f64>) -> String {
    match cost {
        Some(c) if c >= 100.0 => format!("${c:.0}"),
        Some(c) => format!("${c:.2}"),
        None => "—".into(),
    }
}

/// Costo con un `+` cuando se sabe que el valor real es mayor.
pub fn fmt_cost_marked(cost: Option<f64>, partial: bool) -> String {
    match (cost, partial) {
        (Some(_), true) => format!("{}+", fmt_cost(cost)),
        _ => fmt_cost(cost),
    }
}

/// Colapsa saltos de línea y espacios repetidos.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Corta por caracteres (no bytes) y marca el corte con "…".
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// La carpeta de la persona: `$HOME`, o en Windows su perfil.
pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `$XDG_CONFIG_HOME`, o `~/.config`.
pub fn xdg_config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        home()
    } else if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

pub fn tildify(p: &Path) -> String {
    match p.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Comilla simple segura para `sh -c`.
pub fn sh_quote(s: &str) -> String {
    let safe =
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c));
    if safe { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

pub fn sh_join(argv: &[String]) -> String {
    argv.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ")
}

/// Comilla simple segura para una línea de PowerShell. Una coma suelta
/// haría una lista, y `$`, `;`, `(` o un espacio otra cosa: todo eso va
/// entre comillas.
pub fn ps_quote(s: &str) -> String {
    let safe =
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./\\=:+~".contains(c));
    if safe { s.to_string() } else { format!("'{}'", s.replace('\'', "''")) }
}

/// Una línea de PowerShell que corre `argv`: con `&`, que vale tanto para
/// un nombre suelto como para una ruta entre comillas.
pub fn ps_join(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().map(|a| ps_quote(a)).collect();
    format!("& {}", words.join(" "))
}

/// Las extensiones con las que Windows ejecuta un programa.
const PROGRAM_EXTENSIONS: [&str; 5] = [".exe", ".cmd", ".bat", ".com", ".ps1"];

/// El nombre de un programa sin la extensión con la que Windows lo ejecuta:
/// `claude.exe` y `claude.cmd` son `claude`.
pub fn program_name(file: &str) -> &str {
    for ext in PROGRAM_EXTENSIONS {
        let at = file.len().saturating_sub(ext.len());
        if at > 0 && file.is_char_boundary(at) && file[at..].eq_ignore_ascii_case(ext) {
            return &file[..at];
        }
    }
    file
}

/// El último tramo de una ruta, la separe `/` o `\`: el comando de un
/// proceso de Windows se reconoce igual desde cualquier sistema.
pub fn base_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Busca un ejecutable en `PATH`. En Windows prueba las extensiones de
/// `PATHEXT`: `claude` es `claude.exe` o `claude.cmd`.
pub fn which(bin: &str) -> Option<PathBuf> {
    let extensions = executable_extensions();
    if bin.contains(std::path::is_separator) {
        return candidates(Path::new(bin), &extensions).into_iter().find(|p| is_executable(p));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| candidates(&dir.join(bin), &extensions))
        .find(|p| is_executable(p))
}

/// Con qué extensiones se busca un programa: en Windows las de `PATHEXT`;
/// en el resto, ninguna.
fn executable_extensions() -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let listed = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    extensions_in(&listed)
}

fn extensions_in(listed: &str) -> Vec<String> {
    listed
        .split(';')
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect()
}

/// Los archivos que pueden ser ese programa: tal cual si no hay extensiones
/// que probar o ya trae una de ellas, y si no, con cada una.
fn candidates(base: &Path, extensions: &[String]) -> Vec<PathBuf> {
    let has_one = base
        .extension()
        .is_some_and(|own| extensions.iter().any(|ext| own.eq_ignore_ascii_case(ext.as_str())));
    if extensions.is_empty() || has_one {
        return vec![base.to_path_buf()];
    }
    extensions
        .iter()
        .map(|ext| {
            let mut name = base.as_os_str().to_owned();
            name.push(".");
            name.push(ext);
            PathBuf::from(name)
        })
        .collect()
}

/// La ruta como la escribiría una persona. En Windows, resolver una ruta
/// le antepone `\\?\`, que casi ningún programa espera recibir: se le quita
/// cuando lo que sigue es una unidad (`C:\…`). En el resto no cambia nada.
pub fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(plain_text) {
        Some(short) => PathBuf::from(short),
        None => path,
    }
}

fn plain_text(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    let mut letters = rest.chars();
    let drive = letters.next()?.is_ascii_alphabetic() && letters.next()? == ':';
    drive.then_some(rest)
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Fuera de Unix no hay permiso de ejecución: vale que el archivo exista.
#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// Prepara `cmd` para que lo que lance no dependa de la consola de quien lo
/// lanza: en Windows nace sin ventana y en su propio grupo, y así cerrar esa
/// consola o un ctrl+c en ella no lo alcanzan. Tampoco se lleva la entrada
/// ni la salida de este proceso.
#[cfg(windows)]
pub fn detached(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    // mando ya lo hizo al arrancar con todo lo heredado; esto es por quien
    // use la biblioteca sin pasar por ahí (las pruebas).
    inherited::keep_streams();
}

/// Windows le entrega a un proceso nuevo todo lo que su padre tenga abierto y
/// marcado como heredable, se lo haya pedido o no. Así le llegan a mando la
/// entrada y la salida con que nació, y también lo que quien lo lanzó tuviera
/// abierto para otra cosa: la tubería por la que un guion lee a ese
/// lanzador, por ejemplo. Si mando lo pasara a su vez, un guardián o el
/// vigilante lo tendrían abierto mientras vivan, y quien espera el final de
/// esa tubería no lo vería nunca.
///
/// Por eso mando, al arrancar, le quita la marca a todo lo que heredó. Lo que
/// después lance recibiendo su salida a propósito la sigue recibiendo: para
/// eso se le pasa una copia. En Unix no hace falta: ahí lo heredado se cierra
/// solo al lanzar otro programa.
pub fn keep_what_was_inherited() {
    #[cfg(windows)]
    inherited::keep_all();
}

#[cfg(windows)]
mod inherited {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;

    /// Hasta qué manejador se mira. Windows los numera de cuatro en cuatro
    /// y reutiliza los números bajos, y lo heredado conserva el número que
    /// tenía en quien lanzó a mando: aquí caben más de dieciséis mil.
    const LAST: usize = 0x1_0000;

    /// Le quita la marca de heredable a un manejador, si existe y la tiene.
    fn keep(handle: *mut c_void) {
        if handle.is_null() {
            return;
        }
        let mut flags = 0u32;
        // SAFETY: las dos llamadas solo consultan y cambian una marca en la
        // tabla de manejadores de este proceso; con un número que no es de
        // ningún manejador abierto fallan sin más. No tocan lo que haya al
        // otro lado, así que no esperan a nadie.
        unsafe {
            if GetHandleInformation(handle, &mut flags) != 0 && flags & HANDLE_FLAG_INHERIT != 0 {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }

    /// La entrada y la salida de este proceso.
    pub fn keep_streams() {
        keep(std::io::stdin().as_raw_handle());
        keep(std::io::stdout().as_raw_handle());
        keep(std::io::stderr().as_raw_handle());
    }

    /// Todo lo que este proceso tenga abierto.
    pub fn keep_all() {
        keep_streams();
        for number in (4..=LAST).step_by(4) {
            keep(number as *mut c_void);
        }
    }
}

/// En Unix no hace falta: quien quiere soltarse lo hace él mismo, saliendo
/// de la sesión de quien lo lanzó.
#[cfg(not(windows))]
pub fn detached(_cmd: &mut std::process::Command) {}

/// Con esto termina la ruta de un ejecutable que fue reemplazado mientras
/// corría.
const REPLACED_SUFFIX: &str = " (deleted)";

/// Ruta del ejecutable de mando, para lanzar sus propias barras, su panel y
/// los guardianes de lo que embebe. Tras una actualización, un mando que ya
/// corría ve su ruta con ` (deleted)` al final, y lanzar eso falla: vale el
/// archivo nuevo, que está en el mismo sitio.
pub fn own_exe() -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let exe = std::env::current_exe().context("no sé dónde está el ejecutable de mando")?;
    Ok(replaced_exe(&exe).unwrap_or(exe))
}

/// Si el proceso `pid` corre un ejecutable que ya no es el que hay en su
/// ruta (instalaron otra versión encima y él sigue con la de antes), dónde
/// está el nuevo.
#[cfg(target_os = "linux")]
pub fn newer_exe_of(pid: u32) -> Option<PathBuf> {
    let running = PathBuf::from(format!("/proc/{pid}/exe"));
    let link = std::fs::read_link(&running).ok()?;
    let installed = PathBuf::from(link.to_str()?.strip_suffix(REPLACED_SUFFIX)?);
    other_file(&running, &installed).then_some(installed)
}

/// Fuera de Linux no se sabe, y en Windows no pasa: no deja reemplazar un
/// ejecutable mientras corre.
#[cfg(not(target_os = "linux"))]
pub fn newer_exe_of(_pid: u32) -> Option<PathBuf> {
    None
}

/// Si las dos rutas llevan a archivos distintos. Falso si alguna no se
/// puede mirar.
#[cfg(target_os = "linux")]
fn other_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) != (b.dev(), b.ino()),
        _ => false,
    }
}

/// El archivo que quedó en lugar de `exe`, si `exe` ya no existe.
pub fn replaced_exe(exe: &std::path::Path) -> Option<PathBuf> {
    let current = PathBuf::from(exe.to_str()?.strip_suffix(REPLACED_SUFFIX)?);
    (!exe.exists() && current.exists()).then_some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_sizes_read_in_the_unit_that_fits() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(812), "812 B");
        assert_eq!(fmt_size(40 * 1024), "40 KB");
        assert_eq!(fmt_size(391 * 1024 * 1024), "391 MB");
        assert_eq!(fmt_size(1_400_000_000), "1.3 GB");
        assert_eq!(fmt_size(1023 * 1024 * 1024), "1.0 GB");
    }

    #[test]
    fn a_resolved_windows_path_reads_like_a_typed_one() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\Users\u\mando.exe")),
            PathBuf::from(r"C:\Users\u\mando.exe")
        );
        // Una carpeta de red no tiene forma corta que valga igual.
        let net = PathBuf::from(r"\\?\UNC\servidor\carpeta");
        assert_eq!(plain(net.clone()), net);
        assert_eq!(plain(PathBuf::from("/home/u/proyecto")), PathBuf::from("/home/u/proyecto"));
    }

    #[test]
    fn a_program_is_known_by_its_name_on_any_system() {
        assert_eq!(program_name("claude.exe"), "claude");
        assert_eq!(program_name("codex.CMD"), "codex");
        assert_eq!(program_name("claude"), "claude");
        // Solo las extensiones con las que Windows ejecuta algo.
        assert_eq!(program_name("gemini.js"), "gemini.js");
        assert_eq!(program_name(".exe"), ".exe");
        assert_eq!(base_name(r"C:\Users\u\.local\bin\claude.exe"), "claude.exe");
        assert_eq!(base_name("/home/u/.local/bin/claude"), "claude");
        assert_eq!(base_name(r"C:\npm\node_modules\@openai/codex/bin/codex.js"), "codex.js");
        assert_eq!(base_name("node"), "node");
        assert_eq!(base_name("/una/carpeta/"), "carpeta");
    }

    #[test]
    fn a_program_is_looked_up_with_the_extensions_of_the_system() {
        let exts = extensions_in(".COM;.EXE; .Cmd;;");
        assert_eq!(exts, ["com", "exe", "cmd"]);
        let names = |base: &str, exts: &[String]| -> Vec<String> {
            candidates(Path::new(base), exts)
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };
        // En Unix, tal cual.
        assert_eq!(names("/bin/claude", &[]), ["/bin/claude"]);
        // En Windows, con cada extensión; si ya trae una, solo esa.
        assert_eq!(names("d/claude", &exts), ["d/claude.com", "d/claude.exe", "d/claude.cmd"]);
        assert_eq!(names("d/claude.EXE", &exts), ["d/claude.EXE"]);
        assert_eq!(names("d/python3.12", &exts)[1], "d/python3.12.exe");
    }

    #[test]
    fn powershell_words_are_quoted_when_they_would_mean_something_else() {
        assert_eq!(ps_quote("--resume"), "--resume");
        assert_eq!(ps_quote(r"C:\Users\u\bin\claude.exe"), r"C:\Users\u\bin\claude.exe");
        assert_eq!(ps_quote("a b"), "'a b'");
        assert_eq!(ps_quote("it's"), "'it''s'");
        assert_eq!(ps_quote("a,b"), "'a,b'");
        assert_eq!(ps_quote("$HOME"), "'$HOME'");
        assert_eq!(ps_quote(""), "''");
        let argv = ["claude".to_string(), "--resume".into(), "id con espacio".into()];
        assert_eq!(ps_join(&argv), "& claude --resume 'id con espacio'");
    }

    #[test]
    fn the_home_folder_is_written_short_and_read_back() {
        let inside = home().join("proyectos").join("mando");
        let short = tildify(&inside);
        assert_eq!(short, format!("~{0}proyectos{0}mando", std::path::MAIN_SEPARATOR));
        assert_eq!(expand_tilde(&short), inside);
        assert_eq!(expand_tilde("~/proyectos/mando"), home().join("proyectos/mando"));
        assert_eq!(expand_tilde(r"~\proyectos"), home().join("proyectos"));
        assert_eq!(expand_tilde("~"), home());
        assert_eq!(tildify(&home()), "~");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_replaced_by_another_is_told_apart_from_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("viejo"), dir.path().join("mando"));
        std::fs::write(&old, "1").unwrap();
        std::fs::write(&new, "2").unwrap();
        assert!(other_file(&old, &new));
        assert!(!other_file(&new, &new));
        // Un enlace al mismo archivo es el mismo archivo.
        let link = dir.path().join("mando (deleted)");
        std::os::unix::fs::symlink(&new, &link).unwrap();
        assert!(!other_file(&link, &new));
        assert!(!other_file(&old, &dir.path().join("no-existe")));
        // Este proceso corre el ejecutable que hay en su ruta.
        assert_eq!(newer_exe_of(std::process::id()), None);
    }

    #[test]
    fn short_relative_time_never_falls_back_to_a_date() {
        let day = 86_400_000;
        let now = 1_000 * day;
        assert_eq!(rel_short(now - 30_000, now), "ahora");
        assert_eq!(rel_short(now - 3 * day, now), "3d");
        assert_eq!(rel_short(now - 30 * day, now), "4sem");
        assert_eq!(rel_short(now - 75 * day, now), "2mes");
        assert_eq!(rel_short(now - 800 * day, now), "2a");
    }

    #[test]
    fn memory_is_short_enough_for_a_column() {
        const MB: u64 = 1024 * 1024;
        assert_eq!(fmt_mem(0), "0M");
        assert_eq!(fmt_mem(391 * MB + 600_000), "392M");
        assert_eq!(fmt_mem(999 * MB), "999M");
        assert_eq!(fmt_mem(1024 * MB), "1.0G");
        assert_eq!(fmt_mem(1331 * MB), "1.3G");
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("abc-1.2"), "abc-1.2");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn relative_time() {
        let now = 10_000_000_000;
        assert_eq!(rel_time(now - 5_000, now), "ahora");
        assert_eq!(rel_time(now - 5 * 60_000, now), "5m");
        assert_eq!(rel_time(now - 3 * 3_600_000, now), "3h");
        assert_eq!(rel_time(now - 2 * 86_400_000, now), "2d");
    }

    #[test]
    fn tokens_and_truncate() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(12_300), "12.3k");
        assert_eq!(fmt_tokens(4_500_000), "4.5M");
        assert_eq!(fmt_cost_marked(Some(1.5), true), "$1.50+");
        assert_eq!(fmt_cost_marked(Some(250.0), false), "$250");
        assert_eq!(fmt_cost_marked(None, true), "—");
        assert_eq!(truncate("áéíóú", 3), "áé…");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(one_line("a\n  b\tc"), "a b c");
    }

    #[test]
    fn parses_timestamps() {
        assert_eq!(parse_ts("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(parse_ts("no"), None);
    }
}
