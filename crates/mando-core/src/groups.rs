//! A qué grupo de trabajo pertenece una carpeta.
//!
//! Orden de decisión: carpeta ignorada, asignación manual (la más cercana
//! hacia arriba), reglas del archivo de configuración en su orden, primera
//! carpeta bajo una raíz, y si nada aplica, [`OTHER`].

use crate::config::Config;
use crate::util::expand_tilde;
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::path::{Path, PathBuf};

pub const OTHER: &str = "otros";

pub struct GroupResolver {
    ignore: GlobSet,
    rules: Vec<(String, GlobSet)>,
    roots: Vec<PathBuf>,
    /// Asignaciones manuales, de la ruta más larga a la más corta.
    overrides: Vec<(PathBuf, String)>,
}

/// El texto de un patrón, listo para compararlo con una ruta. En Windows
/// las rutas se comparan con `/` como separador, así que el patrón también:
/// `C:\proyectos\*` y `C:/proyectos/*` valen lo mismo.
fn pattern_text(path: &str, windows: bool) -> String {
    let text = if windows { path.replace('\\', "/") } else { path.to_string() };
    text.trim_end_matches('/').to_string()
}

/// Cada patrón cubre la ruta exacta y todo lo que cuelga de ella.
fn pattern_set(patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let base = pattern_text(&expand_tilde(pattern).to_string_lossy(), cfg!(windows));
        for glob in [base.clone(), format!("{base}/**")] {
            // Windows no distingue mayúsculas en las rutas.
            let compiled = GlobBuilder::new(&glob)
                .literal_separator(true)
                .case_insensitive(cfg!(windows))
                .build()
                .with_context(|| format!("patrón inválido: {pattern}"))?;
            set.add(compiled);
        }
    }
    Ok(set.build()?)
}

impl GroupResolver {
    pub fn new(cfg: &Config, mut overrides: Vec<(PathBuf, String)>) -> Result<Self> {
        overrides.sort_by_key(|(path, _)| std::cmp::Reverse(path.as_os_str().len()));
        let rules = cfg
            .groups
            .iter()
            .map(|g| Ok((g.name.clone(), pattern_set(&g.paths)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(GroupResolver {
            ignore: pattern_set(&cfg.ignore)?,
            rules,
            roots: cfg.roots.iter().map(|r| expand_tilde(r)).collect(),
            overrides,
        })
    }

    /// Grupo de la carpeta, o `None` si está ignorada.
    pub fn resolve(&self, cwd: &Path) -> Option<String> {
        if self.ignore.is_match(cwd) {
            return None;
        }
        if let Some((_, group)) = self.overrides.iter().find(|(path, _)| cwd.starts_with(path)) {
            return Some(group.clone());
        }
        if let Some((name, _)) = self.rules.iter().find(|(_, set)| set.is_match(cwd)) {
            return Some(name.clone());
        }
        for root in &self.roots {
            if let Ok(rest) = cwd.strip_prefix(root)
                && let Some(first) = rest.components().next()
            {
                return Some(first.as_os_str().to_string_lossy().into_owned());
            }
        }
        Some(OTHER.to_string())
    }

    /// Grupos declarados en la configuración, en su orden.
    pub fn declared(&self) -> Vec<String> {
        self.rules.iter().map(|(name, _)| name.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GroupRule;

    fn resolver(overrides: Vec<(PathBuf, String)>) -> GroupResolver {
        let cfg = Config {
            roots: vec!["/p".into()],
            ignore: vec!["/home/u/.cache".into()],
            groups: vec![
                GroupRule { name: "giunti".into(), paths: vec!["/p/work/giunti*".into()] },
                GroupRule {
                    name: "andes".into(),
                    paths: vec!["/p/work/andes-*".into(), "/p/tools".into()],
                },
            ],
            ..Config::default()
        };
        GroupResolver::new(&cfg, overrides).unwrap()
    }

    #[test]
    fn a_windows_pattern_is_read_with_either_separator() {
        assert_eq!(pattern_text(r"C:\proyectos\andes-*\", true), "C:/proyectos/andes-*");
        assert_eq!(pattern_text("C:/proyectos/andes-*", true), "C:/proyectos/andes-*");
        // Fuera de Windows una barra invertida es parte del nombre.
        assert_eq!(pattern_text(r"/p/raro\nombre/", false), r"/p/raro\nombre");
    }

    #[test]
    fn rules_match_folder_and_descendants() {
        let r = resolver(vec![]);
        assert_eq!(r.resolve(Path::new("/p/work/andes-cl")).as_deref(), Some("andes"));
        assert_eq!(r.resolve(Path::new("/p/work/andes-cl/src/deep")).as_deref(), Some("andes"));
        assert_eq!(r.resolve(Path::new("/p/work/giunti-repos")).as_deref(), Some("giunti"));
        assert_eq!(r.resolve(Path::new("/p/work/giuntipsy/x")).as_deref(), Some("giunti"));
        assert_eq!(r.resolve(Path::new("/p/tools")).as_deref(), Some("andes"));
    }

    #[test]
    fn falls_back_to_first_folder_under_root_then_other() {
        let r = resolver(vec![]);
        assert_eq!(r.resolve(Path::new("/p/work/vault")).as_deref(), Some("work"));
        assert_eq!(r.resolve(Path::new("/p/personal/mirror")).as_deref(), Some("personal"));
        assert_eq!(r.resolve(Path::new("/p")).as_deref(), Some(OTHER));
        assert_eq!(r.resolve(Path::new("/elsewhere/x")).as_deref(), Some(OTHER));
    }

    #[test]
    fn ignore_and_overrides() {
        let r = resolver(vec![
            (PathBuf::from("/p/work"), "trabajo".into()),
            (PathBuf::from("/p/work/andes-cl"), "cl".into()),
        ]);
        assert_eq!(r.resolve(Path::new("/home/u/.cache/x/y")), None);
        // La asignación manual más específica gana, y gana a las reglas.
        assert_eq!(r.resolve(Path::new("/p/work/andes-cl/src")).as_deref(), Some("cl"));
        assert_eq!(r.resolve(Path::new("/p/work/giunti-repos")).as_deref(), Some("trabajo"));
        // Un prefijo de texto que no es carpeta padre no cuenta.
        assert_eq!(r.resolve(Path::new("/p/workshop")).as_deref(), Some("workshop"));
    }
}
