//! Dónde abrir una sesión nueva: las carpetas desde las que ya se lanzó
//! alguna, primero las más usadas y como un árbol sencillo, y cualquier otra
//! del disco si se escribe su ruta.

use crate::app::Row;
use std::collections::BTreeMap;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

/// Cuántas carpetas del disco se listan a la vez al escribir una ruta.
const BROWSE_MAX: usize = 200;

/// Una carpeta desde la que se lanzó alguna sesión.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Folder {
    pub path: PathBuf,
    /// Cuántas sesiones se lanzaron desde ahí.
    pub sessions: usize,
    /// La última vez que una de ellas tuvo actividad, en ms desde epoch.
    pub last_active: i64,
}

/// Un renglón de la lista: una carpeta que se puede elegir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub path: PathBuf,
    /// Cómo se escribe en su renglón.
    pub label: String,
    /// De cuántas carpetas de la lista cuelga.
    pub depth: usize,
    /// Sesiones lanzadas desde ahí y cuándo fue la última, si hubo alguna.
    pub used: Option<(usize, i64)>,
    /// Es la carpeta de la sesión desde la que se pidió la nueva.
    pub here: bool,
}

/// Las carpetas de esas sesiones que siguen existiendo.
pub(crate) fn folders(rows: &[Row]) -> Vec<Folder> {
    let mut found: BTreeMap<&Path, (usize, i64)> = BTreeMap::new();
    for row in rows {
        let (sessions, last_active) = found.entry(row.meta.cwd.as_path()).or_default();
        *sessions += 1;
        *last_active = (*last_active).max(row.meta.last_active);
    }
    found
        .into_iter()
        .filter(|(path, _)| path.is_dir())
        .map(|(path, (sessions, last_active))| Folder {
            path: path.to_path_buf(),
            sessions,
            last_active,
        })
        .collect()
}

/// Lo que se ofrece para lo escrito hasta ahora. Sin nada escrito: la
/// carpeta de siempre y, debajo, las conocidas. Con una ruta: lo que hay en
/// el disco. Con otra cosa: las conocidas que casan.
pub(crate) fn entries(folders: &[Folder], here: &Path, input: &str, home: &Path) -> Vec<Entry> {
    let input = input.trim_start();
    if input.is_empty() {
        let first = Entry {
            path: here.to_path_buf(),
            label: short(here, home),
            depth: 0,
            used: used(folders, here),
            here: true,
        };
        return std::iter::once(first).chain(tree(folders, home)).collect();
    }
    browse(folders, input, home).unwrap_or_else(|| matching(folders, input, home))
}

/// Qué se está listando, para decirlo encima de la lista.
pub(crate) fn heading(input: &str, home: &Path) -> &'static str {
    let input = input.trim_start();
    if input.is_empty() {
        "carpetas, primero las más usadas"
    } else if typed_path(input, home).is_absolute() {
        "carpetas en esa ruta"
    } else {
        "carpetas que casan"
    }
}

/// Lo que hay que escribir para ver qué hay dentro de una carpeta.
pub(crate) fn inside(path: &Path, home: &Path) -> String {
    let text = short(path, home);
    if text.ends_with(['/', MAIN_SEPARATOR]) { text } else { format!("{text}{MAIN_SEPARATOR}") }
}

fn used(folders: &[Folder], path: &Path) -> Option<(usize, i64)> {
    folders.iter().find(|folder| folder.path == path).map(|f| (f.sessions, f.last_active))
}

