//! Cómo se trabaja con varios agentes: roles, formatos de entrega y flujos.
//!
//! Se escriben en `.mando/equipo.toml`, dentro del proyecto, o en
//! `equipo.toml` junto a la configuración, para todos los proyectos. mando
//! trae unos de fábrica. Si un nombre se repite gana el del proyecto, luego
//! el de la persona y al final el de fábrica.
//!
//! Un proyecto puede venir de cualquier parte: aquí solo hay texto y nombres.
//! Nada de lo que se escriba en estos archivos se ejecuta ni llega como
//! opción a un agente, salvo el modelo, que se valida.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "equipo.toml";
/// Carpeta de mando dentro de un proyecto.
pub const PROJECT_DIR: &str = ".mando";
/// Lo que el encargo del flujo reemplaza en el texto de cada paso.
pub const PLACEHOLDER: &str = "{encargo}";

const BUILT_IN: &str = include_str!("equipo.toml");

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Role {
    /// Una línea: para qué sirve. Es lo que lee quien reparte.
    pub about: String,
    /// Agentes en orden de preferencia: toma el primero instalado y con cupo.
    /// Vacío es el agente de la carpeta.
    pub agents: Vec<String>,
    pub model: Option<String>,
    /// Cómo trabaja.
    pub text: String,
    /// Skills que aplica: un nombre, o la ruta de un archivo del proyecto.
    pub skills: Vec<String>,
    /// Cómo entrega: el nombre de un formato.
    pub format: Option<String>,
    /// Trabaja en una copia de git propia.
    pub apart: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Format {
    pub about: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Flow {
    pub about: String,
    #[serde(rename = "step")]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub role: String,
    /// Qué hace en este flujo; `{encargo}` es lo que se pidió.
    #[serde(default = "just_the_request")]
    pub task: String,
    /// Los pasos que tienen que estar listos antes. Recibe lo que entregaron.
    #[serde(default)]
    pub after: Vec<String>,
    /// Trabaja en la carpeta de ese otro paso.
    #[serde(default, rename = "in")]
    pub inside: Option<String>,
}

fn just_the_request() -> String {
    PLACEHOLDER.into()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Team {
    #[serde(rename = "rol")]
    pub roles: BTreeMap<String, Role>,
    #[serde(rename = "formato")]
    pub formats: BTreeMap<String, Format>,
    #[serde(rename = "flujo")]
    pub flows: BTreeMap<String, Flow>,
}

/// Un modelo llega al agente como argumento: solo lo que puede ser un nombre,
/// y nunca algo que el agente lea como una opción.
pub fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 80
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@[]".contains(c))
}

fn names<T>(of: &BTreeMap<String, T>) -> String {
    of.keys().cloned().collect::<Vec<_>>().join(", ")
}

impl Team {
    pub fn parse(text: &str) -> Result<Team> {
        Ok(toml::from_str(text)?)
    }

    /// Lo de fábrica, lo de la persona y lo del proyecto donde está `cwd`.
    pub fn load(config_dir: &Path, cwd: &Path) -> Result<Team> {
        let mut team = Team::parse(BUILT_IN).context("el equipo de fábrica")?;
        for file in [Some(config_dir.join(FILE)), project_file(cwd)].into_iter().flatten() {
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("no pude leer {}", file.display()));
                }
            };
            let own = Team::parse(&text).with_context(|| format!("en {}", file.display()))?;
            team.roles.extend(own.roles);
            team.formats.extend(own.formats);
            team.flows.extend(own.flows);
        }
        team.check()?;
        Ok(team)
    }

    pub fn role(&self, name: &str) -> Result<&Role> {
        match self.roles.get(name) {
            Some(role) => Ok(role),
            None => bail!("no hay un rol «{name}». Los que hay: {}", names(&self.roles)),
        }
    }

    pub fn format(&self, name: &str) -> Result<&Format> {
        match self.formats.get(name) {
            Some(format) => Ok(format),
            None => bail!("no hay un formato «{name}». Los que hay: {}", names(&self.formats)),
        }
    }

    pub fn flow(&self, name: &str) -> Result<&Flow> {
        match self.flows.get(name) {
            Some(flow) => Ok(flow),
            None => bail!("no hay un flujo «{name}». Los que hay: {}", names(&self.flows)),
        }
    }

    /// Que todo lo que se nombra exista. Un paso solo puede depender de los
    /// que están antes: así ningún flujo se espera a sí mismo.
    fn check(&self) -> Result<()> {
        for (name, role) in &self.roles {
            if let Some(format) = &role.format {
                self.format(format).with_context(|| format!("rol «{name}»"))?;
            }
            if let Some(model) = role.model.as_deref().filter(|m| !valid_model(m)) {
                bail!("rol «{name}»: `{model}` no sirve como nombre de modelo");
            }
        }
        for (name, flow) in &self.flows {
            if flow.steps.is_empty() {
                bail!("el flujo «{name}» no tiene pasos");
            }
            let mut before: Vec<&str> = Vec::new();
            for step in &flow.steps {
                let at = || format!("flujo «{name}», paso «{}»", step.id);
                self.role(&step.role).with_context(at)?;
                if before.contains(&step.id.as_str()) {
                    bail!("{}: ese nombre ya está usado", at());
                }
                for needed in step.after.iter().chain(&step.inside) {
                    if !before.contains(&needed.as_str()) {
                        bail!("{}: «{needed}» no es un paso anterior", at());
                    }
                }
                before.push(&step.id);
            }
        }
        Ok(())
    }
}

