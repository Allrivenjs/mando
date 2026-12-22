//! Versiones nuevas de mando: saber que hay una, avisarlo e instalarla.
//!
//! Es lo único para lo que mando usa la red, y se apaga con `[update] check
//! = false`. La consulta la hace el vigilante, una vez al día: pide la
//! página de la última versión publicada y lee su número de la redirección.
//! No manda nada de la máquina ni de las sesiones. El resultado queda
//! guardado, y la ventana y `mando doctor` solo leen eso: nunca esperan a la
//! red.
//!
//! Las peticiones las hace el `curl` del sistema (viene con Linux, macOS y
//! Windows 10 en adelante): mando no lleva dentro un cliente de red.
//!
//! Instalar es bajar el binario de esa versión junto al instalado, comparar
//! su suma con la publicada (cubre una descarga dañada, no una versión
//! publicada con mala intención), comprobar que arranca y ponerlo en lugar
//! del anterior.

use crate::app::App;
use anyhow::{Context, Result, anyhow, bail};
use mando_core::store::Store;
use mando_core::util::now_ms;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// De dónde salen las versiones. `$MANDO_UPDATE_URL` pone otro sitio con la
/// misma forma (un espejo, o una carpeta `file://` en las pruebas).
const RELEASES: &str = "https://github.com/Allrivenjs/mando/releases";
const URL_VAR: &str = "MANDO_UPDATE_URL";
const SUMS: &str = "SHA256SUMS";
const KV_LATEST: &str = "update_latest";
const KV_CHECKED: &str = "update_checked_at";
/// Cada cuánto se vuelve a preguntar.
const CHECK_EVERY_MS: i64 = 24 * 3_600_000;
/// Cuánto se espera a la red antes de dejarlo para después.
const TIMEOUT_SECS: &str = "30";

pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// El binario publicado para este sistema, si hay uno.
fn asset() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("mando-linux-x86_64")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some("mando-windows-x86_64.exe")
    } else {
        None
    }
}

/// `v0.1.3` o `0.1.3` a sus números. Algo que no sea solo números con
/// puntos no es una versión que se pueda comparar.
fn numbers(version: &str) -> Option<Vec<u64>> {
    let version = version.trim();
    let version = version.strip_prefix('v').unwrap_or(version);
    let parts: Option<Vec<u64>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts.filter(|parts| !parts.is_empty())
}