/// La ruta con `~` en vez de la carpeta de la persona.
fn short(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{MAIN_SEPARATOR}{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Lo escrito, leído como ruta: `~` vale por la carpeta de la persona.
fn typed_path(input: &str, home: &Path) -> PathBuf {
    if input == "~" {
        return home.to_path_buf();
    }
    match input.strip_prefix("~/").or_else(|| input.strip_prefix("~\\")) {
        Some(rest) => home.join(rest),
        None => PathBuf::from(input),
    }
}

/// Las carpetas conocidas como un árbol: cada una cuelga de la más cercana
/// de las que la contienen, y las que comparten carpeta madre se juntan bajo
/// ella aunque ahí no se haya lanzado nada. En cada nivel, primero la más
/// usada contando lo que cuelga de ella.
fn tree(folders: &[Folder], home: &Path) -> Vec<Entry> {
    struct Node {
        path: PathBuf,
        used: Option<(usize, i64)>,
        parent: Option<usize>,
        weight: usize,
        last: i64,
    }
    let node = |path: PathBuf, used| Node { path, used, parent: None, weight: 0, last: 0 };
    // La carpeta de la persona y las que la contienen no agrupan: de ellas
    // colgaría casi todo, y dejaría de verse qué se usa más.
    let holds = |path: &Path| !home.starts_with(path);
    let within =
        |path: &Path, other: &Path| holds(other) && path != other && path.starts_with(other);

    let mut nodes: Vec<Node> =
        folders.iter().map(|f| node(f.path.clone(), Some((f.sessions, f.last_active)))).collect();

    // Las que no cuelgan de ninguna otra y son vecinas se juntan.
    let mut neighbours: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for one in &nodes {
        if nodes.iter().any(|other| within(&one.path, &other.path)) {
            continue;
        }
        if let Some(parent) = one.path.parent().filter(|parent| holds(parent)) {
            *neighbours.entry(parent.to_path_buf()).or_default() += 1;
        }
    }
    nodes.extend(
        neighbours.into_iter().filter(|(_, count)| *count >= 2).map(|(path, _)| node(path, None)),
    );

    let depth_of = |path: &Path| path.components().count();
    for index in 0..nodes.len() {
        let parent = (0..nodes.len())
            .filter(|&other| within(&nodes[index].path, &nodes[other].path))
            .max_by_key(|&other| depth_of(&nodes[other].path));
        nodes[index].parent = parent;
    }

    // Lo que pesa cada una: de la más honda hacia arriba, sumando a su madre.
    let mut deepest_first: Vec<usize> = (0..nodes.len()).collect();
    deepest_first.sort_by_key(|&index| std::cmp::Reverse(depth_of(&nodes[index].path)));
    for index in deepest_first {
        let (own, own_last) = nodes[index].used.unwrap_or((0, 0));
        let weight = nodes[index].weight + own;
        let last = nodes[index].last.max(own_last);
        nodes[index].weight = weight;
        nodes[index].last = last;
        if let Some(parent) = nodes[index].parent {
            nodes[parent].weight += weight;
            nodes[parent].last = nodes[parent].last.max(last);
        }
    }

    let mut children: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
    for (index, one) in nodes.iter().enumerate() {
        children.entry(one.parent).or_default().push(index);
    }
    for list in children.values_mut() {
        list.sort_by(|&a, &b| {
            let (a, b) = (&nodes[a], &nodes[b]);
            b.weight.cmp(&a.weight).then(b.last.cmp(&a.last)).then(a.path.cmp(&b.path))
        });
    }

    let mut out = Vec::new();
    let level = |parent: Option<usize>, depth: usize| {
        let list = children.get(&parent).map(Vec::as_slice).unwrap_or_default();
        list.iter().rev().map(move |&index| (index, depth)).collect::<Vec<_>>()
    };
    let mut pending = level(None, 0);
    while let Some((index, depth)) = pending.pop() {
        let one = &nodes[index];
        let under = one.parent.and_then(|parent| one.path.strip_prefix(&nodes[parent].path).ok());
        out.push(Entry {
            path: one.path.clone(),
            label: under.map_or_else(|| short(&one.path, home), |rest| rest.display().to_string()),
            depth,
            used: one.used,
            here: false,
        });
        pending.extend(level(Some(index), depth + 1));
    }
    out
}

/// Las carpetas conocidas cuya ruta contiene todas las palabras escritas,
/// sin distinguir mayúsculas. Primero la más usada.
fn matching(folders: &[Folder], input: &str, home: &Path) -> Vec<Entry> {
    let words: Vec<String> = input.to_lowercase().split_whitespace().map(String::from).collect();
    let mut found: Vec<(&Folder, String)> = folders
        .iter()
        .map(|folder| (folder, short(&folder.path, home)))
        .filter(|(_, text)| {
            let text = text.to_lowercase();
            words.iter().all(|word| text.contains(word.as_str()))
        })
        .collect();
    found.sort_by(|(a, _), (b, _)| {
        b.sessions
            .cmp(&a.sessions)
            .then(b.last_active.cmp(&a.last_active))
            .then(a.path.cmp(&b.path))
    });
    found
        .into_iter()
        .map(|(folder, label)| Entry {
            path: folder.path.clone(),
            label,
            depth: 0,
            used: Some((folder.sessions, folder.last_active)),
            here: false,
        })
        .collect()
}

/// Si lo escrito es una ruta: esa carpeta, si existe, y las que empiezan
/// igual que ella; con la barra al final, lo que hay dentro. Así se llega a
/// cualquier carpeta del disco, se haya usado o no. Las ocultas solo se
/// listan si se empieza a escribir su punto.
fn browse(folders: &[Folder], input: &str, home: &Path) -> Option<Vec<Entry>> {
    let raw = typed_path(input, home);
    if !raw.is_absolute() {
        return None;
    }
    // Sin la barra del final ni los `.` de en medio.
    let clean = |path: PathBuf| -> PathBuf { path.components().collect() };
    // Lo escrito se parte en la carpeta donde mirar y el principio del
    // nombre que se busca en ella. Se parte el texto, no la ruta: en la
    // ruta ya limpia se pierde el punto de quien busca una carpeta oculta.
    let cut = input.rfind(['/', MAIN_SEPARATOR]).map_or(0, |at| at + 1);
    let (head, tail) = input.split_at(cut);
    let typed = (!matches!(tail, "." | "..")).then(|| clean(raw)).filter(|path| path.is_dir());
    let dir = (!head.is_empty()).then(|| clean(typed_path(head, home)));
    let prefix = tail.to_lowercase();

    let mut found = Vec::new();
    if let Some(typed) = &typed {
        found.push(Entry {
            path: typed.clone(),
            label: short(typed, home),
            depth: 0,
            used: used(folders, typed),
            here: false,
        });
    }
    // Lo de dentro cuelga de la carpeta escrita; lo que empieza igual que
    // ella está a su lado.
    let depth = usize::from(tail.is_empty() && typed.is_some());
    let mut listed: Vec<(PathBuf, String)> = dir
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| (entry.path(), entry.file_name().to_string_lossy().into_owned()))
        .filter(|(path, name)| {
            name.to_lowercase().starts_with(&prefix)
                && (prefix.starts_with('.') || !name.starts_with('.'))
                && Some(path) != typed.as_ref()
                && path.is_dir()
        })
        .collect();
    let sessions = |path: &Path| used(folders, path).map_or(0, |(sessions, _)| sessions);
    listed.sort_by(|(a, a_name), (b, b_name)| {
        sessions(b)
            .cmp(&sessions(a))
            .then_with(|| a_name.to_lowercase().cmp(&b_name.to_lowercase()))
    });
    for (path, name) in listed.into_iter().take(BROWSE_MAX) {
        found.push(Entry {
            used: used(folders, &path),
            label: if depth == 1 { name } else { short(&path, home) },
            path,
            depth,
            here: false,
        });
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &str, sessions: usize, last_active: i64) -> Folder {
        Folder { path: PathBuf::from(path), sessions, last_active }
    }

    /// Cada renglón como `sangría + etiqueta`.
    fn shape(entries: &[Entry]) -> Vec<String> {
        entries.iter().map(|e| format!("{}{}", "  ".repeat(e.depth), e.label)).collect()
    }

    #[cfg(unix)]
    #[test]
    fn known_folders_hang_from_the_nearest_one_that_holds_them() {
        let home = Path::new("/home/ana");
        let folders = [
            folder("/home/ana/proyectos", 2, 50),
            folder("/home/ana/proyectos/mando", 9, 90),
            folder("/home/ana/proyectos/mando/crates/mando", 1, 10),
            folder("/home/ana/proyectos/vozgo", 3, 70),
        ];
        assert_eq!(
            shape(&tree(&folders, home)),
            ["~/proyectos", "  mando", "    crates/mando", "  vozgo"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn neighbours_are_gathered_under_their_folder_and_the_most_used_goes_first() {
        let home = Path::new("/home/ana");
        let folders = [
            folder("/home/ana/andes/web", 7, 30),
            folder("/home/ana/andes/api", 20, 80),
            folder("/home/ana/notas", 40, 20),
            folder("/srv/sitio", 1, 99),
        ];
        let found = tree(&folders, home);
        // `andes` no tiene sesiones propias, pero junta a las dos de dentro
        // y pesa lo que ellas: 27, menos que `notas`.
        assert_eq!(shape(&found), ["~/notas", "~/andes", "  api", "  web", "/srv/sitio"]);
        assert_eq!(found[1].used, None);
        assert_eq!(found[2].used, Some((20, 80)));
    }

    #[cfg(unix)]
    #[test]
    fn the_home_folder_is_one_more_and_nothing_hangs_from_it() {
        let home = Path::new("/home/ana");
        let folders = [
            folder("/home/ana", 30, 10),
            folder("/home/ana/uno", 5, 20),
            folder("/home/ana/dos", 4, 30),
        ];
        // Ni cuelgan de `~` ni se juntan bajo ella.
        assert_eq!(shape(&tree(&folders, home)), ["~", "~/uno", "~/dos"]);
    }

    #[cfg(unix)]
    #[test]
    fn with_nothing_typed_the_usual_folder_comes_first() {
        let home = Path::new("/home/ana");
        let folders = [folder("/home/ana/uno", 5, 20), folder("/srv/dos", 9, 30)];
        let found = entries(&folders, Path::new("/home/ana/uno"), "", home);
        assert_eq!(shape(&found), ["~/uno", "/srv/dos", "~/uno"]);
        assert!(found[0].here && found[0].used == Some((5, 20)));
        assert!(!found[1].here && !found[2].here);
        assert_eq!(heading("", home), "carpetas, primero las más usadas");
    }

    #[cfg(unix)]
    #[test]
    fn words_filter_the_known_folders_wherever_they_are_in_the_path() {
        let home = Path::new("/home/ana");
        let folders = [
            folder("/home/ana/andes/web", 7, 30),
            folder("/home/ana/andes/api", 20, 80),
            folder("/srv/web-vieja", 1, 99),
        ];
        let here = Path::new("/home/ana");
        assert_eq!(shape(&entries(&folders, here, "WEB", home)), ["~/andes/web", "/srv/web-vieja"]);
        assert_eq!(shape(&entries(&folders, here, "andes api", home)), ["~/andes/api"]);
        assert!(entries(&folders, here, "nada", home).is_empty());
        assert_eq!(heading("web", home), "carpetas que casan");
    }

    #[test]
    fn a_typed_path_lists_what_is_on_disk_used_or_not() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for name in ["proyectos/alfa", "proyectos/beta", "proyectos/.oculta", "prueba"] {
            std::fs::create_dir_all(home.join(name)).unwrap();
        }
        std::fs::write(home.join("proyectos").join("apunte.txt"), "").unwrap();
        let folders =
            [Folder { path: home.join("proyectos").join("beta"), sessions: 3, last_active: 7 }];
        let paths = |input: &str| -> Vec<PathBuf> {
            entries(&folders, home, input, home).into_iter().map(|entry| entry.path).collect()
        };
        let sep = MAIN_SEPARATOR;

        // Lo que empieza igual, sin distinguir mayúsculas.
        assert_eq!(paths(&format!("~{sep}PR")), [home.join("proyectos"), home.join("prueba")]);
        // La carpeta escrita primero; con la barra, lo de dentro: la usada
        // por delante, y ni archivos ni ocultas.
        let found = entries(&folders, home, &format!("~{sep}proyectos{sep}"), home);
        assert_eq!(
            found.iter().map(|entry| (entry.label.as_str(), entry.depth)).collect::<Vec<_>>(),
            [(format!("~{sep}proyectos").as_str(), 0), ("beta", 1), ("alfa", 1)]
        );
        assert_eq!(found[1].used, Some((3, 7)));
        // Las ocultas, al escribir su punto.
        assert_eq!(
            paths(&format!("~{sep}proyectos{sep}.")),
            [home.join("proyectos").join(".oculta")]
        );
        // Una ruta completa, sin `~`.
        let full = home.join("proyectos").join("al");
        assert_eq!(paths(&full.display().to_string()), [home.join("proyectos").join("alfa")]);
        // Lo que no existe no ofrece nada.
        assert!(paths(&format!("~{sep}no-hay{sep}")).is_empty());
        assert_eq!(heading(&format!("~{sep}pr"), home), "carpetas en esa ruta");
        // Y de una carpeta se pasa a lo de dentro.
        assert_eq!(inside(&home.join("proyectos"), home), format!("~{sep}proyectos{sep}"));
    }
}