/// El archivo del proyecto donde está esa carpeta: el más cercano hacia
/// arriba, sin salir del repositorio. Fuera de un repositorio solo vale el
/// de la carpeta misma.
pub fn project_file(cwd: &Path) -> Option<PathBuf> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd);
    cwd.ancestors()
        .take_while(|dir| dir.starts_with(root))
        .map(|dir| dir.join(PROJECT_DIR).join(FILE))
        .find(|file| file.is_file())
}

/// Dónde está escrita una skill: la ruta de un archivo del proyecto, o un
/// nombre que se busca donde la guardan los agentes, primero en el proyecto.
pub fn find_skill(name: &str, cwd: &Path, home: &Path) -> Option<PathBuf> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd);
    // Una ruta vale si, siguiendo enlaces y `..`, no sale del proyecto.
    let within = |file: &Path| {
        let real = file.canonicalize().ok().zip(root.canonicalize().ok());
        file.is_file() && real.is_some_and(|(file, root)| file.starts_with(root))
    };
    let direct = cwd.join(name);
    if let Some(file) = [direct.join("SKILL.md"), direct].into_iter().find(|f| within(f)) {
        return Some(file);
    }
    if name.contains(['/', '\\']) || name.starts_with('.') {
        return None;
    }
    let bases = [
        root.join(".claude"),
        root.join(".agents"),
        root.join(".codex"),
        home.join(".claude"),
        home.join(".agents"),
        home.join(".codex"),
    ];
    bases.iter().map(|base| base.join("skills").join(name).join("SKILL.md")).find(|f| f.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_comes_with_mando_is_well_formed() {
        let nowhere = Path::new("/no-existe");
        let team = Team::load(nowhere, nowhere).unwrap();
        assert!(team.flow("desarrollo").unwrap().steps.len() >= 3);
        assert!(team.role("revisor").unwrap().format.is_some());
        assert!(team.role("no está").unwrap_err().to_string().contains("revisor"));
    }

    #[test]
    fn the_project_wins_over_the_person_and_both_over_the_built_in() {
        let dir = tempfile::tempdir().unwrap();
        let (config, repo) = (dir.path().join("config"), dir.path().join("repo"));
        let deep = repo.join("src/dentro");
        for made in [&config, &deep, &repo.join(".git"), &repo.join(PROJECT_DIR)] {
            std::fs::create_dir_all(made).unwrap();
        }
        std::fs::write(config.join(FILE), "[rol.revisor]\ntext='mío'\n[rol.mio]\ntext='x'\n")
            .unwrap();
        std::fs::write(repo.join(".mando/equipo.toml"), "[rol.revisor]\ntext='del proyecto'\n")
            .unwrap();
        let team = Team::load(&config, &deep).unwrap();
        assert_eq!(team.role("revisor").unwrap().text, "del proyecto");
        assert_eq!(team.role("mio").unwrap().text, "x");
        assert!(team.roles.contains_key("autor"));
        // Un archivo de más arriba del repositorio no cuenta.
        std::fs::create_dir_all(dir.path().join(PROJECT_DIR)).unwrap();
        std::fs::write(dir.path().join(".mando/equipo.toml"), "[rol.ajeno]\n").unwrap();
        assert!(!Team::load(&config, &deep).unwrap().roles.contains_key("ajeno"));
    }

    fn problem(text: &str) -> String {
        let mut team = Team::parse(BUILT_IN).unwrap();
        match Team::parse(text) {
            Ok(own) => {
                team.roles.extend(own.roles);
                team.flows.extend(own.flows);
                format!("{:#}", team.check().unwrap_err())
            }
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn what_does_not_add_up_says_where() {
        let flow = |steps: &str| problem(&format!("[flujo.x]\n{steps}"));
        assert!(flow("step=[]").contains("no tiene pasos"));
        assert!(flow("step=[{id='a',role='nadie'}]").contains("no hay un rol «nadie»"));
        let loops = flow("step=[{id='a',role='autor',after=['b']},{id='b',role='autor'}]");
        assert!(loops.contains("«b» no es un paso anterior"), "{loops}");
        assert!(
            flow("step=[{id='a',role='autor',after=['a']}]").contains("no es un paso anterior")
        );
        // Nada que se pueda colar como opción de un agente.
        assert!(problem("[rol.x]\nmodel='--yolo'").contains("no sirve"));
        assert!(problem("[rol.x]\nargs=['--yolo']").contains("args"));
    }

    #[test]
    fn a_skill_is_found_by_name_or_by_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, home) = (dir.path().join("repo"), dir.path().join("home"));
        for (at, name) in [(&repo, "una"), (&home, "una"), (&home, "otra")] {
            let folder = at.join(".claude/skills").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("SKILL.md"), "x").unwrap();
        }
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/estilo.md"), "x").unwrap();
        let find = |name: &str| find_skill(name, &repo, &home);
        assert_eq!(find("una"), Some(repo.join(".claude/skills/una/SKILL.md")));
        assert_eq!(find("otra"), Some(home.join(".claude/skills/otra/SKILL.md")));
        assert_eq!(find("docs/estilo.md"), Some(repo.join("docs/estilo.md")));
        assert_eq!(find("no-hay"), None);
        // Nada de fuera del proyecto, aunque exista.
        std::fs::write(dir.path().join("fuera.md"), "x").unwrap();
        assert_eq!(find("../fuera.md"), None);
        assert_eq!(find(&dir.path().join("fuera.md").to_string_lossy()), None);
    }
}