/// Si `latest` es posterior a `current`. Nunca hacia atrás, y ante una
/// versión que no se entiende, no.
pub fn newer(latest: &str, current: &str) -> bool {
    match (numbers(latest), numbers(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

fn base() -> String {
    std::env::var(URL_VAR)
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| RELEASES.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("curl")
        .args(["--silent", "--show-error", "--fail", "--max-time", TIMEOUT_SECS])
        .args(["--user-agent", "mando"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("no pude correr `curl`, que es con lo que mando consulta y baja versiones")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// La versión de una dirección `…/releases/tag/v0.1.3`.
fn version_of_tag_url(url: &str) -> Option<String> {
    let tag = url.trim().rsplit_once("/tag/")?.1;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    numbers(version).map(|_| version.to_string())
}

/// La última versión publicada. En la web, `…/releases/latest` redirige a
/// la página de su etiqueta; un sitio sin redirecciones (una carpeta) la
/// deja escrita en `latest/VERSION`.
fn latest() -> Result<String> {
    let base = base();
    if base.starts_with("http") {
        let url = format!("{base}/latest");
        let to =
            curl(&["--head", "--output", null_device(), "--write-out", "%{redirect_url}", &url])?;
        let to = String::from_utf8_lossy(&to).into_owned();
        return version_of_tag_url(&to)
            .ok_or_else(|| anyhow!("no encontré la última versión en la respuesta de {url}"));
    }
    let text = curl(&[&format!("{base}/latest/VERSION")])?;
    let text = String::from_utf8_lossy(&text).trim().to_string();
    let version = text.strip_prefix('v').unwrap_or(&text).to_string();
    numbers(&version).map(|_| version).ok_or_else(|| anyhow!("no entiendo la versión «{text}»"))
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// Pregunta ahora cuál es la última versión y lo deja anotado.
pub fn check(store: &Store) -> Result<String> {
    let found = latest();
    // Fallida también cuenta como hecha: no se insiste hasta mañana.
    store.kv_set(KV_CHECKED, &now_ms().to_string())?;
    let version = found?;
    store.kv_set(KV_LATEST, &version)?;
    Ok(version)
}

/// La versión nueva que se sabe que hay, si es posterior a esta.
pub fn pending(store: &Store) -> Option<String> {
    let latest = store.kv_get(KV_LATEST).ok().flatten()?;
    newer(&latest, current()).then_some(latest)
}

/// El aviso de una línea, para la barra.
pub fn notice(store: &Store) -> Option<String> {
    pending(store).map(|version| format!("mando {version}: mando update"))
}

/// Lo que hace el vigilante en cada vuelta: si toca, pregunta; y si se
/// pidió (`[update] auto = true`), instala. Devuelve qué decir, si algo.
pub fn tick(app: &App) -> Option<String> {
    if !app.cfg.update.check {
        return None;
    }
    let checked = app.store.kv_get(KV_CHECKED).ok().flatten().and_then(|at| at.parse::<i64>().ok());
    if checked.is_some_and(|at| now_ms() - at < CHECK_EVERY_MS) {
        return None;
    }
    let version = match check(&app.store) {
        Ok(version) => version,
        Err(e) => return Some(format!("no pude consultar la última versión: {e:#}")),
    };
    if !newer(&version, current()) {
        return None;
    }
    // En Windows el vigilante no puede pasar a la versión nueva mientras
    // corre: ahí solo se avisa.
    if !app.cfg.update.auto || cfg!(windows) {
        return Some(format!("hay una versión nueva, {version}: `mando update` la instala"));
    }
    Some(match install(&version) {
        Ok(path) => format!("instalé mando {version} en {}", path.display()),
        Err(e) => format!("no pude instalar mando {version}: {e:#}"),
    })
}

/// Si esa ruta es un mando compilado desde su código (`target/release`, o
/// instalado con `cargo install`), que no se reemplaza por uno bajado.
fn built_here(exe: &Path) -> bool {
    let parts: Vec<_> = exe.components().map(|part| part.as_os_str().to_os_string()).collect();
    parts.windows(2).any(|pair| {
        (pair[0] == "target" && (pair[1] == "release" || pair[1] == "debug"))
            || (pair[0] == ".cargo" && pair[1] == "bin")
    })
}

/// La suma publicada de `name` en el texto de `SHA256SUMS`.
fn published_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (sum, file) = line.split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| sum.to_lowercase())
    })
}

fn sum_of(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("leer {}", path.display()))?;
    Ok(Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Baja esa versión y la pone en lugar del mando que corre. Devuelve dónde
/// quedó.
pub fn install(version: &str) -> Result<PathBuf> {
    let exe = mando_core::util::own_exe()?;
    if built_here(&exe) {
        bail!(
            "este mando está compilado desde su código ({}): actualízalo con cargo",
            exe.display()
        );
    }
    let Some(asset) = asset() else {
        bail!("no hay un binario publicado para este sistema: hay que compilarlo desde el código");
    };
    let dir = exe.parent().context("el ejecutable de mando no tiene carpeta")?;
    // Al lado del instalado: ponerlo en su lugar es un cambio de nombre.
    let fresh =
        dir.join(format!(".mando-nuevo-{}{}", std::process::id(), std::env::consts::EXE_SUFFIX));
    let result = fetch_checked(version, asset, &fresh).and_then(|()| swap(&fresh, &exe));
    if result.is_err() {
        let _ = std::fs::remove_file(&fresh);
    }
    result.map(|()| exe)
}

/// Baja el binario a `fresh`, compara su suma con la publicada y comprueba
/// que arranca.
fn fetch_checked(version: &str, asset: &str, fresh: &Path) -> Result<()> {
    let from = format!("{}/download/v{version}", base());
    let to = fresh.to_str().context("la ruta del ejecutable no es texto")?;
    curl(&["--location", "--output", to, &format!("{from}/{asset}")])
        .with_context(|| format!("bajar {asset} de la versión {version}"))?;
    let sums = curl(&["--location", &format!("{from}/{SUMS}")])
        .with_context(|| format!("bajar {SUMS} de la versión {version}"))?;
    let expected = published_sum(&String::from_utf8_lossy(&sums), asset)
        .with_context(|| format!("{SUMS} de la versión {version} no trae la suma de {asset}"))?;
    let got = sum_of(fresh)?;
    if got != expected {
        bail!("lo bajado no es lo publicado (suma {got}, se esperaba {expected}): no lo instalo");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(fresh, std::fs::Permissions::from_mode(0o755))?;
    }
    let answer = Command::new(fresh)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .context("el mando bajado no arranca en este sistema")?;
    let said = String::from_utf8_lossy(&answer.stdout);
    if !answer.status.success() || !said.starts_with("mando ") {
        bail!("el mando bajado no responde como mando: no lo instalo");
    }
    Ok(())
}

/// Pone `fresh` en lugar de `exe`.
#[cfg(unix)]
fn swap(fresh: &Path, exe: &Path) -> Result<()> {
    // Un solo paso: quien lo esté corriendo sigue con el suyo y el próximo
    // arranque ya es el nuevo.
    std::fs::rename(fresh, exe).with_context(|| format!("reemplazar {}", exe.display()))
}

/// Windows no deja escribir encima de un programa que corre, pero sí
/// cambiarle el nombre: el anterior se aparta y el nuevo toma su lugar.
#[cfg(not(unix))]
fn swap(fresh: &Path, exe: &Path) -> Result<()> {
    // Con nombre propio cada vez: el apartado en la actualización anterior
    // puede seguir corriendo (el vigilante) y no deja que lo pisen. Los que
    // ya nadie corre se borran; los que sí, se quedan para la próxima.
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let marker = format!("{name}.anterior");
    if let Some(dir) = exe.parent()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&marker) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let aside = exe.with_file_name(format!("{marker}-{}", now_ms()));
    std::fs::rename(exe, &aside).with_context(|| format!("apartar {}", exe.display()))?;
    if let Err(e) = std::fs::rename(fresh, exe) {
        // Que no quede sin mando: vuelve el de antes.
        let _ = std::fs::rename(&aside, exe);
        return Err(e).with_context(|| format!("poner el nuevo en {}", exe.display()));
    }
    Ok(())
}

/// `mando update`: pregunta y, si hay algo más nuevo, lo instala. Con
/// `only_check`, solo lo dice.
pub fn run(only_check: bool) -> Result<()> {
    let app = App::load()?;
    let latest = check(&app.store).context("no pude consultar la última versión")?;
    if !newer(&latest, current()) {
        println!("mando {} es la última versión", current());
        return Ok(());
    }
    if only_check {
        println!(
            "hay una versión nueva: {latest} (tienes la {}). `mando update` la instala",
            current()
        );
        return Ok(());
    }
    println!("mando {} → {latest}", current());
    let path = install(&latest)?;
    println!("instalado en {}", path.display());
    println!("lo que ya está abierto sigue con la versión anterior hasta que lo reabras");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_never_go_back() {
        assert!(newer("0.1.3", "0.1.2"));
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(newer("0.1.10", "0.1.9"));
        assert!(newer("1.0", "0.9.9"));
        assert!(!newer("0.1.2", "0.1.2"));
        assert!(!newer("0.1.1", "0.1.2"));
        // Lo que no se entiende no es una versión nueva.
        assert!(!newer("0.1.3-rc1", "0.1.2"));
        assert!(!newer("", "0.1.2"));
        assert!(!newer("última", "0.1.2"));
    }

    #[test]
    fn the_version_is_read_from_where_the_latest_page_redirects() {
        let url = "https://github.com/Allrivenjs/mando/releases/tag/v0.1.3\n";
        assert_eq!(version_of_tag_url(url).as_deref(), Some("0.1.3"));
        assert_eq!(
            version_of_tag_url("https://ejemplo.test/releases/tag/2.0").as_deref(),
            Some("2.0")
        );
        // Sin versiones publicadas, GitHub manda a la lista: ahí no hay ninguna.
        assert_eq!(version_of_tag_url("https://github.com/Allrivenjs/mando/releases"), None);
        assert_eq!(version_of_tag_url(""), None);
        assert_eq!(version_of_tag_url("https://ejemplo.test/releases/tag/nightly"), None);
    }

    #[test]
    fn the_sum_is_the_one_published_for_that_file() {
        let sums = "AA11  mando-linux-x86_64.tar.gz\nbb22  mando-linux-x86_64\ncc33 *mando-windows-x86_64.exe\n";
        assert_eq!(published_sum(sums, "mando-linux-x86_64").as_deref(), Some("bb22"));
        assert_eq!(published_sum(sums, "mando-linux-x86_64.tar.gz").as_deref(), Some("aa11"));
        assert_eq!(published_sum(sums, "mando-windows-x86_64.exe").as_deref(), Some("cc33"));
        assert_eq!(published_sum(sums, "mando-macos"), None);
    }

    #[test]
    fn a_build_from_source_is_not_replaced() {
        assert!(built_here(Path::new("/p/mando/target/release/mando")));
        assert!(built_here(Path::new("/p/mando/target/debug/mando")));
        assert!(!built_here(Path::new("/home/ana/.local/bin/mando")));
        assert!(!built_here(Path::new("/home/ana/target/mando")));
        assert!(built_here(Path::new("/home/ana/.cargo/bin/mando")));
    }

    #[test]
    fn what_is_known_is_only_a_notice_when_it_is_newer() {
        let store = Store::in_memory().unwrap();
        assert_eq!(notice(&store), None);
        store.kv_set(KV_LATEST, current()).unwrap();
        assert_eq!(notice(&store), None);
        store.kv_set(KV_LATEST, "999.0.0").unwrap();
        assert_eq!(notice(&store).as_deref(), Some("mando 999.0.0: mando update"));
    }
}
