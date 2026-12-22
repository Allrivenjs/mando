//! `mando update` de punta a punta, sin tocar la red: las versiones salen
//! de una carpeta con la forma de las publicadas, y el mando que se
//! actualiza es una copia en una carpeta aparte.

#![cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(windows, target_arch = "x86_64")
))]

use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MANDO: &str = env!("CARGO_BIN_EXE_mando");
const ASSET: &str = if cfg!(windows) { "mando-windows-x86_64.exe" } else { "mando-linux-x86_64" };

struct World {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    /// El mando instalado: una copia, para que actualizarla no toque nada.
    installed: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["home", "data", "config", "bin", "versiones"] {
            fs::create_dir_all(path(name)).unwrap();
        }
        fs::write(path("config").join("config.toml"), "[terminal]\nhost = \"mando\"\n").unwrap();
        let installed = path("bin").join(format!("mando{}", std::env::consts::EXE_SUFFIX));
        fs::copy(MANDO, &installed).unwrap();
        let releases = path("versiones").display().to_string().replace('\\', "/");
        let lead = if releases.starts_with('/') { "" } else { "/" };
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
            ("MANDO_UPDATE_URL".to_string(), format!("file://{lead}{releases}")),
        ];
        World { dir, env, installed }
    }

    /// Publica esa versión como la última. `sum` es la que se anuncia.
    fn publish(&self, version: &str, sum: Option<&str>) {
        let root = self.dir.path().join("versiones");
        let files = root.join("download").join(format!("v{version}"));
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(root.join("latest")).unwrap();
        fs::copy(MANDO, files.join(ASSET)).unwrap();
        let real: String =
            Sha256::digest(fs::read(MANDO).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        let sums = format!("0000  otro-archivo\n{}  {ASSET}\n", sum.unwrap_or(&real));
        fs::write(files.join("SHA256SUMS"), sums).unwrap();
        fs::write(root.join("latest").join("VERSION"), format!("v{version}\n")).unwrap();
    }

    fn mando(&self, args: &[&str]) -> Output {
        Command::new(&self.installed)
            .args(args)
            .envs(self.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// Lo que hay en la carpeta del instalado, sin contar al propio mando.
fn beside(installed: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(installed.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| Some(name.as_str()) != installed.file_name().and_then(|n| n.to_str()))
        .collect();
    names.sort();
    names
}

#[test]
fn a_new_version_is_announced_and_installed_over_the_running_one() {
    let world = World::new();
    let version = env!("CARGO_PKG_VERSION");

    // Lo publicado es lo que ya se tiene: nada que hacer.
    world.publish(version, None);
    let out = world.mando(&["update"]);
    assert!(out.status.success() && said(&out).contains("es la última versión"), "{}", said(&out));
    assert!(!said(&world.mando(&["doctor"])).contains("hay una nueva"));

    // Sale una nueva: se dice, y sin pedirlo no se instala.
    world.publish("999.0.0", None);
    let out = world.mando(&["update", "--check"]);
    assert!(said(&out).contains("hay una versión nueva: 999.0.0"), "{}", said(&out));
    assert_eq!(beside(&world.installed), Vec::<String>::new());
    // Lo sabido queda anotado: doctor lo dice sin volver a preguntar.
    let doctor = said(&world.mando(&["doctor"]));
    assert!(doctor.contains("hay una nueva, 999.0.0: `mando update`"), "{doctor}");

    // Y se instala en el lugar del que corre, que sigue arrancando.
    let out = world.mando(&["update"]);
    assert!(out.status.success() && said(&out).contains("instalado en"), "{}", said(&out));
    // En Windows el anterior queda apartado; en el resto no queda nada.
    let aside = |names: Vec<String>| {
        let apart = names.iter().filter(|n| n.starts_with("mando.exe.anterior-")).count();
        (apart, names.len())
    };
    let expected = if cfg!(windows) { (1, 1) } else { (0, 0) };
    assert_eq!(aside(beside(&world.installed)), expected, "{:?}", beside(&world.installed));
    let out = world.mando(&["--version"]);
    assert!(said(&out).starts_with("mando "), "{}", said(&out));

    // Otra vez encima: el apartado de antes, que ya nadie corre, no estorba.
    let out = world.mando(&["update"]);
    assert!(out.status.success() && said(&out).contains("instalado en"), "{}", said(&out));
    assert_eq!(aside(beside(&world.installed)), expected, "{:?}", beside(&world.installed));
}

#[test]
fn a_download_that_is_not_what_was_published_is_not_installed() {
    let world = World::new();
    world.publish("999.0.0", Some("00ff"));
    let before = fs::read(&world.installed).unwrap().len();
    let out = world.mando(&["update"]);
    assert!(!out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("no es lo publicado"), "{}", said(&out));
    // Ni rastro de lo bajado, y el de siempre sigue en su sitio.
    assert_eq!(beside(&world.installed), Vec::<String>::new());
    assert_eq!(fs::read(&world.installed).unwrap().len(), before);
    assert!(said(&world.mando(&["--version"])).starts_with("mando "));
}

#[test]
fn a_version_that_does_not_exist_says_so_and_changes_nothing() {
    let world = World::new();
    // Se anuncia una versión cuyos archivos no están.
    world.publish("999.0.0", None);
    fs::remove_dir_all(world.dir.path().join("versiones").join("download")).unwrap();
    let out = world.mando(&["update"]);
    assert!(!out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("bajar"), "{}", said(&out));
    assert_eq!(beside(&world.installed), Vec::<String>::new());
}
