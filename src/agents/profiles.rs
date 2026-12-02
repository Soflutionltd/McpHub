//! « Project skills » : dans chaque projet, Claude Code ne garde que le nom des skills qui n'y
//! servent pas.
//!
//! Claude Code charge au début de chaque conversation le nom et la description de chaque
//! skill, dans un budget ; au-delà il retire lui-même des descriptions, et l'agent choisit
//! mal. Son réglage `skillOverrides` (voir `skill_overrides.rs`) règle la question par projet :
//! `"name-only"` garde le nom listé et retire la description. McpHub n'écrit que cette
//! valeur, jamais `"off"` : aucun skill ne devient inaccessible.
//!
//! Le fichier source est `agents/profiles.json`, écrit à la main ou depuis la page :
//!
//! ```json
//! {
//!   "core": ["commit-helper"],
//!   "families": {
//!     "mobile": { "skills": ["flutter-layout", "store-listing"], "signs": ["flutter"] },
//!     "docs": { "skills": ["release-notes"], "files": ["docs/", "mkdocs.*"] }
//!   },
//!   "projects": {
//!     "/Users/you/Code/demo-app": { "force": ["docs"], "exclude": ["mobile"] }
//!   }
//! }
//! ```
//!
//! - `core` : skills toujours visibles, partout ;
//! - `families` : une famille liste ses skills et ce qui l'active dans un projet, un signe
//!   intégré ([`SIGNS`]) ou un fichier (`files` : chemin relatif, `*` dans un nom, `/` final
//!   pour un dossier) ;
//! - `projects` : par dossier, les familles forcées ou exclues, ou `"off": true` pour que
//!   McpHub laisse ce projet tranquille. Un dossier nommé ici est géré même s'il n'est pas
//!   dans `projects.json`.
//!
//! Un skill qui n'est dans aucune famille ni dans le noyau reste toujours visible. Dans un
//! projet, les skills des familles actives restent visibles (rien n'est écrit pour eux), ceux
//! des autres familles passent en `"name-only"`. Fichier absent : rien n'est posé.
//!
//! La détection ne regarde que la présence de fichiers : rien du projet n'est exécuté, aucun
//! contenu n'est lu. Les fichiers d'une famille (`files`) sont cherchés à la racine du projet
//! (la racine git du dossier quand il y en a une) et dans le dossier déclaré. Les signes
//! intégrés le sont aussi dans les sous-dossiers, jusqu'à [`MAX_SIGN_DEPTH`] niveaux sous la
//! racine (l'application d'un dépôt vit souvent dans `apps/web` ou `mobile`), sans entrer dans
//! un dossier caché, un dossier de [`SKIPPED_FOLDERS`] ni un lien symbolique, et sans lire
//! plus de [`MAX_SIGN_FOLDERS`] dossiers par projet.
//!
//! McpHub n'ajoute et ne retire que ses propres entrées, retenues dans
//! `state/project-skills.json` : une entrée déjà présente, quelle que soit sa valeur,
//! appartient à l'utilisateur. Un fichier suivi par git n'est jamais modifié.

use super::skill_overrides as overrides;
use super::{cost, coverage, enforced, layout};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Nom du fichier source dans le dossier des agents.
pub const SOURCE_FILE: &str = "profiles.json";
const STATE_FILE: &str = "project-skills.json";
const BACKUPS_DIR: &str = "project-skills-backups";
const LOCK_KEY: &str = "project-skills";
/// Chemin du fichier de réglages, relatif à la racine du projet, tel que git le nomme.
const SETTINGS_REL: &str = ".claude/settings.local.json";
const MAX_FAMILY_CHARS: usize = 40;
const MAX_PATTERN_CHARS: usize = 200;
const MAX_PATTERN_PARTS: usize = 4;
/// Niveaux de sous-dossiers où un signe intégré est cherché sous la racine. Les dépôts
/// observés rangent leur application à un ou deux niveaux (`mobile/`, `apps/web/`) ; le
/// troisième couvre un dossier qui regroupe plusieurs de ces dépôts.
pub const MAX_SIGN_DEPTH: usize = 3;
/// Dossiers lus au plus par projet pendant cette recherche. Atteint : ce qui est trouvé est
/// gardé, et le projet dit que sa recherche s'est arrêtée là.
pub const MAX_SIGN_FOLDERS: usize = 1000;
/// Dossiers où la recherche n'entre jamais, en plus des dossiers cachés (nom en `.`) : ce
/// qu'un outil y télécharge ou y construit ne dit rien du projet.
pub const SKIPPED_FOLDERS: &[&str] = &["node_modules", "target", "build", "dist", "vendor", "Pods"];
/// Longueur maximale d'un dossier reçu de la page ou de la ligne de commande.
pub const MAX_FOLDER_CHARS: usize = 1024;

pub const PLUGIN_NOTE: &str = "Plugin skills (plugin:skill) always stay fully listed: Claude Code documents that skillOverrides does not affect them.";
const REAL_COST: &str = "Run /context in a Claude Code session of the project for the real figure.";

/// Ce qu'un projet dit quand la recherche de ses signes s'est arrêtée au plafond.
fn search_stopped_note() -> String {
    format!(
        "The search for signs stopped at {} folders in this project: a sign in a folder it did not reach is missed. Force the family here if one is missing.",
        cost::grouped(MAX_SIGN_FOLDERS)
    )
}

/// Un refus : son code (`invalid`, `not_found`, `not_set_up`, `disabled`, `busy`, `failed`)
/// et son message.
pub type Refusal = (&'static str, String);

// ─── Signes de projet ────────────────────────────────────────────────────

/// Un signe intégré : la présence d'un de ses fichiers dit de quel genre est le projet.
pub struct Sign {
    pub id: &'static str,
    pub label: &'static str,
    pub files: &'static [&'static str],
}

/// Les signes intégrés. Volontairement peu nombreux : un par genre de projet, reconnu à un
/// fichier que ce genre de projet a toujours.
pub const SIGNS: &[Sign] = &[
    Sign {
        id: "flutter",
        label: "Flutter or Dart",
        files: &["pubspec.yaml"],
    },
    Sign {
        id: "sveltekit",
        label: "SvelteKit",
        files: &["svelte.config.*"],
    },
    Sign {
        id: "node",
        label: "Node.js",
        files: &["package.json"],
    },
    Sign {
        id: "rust",
        label: "Rust",
        files: &["Cargo.toml"],
    },
    Sign {
        id: "tauri",
        label: "Tauri",
        files: &["src-tauri/tauri.conf.json"],
    },
    Sign {
        id: "cloudflare",
        label: "Cloudflare Workers or Pages",
        files: &["wrangler.*"],
    },
    Sign {
        id: "supabase",
        label: "Supabase",
        files: &["supabase/"],
    },
    Sign {
        id: "xcode",
        label: "Xcode",
        files: &["*.xcodeproj/", "ios/*.xcodeproj/"],
    },
    Sign {
        id: "gradle",
        label: "Gradle or Android",
        files: &["build.gradle*", "android/build.gradle*"],
    },
    Sign {
        id: "hyperframes",
        label: "HyperFrames",
        files: &["hyperframes.json"],
    },
];

fn sign(id: &str) -> Option<&'static Sign> {
    SIGNS.iter().find(|sign| sign.id == id)
}

/// `name` suit-il `pattern`, où `*` vaut n'importe quelle suite de caractères ?
fn wildcard(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Un motif de fichier est-il acceptable ? Un chemin relatif fait de noms, `*` permis dans un
/// nom, `/` final pour exiger un dossier.
pub fn check_pattern(pattern: &str) -> Result<(), String> {
    let refused = || {
        format!(
            "\"{}\" is not a file pattern: use a relative path of at most {} names, where * stands for any characters in one name and a final / asks for a folder.",
            pattern.chars().take(60).collect::<String>(),
            MAX_PATTERN_PARTS
        )
    };
    let path = pattern.strip_suffix('/').unwrap_or(pattern);
    let parts: Vec<&str> = path.split('/').collect();
    let part_ok = |part: &&str| {
        !part.is_empty() && *part != "." && *part != ".." && !part.chars().all(|c| c == '*')
    };
    if pattern.chars().count() > MAX_PATTERN_CHARS
        || pattern.chars().any(|c| c.is_control() || c == '\\')
        || parts.len() > MAX_PATTERN_PARTS
        || !parts.iter().all(part_ok)
        || Path::new(path).is_absolute()
    {
        return Err(refused());
    }
    Ok(())
}

/// Le premier chemin de `dir` (relatif, dans l'ordre des noms) que `pattern` désigne. Seule
/// l'existence est regardée, jamais le contenu d'un fichier.
fn first_match(dir: &Path, pattern: &str) -> Option<String> {
    matching(dir, pattern, true)
}

/// Comme [`first_match`] ; sans `follow`, un lien symbolique n'est jamais suivi : il ne vaut
/// pas un dossier, et rien n'est cherché derrière lui.
fn matching(dir: &Path, pattern: &str, follow: bool) -> Option<String> {
    fn walk(dir: &Path, parts: &[&str], wants_dir: bool, follow: bool) -> Option<Vec<String>> {
        let (part, rest) = parts.split_first()?;
        let names: Vec<String> = if part.contains('*') {
            let mut found: Vec<String> = std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| wildcard(part, name))
                .collect();
            found.sort();
            found
        } else {
            vec![part.to_string()]
        };
        for name in names {
            let path = dir.join(&name);
            let meta = if follow {
                std::fs::metadata(&path)
            } else {
                std::fs::symlink_metadata(&path)
            };
            let Ok(meta) = meta else {
                continue;
            };
            if rest.is_empty() {
                if !wants_dir || meta.is_dir() {
                    return Some(vec![name]);
                }
            } else if meta.is_dir() {
                if let Some(mut tail) = walk(&path, rest, wants_dir, follow) {
                    tail.insert(0, name);
                    return Some(tail);
                }
            }
        }
        None
    }
    let wants_dir = pattern.ends_with('/');
    let parts: Vec<&str> = pattern.trim_end_matches('/').split('/').collect();
    walk(dir, &parts, wants_dir, follow)
        .map(|found| found.join("/") + if wants_dir { "/" } else { "" })
}

/// Ce que la recherche des signes dans les sous-dossiers d'un projet a rendu.
#[derive(Debug, Clone, Default, PartialEq)]
struct Search {
    /// Par signe trouvé, son chemin relatif à la racine.
    found: BTreeMap<&'static str, String>,
    /// Dossiers lus.
    folders: usize,
    /// Arrêtée à `max_folders` avant d'avoir tout lu.
    stopped: bool,
}

/// Cherche les signes `wanted` dans les sous-dossiers de `root`, niveau par niveau et dans
/// l'ordre des noms : le chemin le plus proche de la racine l'emporte, et la raison donnée ne
/// change pas d'une passe à l'autre. La racine elle-même n'est pas regardée ici
/// ([`first_match`] s'en charge). Seuls des noms sont lus : un `read_dir` par dossier, jamais
/// le contenu d'un fichier, jamais derrière un lien symbolique.
fn search_below(
    root: &Path,
    wanted: &[&'static Sign],
    max_depth: usize,
    max_folders: usize,
) -> Search {
    let mut search = Search::default();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), String::new(), 0)]);
    while search.found.len() < wanted.len() {
        let Some((dir, rel, depth)) = queue.pop_front() else {
            break;
        };
        if search.folders == max_folders {
            search.stopped = true;
            break;
        }
        search.folders += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        // `file_type` ne suit pas les liens : un lien vers un dossier n'est pas un dossier.
        let mut names: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|entry| {
                let is_dir = entry.file_type().ok()?.is_dir();
                Some((entry.file_name().to_string_lossy().into_owned(), is_dir))
            })
            .collect();
        names.sort();
        if depth > 0 {
            for sign in wanted {
                if search.found.contains_key(sign.id) {
                    continue;
                }
                // Les noms déjà lus écartent presque tous les motifs sans rien demander au disque.
                let found = sign.files.iter().find_map(|pattern| {
                    let first = pattern.split('/').next().unwrap_or_default();
                    names
                        .iter()
                        .any(|(name, _)| wildcard(first, name))
                        .then(|| matching(&dir, pattern, false))
                        .flatten()
                });
                if let Some(found) = found {
                    search.found.insert(sign.id, format!("{}/{}", rel, found));
                }
            }
        }
        if depth < max_depth {
            for (name, is_dir) in names {
                if is_dir && !name.starts_with('.') && !SKIPPED_FOLDERS.contains(&name.as_str()) {
                    let below = if rel.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", rel, name)
                    };
                    queue.push_back((dir.join(&name), below, depth + 1));
                }
            }
        }
    }
    search
}

// ─── Fichier source ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Family {
    pub name: String,
    pub skills: Vec<String>,
    /// Signes intégrés qui activent la famille.
    pub signs: Vec<String>,
    /// Fichiers ou motifs qui l'activent aussi.
    pub files: Vec<String>,
}

/// La surcharge d'un projet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectRule {
    pub force: Vec<String>,
    pub exclude: Vec<String>,
    /// McpHub laisse ce projet tranquille.
    pub off: bool,
}

/// Le fichier source : le document entier, le noyau, les familles et les surcharges par
/// dossier, dans l'ordre du fichier.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profiles {
    doc: Map<String, Value>,
    pub core: Vec<String>,
    pub families: Vec<Family>,
    pub projects: Vec<(String, ProjectRule)>,
}

pub fn source_path(agents: &Path) -> PathBuf {
    agents.join(SOURCE_FILE)
}

/// Un nom de famille : lettres, chiffres, `-` et `_`.
pub fn valid_family_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FAMILY_CHARS
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn strings(value: Option<&Value>, what: &str) -> Result<Vec<String>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(String::from))
            .collect::<Option<Vec<String>>>()
            .ok_or_else(|| format!("{} must be a list of strings", what)),
        Some(_) => Err(format!("{} must be a list of strings", what)),
    }
}

fn parse(doc: Map<String, Value>) -> Result<Profiles, String> {
    let core = strings(doc.get("core"), "core")?;
    let mut families = Vec::new();
    match doc.get("families") {
        None => {}
        Some(Value::Object(listed)) => {
            for (name, family) in listed {
                if !valid_family_name(name) {
                    return Err(format!(
                        "family name \"{}\" must be letters, digits, - and _ ({} at most)",
                        name, MAX_FAMILY_CHARS
                    ));
                }
                let Some(fields) = family.as_object() else {
                    return Err(format!("families.{} must be an object", name));
                };
                let family = Family {
                    name: name.clone(),
                    skills: strings(fields.get("skills"), &format!("families.{}.skills", name))?,
                    signs: strings(fields.get("signs"), &format!("families.{}.signs", name))?,
                    files: strings(fields.get("files"), &format!("families.{}.files", name))?,
                };
                if let Some(unknown) = family.signs.iter().find(|id| sign(id).is_none()) {
                    return Err(format!(
                        "families.{}.signs names \"{}\", which is not a built-in sign ({}). Name a file in \"files\" instead.",
                        name,
                        unknown,
                        SIGNS.iter().map(|sign| sign.id).collect::<Vec<_>>().join(", ")
                    ));
                }
                for pattern in &family.files {
                    check_pattern(pattern)
                        .map_err(|what| format!("families.{}.files: {}", name, what))?;
                }
                families.push(family);
            }
        }
        Some(_) => return Err("families must be an object, one entry per family".into()),
    }
    let mut projects = Vec::new();
    match doc.get("projects") {
        None => {}
        Some(Value::Object(listed)) => {
            for (folder, rule) in listed {
                let Some(fields) = rule.as_object() else {
                    return Err(format!("projects.\"{}\" must be an object", folder));
                };
                let off = match fields.get("off") {
                    None => false,
                    Some(Value::Bool(off)) => *off,
                    Some(_) => {
                        return Err(format!("projects.\"{}\".off must be true or false", folder))
                    }
                };
                let rule = ProjectRule {
                    force: strings(
                        fields.get("force"),
                        &format!("projects.\"{}\".force", folder),
                    )?,
                    exclude: strings(
                        fields.get("exclude"),
                        &format!("projects.\"{}\".exclude", folder),
                    )?,
                    off,
                };
                let known = |name: &String| families.iter().any(|family| family.name == *name);
                if let Some(unknown) = rule.force.iter().chain(&rule.exclude).find(|n| !known(n)) {
                    return Err(format!(
                        "projects.\"{}\" names the family \"{}\", which does not exist",
                        folder, unknown
                    ));
                }
                projects.push((folder.clone(), rule));
            }
        }
        Some(_) => return Err("projects must be an object, one entry per folder".into()),
    }
    Ok(Profiles {
        doc,
        core,
        families,
        projects,
    })
}

/// Lit le fichier source de `agents`. Absent : `None`, et rien n'est alors posé. Illisible ou
/// d'une forme inattendue : une erreur, et rien n'est alors posé ni retiré.
pub fn read(agents: &Path) -> Result<Option<Profiles>, String> {
    let path = source_path(agents);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let wrong = |what: String| format!("{}: {}", path.display(), what);
    let doc = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Err(wrong("must be a JSON object".into())),
        Err(e) => return Err(wrong(format!("not valid JSON ({})", e))),
    };
    parse(doc).map(Some).map_err(wrong)
}

/// Pose la liste `names` sous `key`, ou retire la clé quand elle est vide.
fn set_list(fields: &mut Map<String, Value>, key: &str, names: &[String]) {
    if names.is_empty() {
        fields.remove(key);
    } else {
        fields.insert(key.into(), json!(names));
    }
}

/// L'objet `name` de la section `section` du document, tel que l'utilisateur l'a écrit.
fn written(doc: &Map<String, Value>, section: &str, name: &str) -> Map<String, Value> {
    doc.get(section)
        .and_then(|listed| listed.get(name))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Écrit le fichier source. Les clés que McpHub ne connaît pas restent, à la racine comme
/// dans une famille ou dans la surcharge d'un projet.
fn store(agents: &Path, profiles: &Profiles) -> Result<(), String> {
    let mut doc = profiles.doc.clone();
    if !profiles.core.is_empty() || doc.contains_key("core") {
        doc.insert("core".into(), json!(profiles.core));
    }
    let families: Map<String, Value> = profiles
        .families
        .iter()
        .map(|family| {
            let mut fields = written(&profiles.doc, "families", &family.name);
            fields.insert("skills".into(), json!(family.skills));
            set_list(&mut fields, "signs", &family.signs);
            set_list(&mut fields, "files", &family.files);
            (family.name.clone(), Value::Object(fields))
        })
        .collect();
    if !families.is_empty() || doc.contains_key("families") {
        doc.insert("families".into(), Value::Object(families));
    }
    let projects: Map<String, Value> = profiles
        .projects
        .iter()
        .map(|(folder, rule)| {
            let mut fields = written(&profiles.doc, "projects", folder);
            set_list(&mut fields, "force", &rule.force);
            set_list(&mut fields, "exclude", &rule.exclude);
            if rule.off {
                fields.insert("off".into(), json!(true));
            } else {
                fields.remove("off");
            }
            (folder.clone(), Value::Object(fields))
        })
        .collect();
    if projects.is_empty() {
        doc.remove("projects");
    } else {
        doc.insert("projects".into(), Value::Object(projects));
    }
    let rendered = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    super::sync::write_if_changed(&source_path(agents), &rendered).map(|_| ())
}

// ─── Projets ─────────────────────────────────────────────────────────────

/// Le réglage `agents.projectSkills` de `config.json`, faux tant qu'il n'y est pas écrit
/// `true`. Relu à chaque passe : l'interrupteur de la page agit sans redémarrer.
pub fn enabled() -> bool {
    let config = std::fs::read_to_string(crate::instance::hub_dir().join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    config.and_then(|config| config.pointer("/settings/agents/projectSkills").cloned())
        == Some(json!(true))
}

/// `projects.json`, comme le démon et le client le trouvent.
fn projects_path() -> PathBuf {
    match std::env::var("MCPHUB_PROJECTS") {
        Ok(path) if !path.is_empty() => PathBuf::from(path),
        _ => crate::instance::hub_dir().join("projects.json"),
    }
}

/// Les dossiers (`workspaces`) des projets de `projects.json`, avec le nom de leur projet.
/// Fichier absent : aucun. Illisible : une erreur, et aucun projet n'est alors dit sorti de
/// la liste.
fn known_workspaces() -> Result<Vec<(String, PathBuf)>, String> {
    let path = projects_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: not valid JSON ({})", path.display(), e))?;
    let mut out = Vec::new();
    for (name, project) in doc["projects"].as_object().into_iter().flatten() {
        for folder in project["workspaces"].as_array().into_iter().flatten() {
            if let Some(folder) = folder.as_str().filter(|folder| !folder.is_empty()) {
                out.push((name.clone(), PathBuf::from(folder)));
            }
        }
    }
    Ok(out)
}

/// `~/x` dans le dossier personnel, sinon le chemin tel quel.
fn expand(folder: &str) -> PathBuf {
    match (folder.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(folder),
    }
}

/// La racine du projet de `folder` : sa racine git (le plus proche dossier parent qui porte
/// `.git`) quand il y en a une, sinon le dossier lui-même. Jamais le dossier personnel ni un
/// dossier au-dessus : un dépôt git posé là ne fait pas de tout le disque un projet.
pub fn project_root(folder: &Path) -> Result<PathBuf, String> {
    if !folder.is_absolute() {
        return Err(format!("{} is not an absolute path", folder.display()));
    }
    let folder = folder
        .canonicalize()
        .ok()
        .filter(|folder| folder.is_dir())
        .ok_or_else(|| format!("{} is not a folder on this machine", folder.display()))?;
    let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
    let above_home = |dir: &Path| home.as_ref().is_some_and(|home| home.starts_with(dir));
    if above_home(&folder) || folder.parent().is_none() {
        return Err(format!(
            "{} is your home folder or above it: name a project folder",
            folder.display()
        ));
    }
    let root = folder
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .filter(|dir| !above_home(dir));
    Ok(root.unwrap_or(&folder).to_path_buf())
}

/// Un projet à gérer : sa racine, les dossiers déclarés qui y mènent et sa surcharge.
#[derive(Debug, Clone, Default)]
struct Target {
    root: PathBuf,
    folders: Vec<PathBuf>,
    /// Noms des projets de `projects.json` qui y mènent.
    names: Vec<String>,
    /// Nommé dans `projects` du fichier source.
    explicit: bool,
    rule: ProjectRule,
}

/// Les projets à gérer, ceux dont le dossier pose problème, et l'erreur de `projects.json`.
struct Targets {
    list: Vec<Target>,
    problems: Vec<(String, String)>,
    known_error: Option<String>,
}

fn targets(profiles: &Profiles) -> Targets {
    let (known, known_error) = match known_workspaces() {
        Ok(known) => (known, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let mut list: Vec<Target> = Vec::new();
    let mut problems = Vec::new();
    fn at(root: PathBuf, list: &mut Vec<Target>) -> usize {
        match list.iter().position(|target| target.root == root) {
            Some(index) => index,
            None => {
                list.push(Target {
                    root,
                    ..Target::default()
                });
                list.len() - 1
            }
        }
    }
    for (name, folder) in known {
        match project_root(&folder) {
            Ok(root) => {
                let folder = folder.canonicalize().unwrap_or(folder);
                let target = at(root, &mut list);
                let target = &mut list[target];
                if !target.folders.contains(&folder) {
                    target.folders.push(folder);
                }
                if !target.names.contains(&name) {
                    target.names.push(name);
                }
            }
            Err(problem) => problems.push((folder.display().to_string(), problem)),
        }
    }
    for (folder, rule) in &profiles.projects {
        let path = expand(folder);
        match project_root(&path) {
            Ok(root) => {
                let folder = path.canonicalize().unwrap_or(path);
                let target = at(root, &mut list);
                let target = &mut list[target];
                if !target.folders.contains(&folder) {
                    target.folders.push(folder);
                }
                target.explicit = true;
                target.rule = rule.clone();
            }
            Err(problem) => problems.push((folder.clone(), problem)),
        }
    }
    list.sort_by(|a, b| a.root.cmp(&b.root));
    Targets {
        list,
        problems,
        known_error,
    }
}

// ─── Décision ────────────────────────────────────────────────────────────

/// Un skill que Claude Code liste et que `skillOverrides` peut réduire à son nom.
#[derive(Debug, Clone, PartialEq)]
struct Listed {
    name: String,
    origin: String,
    /// Nom et description, comme la liste les porte.
    full_bytes: usize,
    name_bytes: usize,
}

/// Les skills que `skillOverrides` peut réduire, et les octets de la liste qu'il ne change
/// pas (skills de plugins).
fn listed_skills(agents: &Path, home: Option<&Path>) -> (Vec<Listed>, usize) {
    let mut fixed = 0;
    let mut out: Vec<Listed> = Vec::new();
    for skill in cost::skill_costs(agents, home) {
        if !skill.listed_in_claude_code {
            continue;
        }
        if skill.origin.starts_with("plugin:") || skill.name.contains(':') {
            fixed += skill.claude_code.bytes;
        } else if !out.iter().any(|known| known.name == skill.name) {
            out.push(Listed {
                full_bytes: skill.claude_code.bytes,
                name_bytes: skill.name.len(),
                name: skill.name,
                origin: skill.origin,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    (out, fixed)
}

/// Ce que McpHub décide pour un projet.
#[derive(Debug, Clone, Default, PartialEq)]
struct Decision {
    /// Familles actives, avec la raison : le fichier trouvé, ou `forced`.
    active: Vec<(String, String)>,
    /// Familles détectées mais exclues par la surcharge du projet.
    excluded: Vec<String>,
    visible: Vec<String>,
    reduced: Vec<String>,
    /// La recherche des signes dans les sous-dossiers : dossiers lus, et arrêt au plafond.
    folders_searched: usize,
    search_stopped: bool,
}

/// Le fichier qui active `family` dans `dirs`, s'il y en a un : relatif à la racine.
fn detected(family: &Family, root: &Path, dirs: &[PathBuf]) -> Option<String> {
    let patterns = family
        .signs
        .iter()
        .filter_map(|id| sign(id))
        .flat_map(|sign| sign.files.iter().copied())
        .chain(family.files.iter().map(String::as_str));
    for pattern in patterns {
        for dir in dirs {
            if let Some(found) = first_match(dir, pattern) {
                let below = dir
                    .strip_prefix(root)
                    .ok()
                    .filter(|rel| !rel.as_os_str().is_empty());
                return Some(match below {
                    Some(rel) => format!("{}/{}", rel.display(), found),
                    None => found,
                });
            }
        }
    }
    None
}

fn decide(profiles: &Profiles, target: &Target, skills: &[Listed]) -> Decision {
    let mut dirs = vec![target.root.clone()];
    dirs.extend(
        target
            .folders
            .iter()
            .filter(|dir| **dir != target.root)
            .cloned(),
    );
    let mut found: Vec<Option<String>> = profiles
        .families
        .iter()
        .map(|family| detected(family, &target.root, &dirs))
        .collect();
    // Les signes des familles que rien n'active à la racine sont cherchés plus bas.
    let mut wanted: Vec<&'static Sign> = Vec::new();
    for (family, found) in profiles.families.iter().zip(&found) {
        if found.is_none() {
            for sign in family.signs.iter().filter_map(|id| sign(id)) {
                if !wanted.iter().any(|known| known.id == sign.id) {
                    wanted.push(sign);
                }
            }
        }
    }
    let search = search_below(&target.root, &wanted, MAX_SIGN_DEPTH, MAX_SIGN_FOLDERS);
    let mut decision = Decision {
        folders_searched: search.folders,
        search_stopped: search.stopped,
        ..Decision::default()
    };
    for (family, found) in profiles.families.iter().zip(&mut found) {
        let found = found.take().or_else(|| {
            let below = |id: &String| search.found.get(id.as_str()).cloned();
            family.signs.iter().find_map(below)
        });
        if target.rule.exclude.contains(&family.name) {
            if found.is_some() {
                decision.excluded.push(family.name.clone());
            }
        } else if target.rule.force.contains(&family.name) {
            decision.active.push((family.name.clone(), "forced".into()));
        } else if let Some(found) = found {
            decision.active.push((family.name.clone(), found));
        }
    }
    for skill in skills {
        let name = &skill.name;
        let families: Vec<&Family> = profiles
            .families
            .iter()
            .filter(|family| family.skills.contains(name))
            .collect();
        let wanted = families.iter().any(|family| {
            decision
                .active
                .iter()
                .any(|(active, _)| *active == family.name)
        });
        if profiles.core.contains(name)
            || families.is_empty()
            || wanted
            || !overrides::writable_name(name)
        {
            decision.visible.push(name.clone());
        } else {
            decision.reduced.push(name.clone());
        }
    }
    decision
}

/// Jetons estimés de la liste des skills de Claude Code, avant et après la décision.
fn listing_tokens(skills: &[Listed], fixed: usize, reduced: &[String]) -> (usize, usize) {
    let before: usize = fixed + skills.iter().map(|skill| skill.full_bytes).sum::<usize>();
    let after: usize = fixed
        + skills
            .iter()
            .map(|skill| {
                if reduced.contains(&skill.name) {
                    skill.name_bytes
                } else {
                    skill.full_bytes
                }
            })
            .sum::<usize>();
    (
        cost::estimated_tokens(before),
        cost::estimated_tokens(after),
    )
}

// ─── État ────────────────────────────────────────────────────────────────

/// Ce que la pose a dû créer dans le projet, du moins au plus : le retrait de la dernière
/// entrée le défait.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Created {
    #[default]
    Nothing,
    /// La clé `skillOverrides`.
    Key,
    /// Le fichier entier.
    File,
}

impl Created {
    fn is_nothing(&self) -> bool {
        *self == Created::Nothing
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Ce que McpHub retient d'un projet : ses entrées, ce qu'il a créé pour elles, et son
/// dernier refus.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct Kept {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Created::is_nothing")]
    created: Created,
    /// Le dossier `.claude` n'existait pas.
    #[serde(default, skip_serializing_if = "is_false")]
    created_dir: bool,
    /// Pourquoi la dernière passe n'a pas écrit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct State {
    #[serde(default)]
    projects: BTreeMap<String, Kept>,
}

fn state_path() -> Result<PathBuf, String> {
    layout::path(layout::Area::State, STATE_FILE)
        .ok_or_else(|| "Cannot find where McpHub keeps its state".to_string())
}

/// L'état. Illisible : une erreur, et rien n'est alors posé ni retiré (McpHub ne saurait plus
/// dire quelles entrées sont les siennes).
fn read_state() -> Result<State, String> {
    let path = state_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("{}: not valid ({}): nothing is changed", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!("{}: {}", path.display(), e)),
    }
}

fn write_state(state: &State) -> Result<(), String> {
    let path = state_path()?;
    let rendered = serde_json::to_string_pretty(state).map_err(|e| e.to_string())? + "\n";
    super::sync::write_if_changed(&path, &rendered).map(|_| ())
}

// ─── Git ─────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Tracking {
    /// Hors de tout dépôt git.
    NoRepo,
    /// Suivi par git : jamais modifié.
    Tracked,
    Ignored,
    /// Ni suivi ni ignoré : à ajouter à `.git/info/exclude`.
    Untracked,
}

fn run_git(root: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            format!(
                "git could not be run in {} ({}): not modified",
                root.display(),
                e
            )
        })?;
    Ok((
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
    ))
}

fn git_doubt(root: &Path, command: &str) -> String {
    format!(
        "git {} failed in {}, so McpHub cannot tell whether {} is versioned: not modified",
        command,
        root.display(),
        SETTINGS_REL
    )
}

/// Où en est le fichier de réglages de `root` pour git.
fn tracking(root: &Path) -> Result<Tracking, String> {
    if !root.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(Tracking::NoRepo);
    }
    match run_git(root, &["ls-files", "--error-unmatch", "--", SETTINGS_REL])?.0 {
        Some(0) => return Ok(Tracking::Tracked),
        Some(1) => {}
        _ => return Err(git_doubt(root, "ls-files")),
    }
    match run_git(root, &["check-ignore", "-q", "--", SETTINGS_REL])?.0 {
        Some(0) => Ok(Tracking::Ignored),
        Some(1) => Ok(Tracking::Untracked),
        _ => Err(git_doubt(root, "check-ignore")),
    }
}

/// Ajoute le fichier de réglages de `root` à `.git/info/exclude` : local au dépôt, jamais
/// commité. Rend le chemin du fichier d'exclusion.
fn exclude_locally(root: &Path) -> Result<PathBuf, String> {
    let (code, file) = run_git(root, &["rev-parse", "--git-path", "info/exclude"])?;
    let (prefix_code, prefix) = run_git(root, &["rev-parse", "--show-prefix"])?;
    if code != Some(0) || prefix_code != Some(0) || file.is_empty() {
        return Err(git_doubt(root, "rev-parse"));
    }
    let file = root.join(file);
    // Un dossier du chemin peut porter un caractère de motif : il est pris au pied de la lettre.
    let mut literal = String::new();
    for c in prefix.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            literal.push('\\');
        }
        literal.push(c);
    }
    let line = format!("/{}{}", literal, SETTINGS_REL);
    let current = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {}", file.display(), e)),
    };
    if !current.lines().any(|known| known.trim() == line) {
        let gap = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        super::sync::write_if_changed(&file, &format!("{}{}{}\n", current, gap, line))?;
    }
    Ok(file)
}

// ─── Écriture dans un projet ─────────────────────────────────────────────

/// Ce qu'une passe a fait, ou ferait, dans un projet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Change {
    pub root: String,
    pub file: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Skills que McpHub aurait réduits, déjà réglés par l'utilisateur : laissés tels quels.
    pub kept: Vec<String>,
    pub refused: Option<String>,
    pub notes: Vec<String>,
}

impl Change {
    pub fn changed(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }

    fn value(&self) -> Value {
        json!({
            "root": self.root,
            "file": self.file,
            "added": self.added,
            "removed": self.removed,
            "kept": self.kept,
            "refused": self.refused,
            "notes": self.notes,
            "changed": self.changed(),
        })
    }
}

/// Ce qu'il y a à ajouter et à retirer dans le fichier d'un projet, sans rien écrire ni
/// lancer : les entrées voulues absentes du fichier, et celles de McpHub qui ne sont plus
/// voulues.
struct Diff {
    /// Texte du fichier, `None` quand il n'existe pas.
    original: Option<String>,
    /// Entrées de McpHub encore dans le fichier, à leur valeur.
    ours: BTreeSet<String>,
    add: Vec<String>,
    remove: Vec<String>,
    kept: Vec<String>,
}

fn diff(root: &Path, desired: &BTreeSet<String>, kept: &Kept) -> Result<Diff, String> {
    let read = overrides::read(&overrides::settings_path(root))?;
    let (original, present) = match read {
        Some((text, present)) => (Some(text), present),
        None => (None, Map::new()),
    };
    // Une entrée dont l'utilisateur a changé la valeur est devenue la sienne.
    let ours: BTreeSet<String> = kept
        .entries
        .iter()
        .filter(|name| present.get(*name) == Some(&json!(overrides::NAME_ONLY)))
        .cloned()
        .collect();
    Ok(Diff {
        add: desired
            .iter()
            .filter(|name| !present.contains_key(*name))
            .cloned()
            .collect(),
        remove: ours.difference(desired).cloned().collect(),
        kept: desired
            .iter()
            .filter(|name| present.contains_key(*name) && !ours.contains(*name))
            .cloned()
            .collect(),
        original,
        ours,
    })
}

fn backup_prefix(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.to_string_lossy().as_bytes());
    let short: String = digest
        .iter()
        .take(6)
        .map(|b| format!("{:02x}", b))
        .collect();
    format!("{}-", short)
}

/// Amène le fichier de réglages de `root` à porter les entrées `desired` de McpHub, sans
/// toucher à celles de l'utilisateur ni au reste. `dry_run` : dit ce qui serait fait.
fn apply_one(root: &Path, desired: &BTreeSet<String>, kept: &mut Kept, dry_run: bool) -> Change {
    let file = overrides::settings_path(root);
    let mut change = Change {
        root: root.display().to_string(),
        file: file.display().to_string(),
        ..Change::default()
    };
    let result = write_one(root, &file, desired, kept, dry_run, &mut change);
    if let Err(refusal) = &result {
        change.added.clear();
        change.removed.clear();
        change.refused = Some(refusal.clone());
    }
    if !dry_run {
        kept.refused = result.err();
    }
    change
}

fn write_one(
    root: &Path,
    file: &Path,
    desired: &BTreeSet<String>,
    kept: &mut Kept,
    dry_run: bool,
    change: &mut Change,
) -> Result<(), String> {
    let found = diff(root, desired, kept)?;
    change.kept = found.kept.clone();
    if found.add.is_empty() && found.remove.is_empty() {
        if !dry_run {
            kept.entries = found.ours.into_iter().collect();
        }
        return Ok(());
    }
    let tracking = tracking(root)?;
    if tracking == Tracking::Tracked {
        return Err(format!(
            "{} is tracked by git in this repository, and McpHub never edits a versioned file. Stop tracking it (git rm --cached {}) or set skillOverrides there by hand.",
            file.display(),
            SETTINGS_REL
        ));
    }
    let base = found.original.as_deref().unwrap_or("{}\n");
    let (added, created_key) =
        overrides::add(base, &found.add).map_err(|what| format!("{} {}", file.display(), what))?;
    // Plus aucune entrée de McpHub dans le fichier : rien de ce qu'il avait créé n'y reste.
    let (previous, previous_dir) = if found.ours.is_empty() {
        (Created::Nothing, false)
    } else {
        (kept.created, kept.created_dir)
    };
    let created = previous.max(match (&found.original, created_key) {
        (None, _) => Created::File,
        (Some(_), true) => Created::Key,
        (Some(_), false) => Created::Nothing,
    });
    let after = overrides::remove(&added, &found.remove, created >= Created::Key)
        .map_err(|what| format!("{} {}", file.display(), what))?;
    let emptied =
        created == Created::File && serde_json::from_str::<Value>(&after).ok() == Some(json!({}));
    let exclude = !found.add.is_empty() && tracking == Tracking::Untracked;
    change.added = found.add.clone();
    change.removed = found.remove.clone();
    if exclude {
        change.notes.push(format!(
            "{} is neither tracked nor ignored by git: McpHub adds it to .git/info/exclude (local to this clone, never committed) so that it does not show up in git status.",
            SETTINGS_REL
        ));
    }
    if dry_run {
        return Ok(());
    }
    // Première modification d'un fichier que McpHub n'a pas créé : une copie en est gardée.
    if found.original.is_some() && found.ours.is_empty() {
        if let Some(copy) = enforced::backup_in(BACKUPS_DIR, file, (&backup_prefix(root), "json"))?
        {
            change
                .notes
                .push(format!("Copy of the file as it was: {}", copy.display()));
        }
    }
    if exclude {
        exclude_locally(root)?;
    }
    if emptied {
        // Le fichier n'existait que pour porter les entrées de McpHub.
        if std::fs::read_to_string(file).ok() != found.original {
            return Err(format!(
                "{} changed while it was being edited: not modified, the next pass tries again",
                file.display()
            ));
        }
        std::fs::remove_file(file).map_err(|e| format!("{}: {}", file.display(), e))?;
        if previous_dir {
            if let Some(dir) = file.parent() {
                // Échoue quand le dossier porte autre chose : il reste alors.
                let _ = std::fs::remove_dir(dir);
            }
        }
        *kept = Kept::default();
        return Ok(());
    }
    let created_dir = found.original.is_none() && !file.parent().is_some_and(Path::is_dir);
    enforced::write_settings(file, found.original.as_deref(), &after)?;
    let mut entries: BTreeSet<String> = found.ours;
    entries.retain(|name| !found.remove.contains(name));
    entries.extend(found.add);
    kept.entries = entries.into_iter().collect();
    if kept.entries.is_empty() {
        // Ce qui reste appartient à l'utilisateur : plus rien n'est à défaire.
        kept.created = Created::Nothing;
        kept.created_dir = false;
    } else {
        kept.created = created;
        kept.created_dir = previous_dir || created_dir;
    }
    Ok(())
}

// ─── Passes ──────────────────────────────────────────────────────────────

/// Les entrées voulues dans un projet : les skills réduits, rien quand le projet est laissé
/// tranquille.
fn desired(profiles: &Profiles, target: &Target, skills: &[Listed]) -> BTreeSet<String> {
    if target.rule.off {
        return BTreeSet::new();
    }
    decide(profiles, target, skills)
        .reduced
        .into_iter()
        .collect()
}

fn agents_dir() -> Result<PathBuf, Refusal> {
    super::agents_dir().ok_or(("failed", "Cannot find home directory".to_string()))
}

/// Une passe seule à la fois sur l'état des projets.
fn alone<T>(action: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    let _lock = super::UpdatesLock::path(LOCK_KEY)
        .and_then(super::UpdatesLock::try_acquire_at)
        .ok_or((
            "busy",
            "Another pass on project skills is running: try again in a moment.".to_string(),
        ))?;
    action()
}

/// Note l'état dès qu'un fichier a changé : une passe interrompue ensuite n'oublie pas les
/// entrées qu'elle vient de poser, que McpHub prendrait sinon pour celles de l'utilisateur.
fn remember(state: &State, change: &Change, dry_run: bool) -> Result<(), Refusal> {
    if dry_run || !change.changed() {
        return Ok(());
    }
    write_state(state).map_err(|error| ("failed", error))
}

fn finish(state: &mut State, before: &State, dry_run: bool) -> Result<(), Refusal> {
    state
        .projects
        .retain(|_, kept| !kept.entries.is_empty() || kept.refused.is_some());
    if !dry_run && state != before {
        write_state(state).map_err(|error| ("failed", error))?;
    }
    Ok(())
}

fn pass_value(changes: &[Change], dry_run: bool, notes: Vec<String>) -> Value {
    json!({
        "ok": changes.iter().all(|change| change.refused.is_none()),
        "dry_run": dry_run,
        "enabled": enabled(),
        "changed": changes.iter().filter(|change| change.changed()).count(),
        "projects": changes.iter().map(Change::value).collect::<Vec<_>>(),
        "notes": notes,
    })
}

/// Applique les familles aux projets connus, ou au seul projet de `only`. Un projet sorti de
/// la liste, ou un fichier source absent, perd les entrées de McpHub. Rien n'est écrit quand
/// rien ne change.
pub fn apply(only: Option<&Path>, dry_run: bool) -> Result<Value, Refusal> {
    alone(|| {
        let agents = agents_dir()?;
        let mut profiles = read(&agents).map_err(|error| ("failed", error))?;
        let mut notes = Vec::new();
        let only = match only {
            Some(folder) => Some(project_root(folder).map_err(|error| ("invalid", error))?),
            None => None,
        };
        if let Some(root) = &only {
            let Some(found) = &mut profiles else {
                return Err((
                    "not_set_up",
                    format!(
                        "{} does not exist: declare your families there first.",
                        source_path(&agents).display()
                    ),
                ));
            };
            // Un dossier donné explicitement est retenu dans le fichier source, et repris.
            let listed = targets(found).list;
            let target = listed.iter().find(|target| target.root == *root);
            if target.is_none_or(|target| target.rule.off) {
                set_rule(found, root, |rule| rule.off = false);
                if !dry_run {
                    store(&agents, found).map_err(|error| ("failed", error))?;
                    notes.push(format!(
                        "{} is now listed under \"projects\" in {}.",
                        root.display(),
                        source_path(&agents).display()
                    ));
                }
            }
        }
        let mut state = read_state().map_err(|error| ("failed", error))?;
        let before = state.clone();
        let home = dirs::home_dir();
        let (skills, _) = listed_skills(&agents, home.as_deref());
        let found = profiles.as_ref().map(targets);
        let mut changes = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for target in found.iter().flat_map(|found| &found.list) {
            let key = target.root.display().to_string();
            seen.insert(key.clone());
            if only.as_ref().is_some_and(|root| *root != target.root) {
                continue;
            }
            let wanted = profiles
                .as_ref()
                .map(|profiles| desired(profiles, target, &skills))
                .unwrap_or_default();
            let kept = state.projects.entry(key).or_default();
            let change = apply_one(&target.root, &wanted, kept, dry_run);
            remember(&state, &change, dry_run)?;
            changes.push(change);
        }
        // Un projet sorti de la liste : McpHub reprend ses entrées. Pas quand `projects.json`
        // est illisible : aucun projet n'est alors dit sorti.
        let unreadable = found.as_ref().and_then(|found| found.known_error.clone());
        if let Some(error) = &unreadable {
            notes.push(format!(
                "{} The projects it lists are left as they are.",
                error
            ));
        }
        if only.is_none() && unreadable.is_none() {
            let gone: Vec<String> = state
                .projects
                .keys()
                // Un dossier introuvable (disque débranché) garde son état : à son retour,
                // McpHub sait encore quelles entrées sont les siennes.
                .filter(|root| !seen.contains(*root) && Path::new(root).is_dir())
                .cloned()
                .collect();
            for root in gone {
                let kept = state.projects.entry(root.clone()).or_default();
                let change = apply_one(Path::new(&root), &BTreeSet::new(), kept, dry_run);
                remember(&state, &change, dry_run)?;
                changes.push(change);
            }
        }
        for (folder, problem) in found.iter().flat_map(|found| &found.problems) {
            notes.push(format!("{}: {}", folder, problem));
        }
        finish(&mut state, &before, dry_run)?;
        Ok(pass_value(&changes, dry_run, notes))
    })
}

/// Retire les entrées de McpHub de tous les projets, ou du seul projet de `only`. Avec
/// `only`, le projet est noté `"off"` dans le fichier source quand celui-ci existe : sinon
/// une passe suivante les reposerait.
pub fn clear(only: Option<&Path>) -> Result<Value, Refusal> {
    alone(|| {
        let mut notes = Vec::new();
        let only = match only {
            Some(folder) => Some(project_root(folder).map_err(|error| ("invalid", error))?),
            None => None,
        };
        if let Some(root) = &only {
            let agents = agents_dir()?;
            if let Some(mut profiles) = read(&agents).map_err(|error| ("failed", error))? {
                set_rule(&mut profiles, root, |rule| rule.off = true);
                store(&agents, &profiles).map_err(|error| ("failed", error))?;
                notes.push(format!(
                    "{} is marked \"off\" in {}: McpHub leaves it alone until you apply it again.",
                    root.display(),
                    source_path(&agents).display()
                ));
            }
        } else if enabled() {
            notes.push("Project skills is on: the next background pass applies your families again. Turn it off in Settings to keep the projects cleared.".to_string());
        }
        let mut state = read_state().map_err(|error| ("failed", error))?;
        let before = state.clone();
        let roots: Vec<String> = state
            .projects
            .keys()
            .filter(|root| {
                only.as_ref()
                    .is_none_or(|only| only.as_path() == Path::new(root))
            })
            .filter(|root| Path::new(root).is_dir())
            .cloned()
            .collect();
        let mut changes = Vec::new();
        for root in roots {
            let kept = state.projects.entry(root.clone()).or_default();
            let change = apply_one(Path::new(&root), &BTreeSet::new(), kept, false);
            remember(&state, &change, false)?;
            changes.push(change);
        }
        finish(&mut state, &before, false)?;
        Ok(pass_value(&changes, false, notes))
    })
}

/// La passe de fond a-t-elle quelque chose à faire ? `apply` quand la fonction est allumée,
/// `clear` quand elle est éteinte et que des entrées de McpHub restent dans des projets.
pub fn background_command() -> Option<&'static str> {
    if enabled() {
        return Some("apply");
    }
    let left = read_state().is_ok_and(|state| !state.projects.is_empty());
    left.then_some("clear")
}

// ─── Modification du fichier source ──────────────────────────────────────

/// Modifie la surcharge du projet de racine `root`, créée s'il n'en a pas.
fn set_rule(profiles: &mut Profiles, root: &Path, change: impl FnOnce(&mut ProjectRule)) {
    let at = profiles
        .projects
        .iter()
        .position(|(folder, _)| project_root(&expand(folder)).is_ok_and(|known| known == root));
    let at = at.unwrap_or_else(|| {
        profiles
            .projects
            .push((root.display().to_string(), ProjectRule::default()));
        profiles.projects.len() - 1
    });
    change(&mut profiles.projects[at].1);
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, Refusal> {
    request[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or(("invalid", format!("{} is required", key)))
}

fn names(request: &Value, key: &str) -> Result<Option<Vec<String>>, Refusal> {
    match &request[key] {
        Value::Null => Ok(None),
        value => strings(Some(value), key)
            .map(Some)
            .map_err(|what| ("invalid", what)),
    }
}

fn family_mut<'a>(profiles: &'a mut Profiles, name: &str) -> Result<&'a mut Family, Refusal> {
    profiles
        .families
        .iter_mut()
        .find(|family| family.name == name)
        .ok_or(("not_found", format!("There is no family named {}.", name)))
}

/// Un skill que `skillOverrides` peut réduire, parmi ceux que McpHub connaît.
fn known_skill(agents: &Path, name: &str) -> Result<(), Refusal> {
    if name.contains(':') {
        return Err(("invalid", PLUGIN_NOTE.to_string()));
    }
    let (skills, _) = listed_skills(agents, dirs::home_dir().as_deref());
    if skills.iter().any(|skill| skill.name == name) {
        Ok(())
    } else {
        Err((
            "not_found",
            format!("{} is not one of the skills Claude Code lists.", name),
        ))
    }
}

/// Une modification du fichier source demandée par la page : `action` et ses champs. Le
/// fichier est créé à la première. Rend ce sur quoi elle a porté, pour le journal d'audit.
pub fn edit(agents: &Path, request: &Value) -> Result<String, Refusal> {
    let mut profiles = read(agents)
        .map_err(|error| ("failed", error))?
        .unwrap_or_default();
    let action = text(request, "action")?;
    let subject = match action {
        "core_add" | "core_remove" => {
            let skill = text(request, "skill")?;
            if action == "core_add" {
                known_skill(agents, skill)?;
                if !profiles.core.iter().any(|known| known == skill) {
                    profiles.core.push(skill.to_string());
                }
            } else {
                profiles.core.retain(|known| known != skill);
            }
            skill.to_string()
        }
        "family_save" => {
            let name = text(request, "family")?;
            if !valid_family_name(name) {
                return Err((
                    "invalid",
                    format!(
                        "A family name is letters, digits, - and _ ({} at most).",
                        MAX_FAMILY_CHARS
                    ),
                ));
            }
            let signs = names(request, "signs")?.unwrap_or_default();
            let files = names(request, "files")?.unwrap_or_default();
            if let Some(unknown) = signs.iter().find(|id| sign(id).is_none()) {
                return Err(("invalid", format!("{} is not a built-in sign.", unknown)));
            }
            for pattern in &files {
                check_pattern(pattern).map_err(|what| ("invalid", what))?;
            }
            match profiles.families.iter_mut().find(|family| family.name == name) {
                Some(family) => {
                    family.signs = signs;
                    family.files = files;
                }
                None => profiles.families.push(Family {
                    name: name.to_string(),
                    skills: Vec::new(),
                    signs,
                    files,
                }),
            }
            name.to_string()
        }
        "family_delete" => {
            let name = text(request, "family")?;
            family_mut(&mut profiles, name)?;
            profiles.families.retain(|family| family.name != name);
            for (_, rule) in &mut profiles.projects {
                rule.force.retain(|known| known != name);
                rule.exclude.retain(|known| known != name);
            }
            name.to_string()
        }
        "family_add" | "family_remove" => {
            let name = text(request, "family")?;
            let skill = text(request, "skill")?;
            if action == "family_add" {
                known_skill(agents, skill)?;
            }
            let family = family_mut(&mut profiles, name)?;
            family.skills.retain(|known| known != skill);
            if action == "family_add" {
                family.skills.push(skill.to_string());
            }
            format!("{}/{}", name, skill)
        }
        "project_set" | "project_forget" => {
            let folder = text(request, "folder")?;
            if folder.chars().count() > MAX_FOLDER_CHARS || folder.chars().any(char::is_control) {
                return Err(("invalid", "folder must be one absolute path".into()));
            }
            let root = match project_root(&expand(folder)) {
                Ok(root) => root,
                // Un dossier disparu se retire de la liste par le nom sous lequel il y est.
                Err(_)
                    if action == "project_forget"
                        && profiles.projects.iter().any(|(known, _)| known == folder) =>
                {
                    PathBuf::from(folder)
                }
                Err(error) => return Err(("invalid", error)),
            };
            if action == "project_forget" {
                profiles.projects.retain(|(known, _)| {
                    known != folder && !project_root(&expand(known)).is_ok_and(|known| known == root)
                });
            } else {
                let force = names(request, "force")?;
                let exclude = names(request, "exclude")?;
                let off = match &request["off"] {
                    Value::Null => None,
                    Value::Bool(off) => Some(*off),
                    _ => return Err(("invalid", "off must be true or false".into())),
                };
                let known: Vec<&String> = force.iter().chain(&exclude).flatten().collect();
                if let Some(unknown) = known
                    .iter()
                    .find(|name| !profiles.families.iter().any(|family| family.name == ***name))
                {
                    return Err(("not_found", format!("There is no family named {}.", unknown)));
                }
                set_rule(&mut profiles, &root, |rule| {
                    if let Some(force) = force {
                        rule.force = force;
                    }
                    if let Some(exclude) = exclude {
                        rule.exclude = exclude;
                    }
                    rule.force.retain(|name| !rule.exclude.contains(name));
                    if let Some(off) = off {
                        rule.off = off;
                    }
                });
            }
            root.display().to_string()
        }
        _ => {
            return Err((
                "invalid",
                "action must be core_add, core_remove, family_save, family_delete, family_add, family_remove, project_set or project_forget".into(),
            ))
        }
    };
    store(agents, &profiles).map_err(|error| ("failed", error))?;
    Ok(format!("{}:{}", action, subject))
}

// ─── Lecture ─────────────────────────────────────────────────────────────

/// Où en est la fonction chez chaque outil : native et documentée chez Claude Code, non prise
/// en charge ailleurs.
fn support_value() -> Vec<Value> {
    [
        ("claude", "Claude Code"),
        ("codex", "Codex"),
        ("cursor", "Cursor"),
        ("other", "Other tools"),
    ]
    .into_iter()
    .map(|(tool, name)| {
        let reading = coverage::project_skills(tool);
        json!({
            "tool": tool,
            "name": name,
            "state": reading.state.id(),
            "label": reading.state.label(),
            "detail": reading.detail,
            "source": reading.source,
        })
    })
    .collect()
}

fn project_value(
    profiles: &Profiles,
    target: &Target,
    skills: &[Listed],
    fixed: usize,
    state: &State,
) -> Value {
    let decision = decide(profiles, target, skills);
    let reduced: Vec<String> = if target.rule.off {
        Vec::new()
    } else {
        decision.reduced.clone()
    };
    let (before, after) = listing_tokens(skills, fixed, &reduced);
    let key = target.root.display().to_string();
    let empty = Kept::default();
    let kept = state.projects.get(&key).unwrap_or(&empty);
    let wanted: BTreeSet<String> = reduced.iter().cloned().collect();
    let (written, pending, kept_by_user, unreadable) = match diff(&target.root, &wanted, kept) {
        Ok(found) => (
            found.ours.len(),
            found.add.len() + found.remove.len(),
            found.kept,
            None,
        ),
        Err(error) => (0, 0, Vec::new(), Some(error)),
    };
    json!({
        "root": key,
        "folders": target.folders.iter().map(|folder| folder.display().to_string()).collect::<Vec<_>>(),
        "names": target.names,
        "explicit": target.explicit,
        "off": target.rule.off,
        "force": target.rule.force,
        "exclude": target.rule.exclude,
        "families": decision.active.iter().map(|(name, reason)| json!({"name": name, "reason": reason})).collect::<Vec<_>>(),
        "detected_but_excluded": decision.excluded,
        "sign_search": {
            "folders": decision.folders_searched,
            "stopped": decision.search_stopped,
            "note": decision.search_stopped.then(search_stopped_note),
            "max_folders": MAX_SIGN_FOLDERS,
            "max_depth": MAX_SIGN_DEPTH,
        },
        "visible": skills.len() - reduced.len(),
        "reduced": reduced.len(),
        "reduced_skills": reduced,
        "kept_by_user": kept_by_user,
        "listing_tokens_estimated_before": before,
        "listing_tokens_estimated_after": after,
        "file": overrides::settings_path(&target.root).display().to_string(),
        "written": written,
        "pending": pending,
        "refused": unreadable.or_else(|| kept.refused.clone()),
    })
}

/// Tout ce que la page et `agents profiles list` montrent : le fichier source, les signes,
/// les familles, les skills et, par projet, la décision et où en est son fichier. Ne fait que
/// lire, et ne lance rien.
pub fn view() -> Result<Value, String> {
    let agents = super::agents_dir().ok_or("Cannot find home directory")?;
    let home = dirs::home_dir();
    let (skills, fixed) = listed_skills(&agents, home.as_deref());
    let (profiles, error) = match read(&agents) {
        Ok(profiles) => (profiles, None),
        Err(error) => (None, Some(error)),
    };
    let exists = profiles.is_some() || error.is_some();
    let (state, state_error) = match read_state() {
        Ok(state) => (state, None),
        Err(error) => (State::default(), Some(error)),
    };
    let shown = profiles.clone().unwrap_or_default();
    let found = targets(&shown);
    let known = |name: &String| skills.iter().any(|skill| skill.name == *name);
    let families: Vec<Value> = shown
        .families
        .iter()
        .map(|family| {
            json!({
                "name": family.name,
                "skills": family.skills,
                "signs": family.signs,
                "files": family.files,
                "unknown_skills": family.skills.iter().filter(|name| !known(name)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let in_family = |name: &String| {
        shown
            .families
            .iter()
            .filter(|family| family.skills.contains(name))
            .map(|family| family.name.clone())
            .collect::<Vec<_>>()
    };
    let (before, _) = listing_tokens(&skills, fixed, &[]);
    Ok(json!({
        "enabled": enabled(),
        "file": source_path(&agents).display().to_string(),
        "exists": exists,
        "error": error,
        "state_error": state_error,
        "signs": SIGNS.iter().map(|sign| json!({"id": sign.id, "label": sign.label, "files": sign.files})).collect::<Vec<_>>(),
        "core": shown.core,
        "unknown_core": shown.core.iter().filter(|name| !known(name)).collect::<Vec<_>>(),
        "families": families,
        "skills": skills.iter().map(|skill| json!({
            "name": skill.name,
            "origin": skill.origin,
            "core": shown.core.contains(&skill.name),
            "families": in_family(&skill.name),
            "listing_tokens_estimated": cost::estimated_tokens(skill.full_bytes),
        })).collect::<Vec<_>>(),
        "unassigned": skills.iter().filter(|skill| !shown.core.contains(&skill.name) && in_family(&skill.name).is_empty()).count(),
        "listing_tokens_estimated": before,
        "plugin_listing_tokens_estimated": cost::estimated_tokens(fixed),
        "plugin_note": PLUGIN_NOTE,
        "projects_file": projects_path().display().to_string(),
        "projects_error": found.known_error,
        "projects": found.list.iter().map(|target| project_value(&shown, target, &skills, fixed, &state)).collect::<Vec<_>>(),
        "explicit_folders": shown.projects.iter().map(|(folder, _)| folder).collect::<Vec<_>>(),
        "folder_problems": found.problems.iter().map(|(folder, problem)| json!({"folder": folder, "problem": problem})).collect::<Vec<_>>(),
        "support": support_value(),
        "estimated": true,
        "method": cost::METHOD,
        "real_cost": REAL_COST,
    }))
}

/// Le détail d'un dossier, connu ou non : `agents profiles show <dossier>`.
pub fn show(folder: &Path) -> Result<Value, Refusal> {
    let agents = agents_dir()?;
    let root = project_root(folder).map_err(|error| ("invalid", error))?;
    let profiles = read(&agents)
        .map_err(|error| ("failed", error))?
        .ok_or_else(|| {
            (
                "not_set_up",
                format!(
                    "{} does not exist: declare your families there first.",
                    source_path(&agents).display()
                ),
            )
        })?;
    let state = read_state().map_err(|error| ("failed", error))?;
    let (skills, fixed) = listed_skills(&agents, dirs::home_dir().as_deref());
    let listed = targets(&profiles).list;
    let target = listed
        .into_iter()
        .find(|target| target.root == root)
        .unwrap_or_else(|| Target {
            root: root.clone(),
            folders: vec![folder.canonicalize().unwrap_or_else(|_| root.clone())],
            ..Target::default()
        });
    let mut value = project_value(&profiles, &target, &skills, fixed, &state);
    let decision = decide(&profiles, &target, &skills);
    value["known"] = json!(target.explicit || !target.names.is_empty());
    value["visible_skills"] = json!(if target.rule.off {
        skills.iter().map(|skill| skill.name.clone()).collect()
    } else {
        decision.visible
    });
    value["enabled"] = json!(enabled());
    value["method"] = json!(cost::METHOD);
    value["real_cost"] = json!(REAL_COST);
    Ok(value)
}

// ─── Ligne de commande ───────────────────────────────────────────────────

fn tokens(value: &Value) -> String {
    cost::grouped(value.as_u64().unwrap_or(0) as usize)
}

fn joined(value: &Value) -> String {
    let list: Vec<&str> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if list.is_empty() {
        "none".to_string()
    } else {
        list.join(", ")
    }
}

fn project_lines(project: &Value, out: &mut Vec<String>) {
    let names = joined(&project["names"]);
    out.push(format!(
        "  {}{}{}",
        project["root"].as_str().unwrap_or_default(),
        if names == "none" {
            String::new()
        } else {
            format!("  ({})", names)
        },
        if project["off"] == true {
            "  [left alone: \"off\"]"
        } else {
            ""
        }
    ));
    let families: Vec<String> = project["families"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|family| {
            let reason = family["reason"].as_str().unwrap_or_default();
            format!(
                "{} ({})",
                family["name"].as_str().unwrap_or_default(),
                if reason == "forced" {
                    "forced".to_string()
                } else {
                    format!("because of {}", reason)
                }
            )
        })
        .collect();
    out.push(format!(
        "    families: {}",
        if families.is_empty() {
            "none".to_string()
        } else {
            families.join(", ")
        }
    ));
    if let Some(note) = project["sign_search"]["note"].as_str() {
        out.push(format!("    ! {}", note));
    }
    out.push(format!(
        "    {} skills fully listed, {} reduced to their name; listing about {} -> {} tokens (estimated)",
        project["visible"], project["reduced"],
        tokens(&project["listing_tokens_estimated_before"]),
        tokens(&project["listing_tokens_estimated_after"])
    ));
    out.push(match project["refused"].as_str() {
        Some(refused) => format!("    ✗ {}", refused),
        None => format!(
            "    {} entries written by McpHub in {}{}",
            project["written"],
            project["file"].as_str().unwrap_or_default(),
            match project["pending"].as_u64() {
                Some(0) | None => String::new(),
                Some(pending) => format!(", {} to change at the next pass", pending),
            }
        ),
    });
}

fn list_text(view: &Value) -> String {
    let mut out = vec![format!(
        "Project skills: {} (setting agents.projectSkills)",
        if view["enabled"] == true { "on" } else { "off" }
    )];
    out.push(format!(
        "Families file: {}{}",
        view["file"].as_str().unwrap_or_default(),
        if view["exists"] == true {
            ""
        } else {
            " (missing: nothing is applied)"
        }
    ));
    for key in ["error", "state_error", "projects_error"] {
        if let Some(error) = view[key].as_str() {
            out.push(format!("  ✗ {}", error));
        }
    }
    out.push(format!(
        "Core, always fully listed: {}",
        joined(&view["core"])
    ));
    out.push("Families:".to_string());
    for family in view["families"].as_array().into_iter().flatten() {
        let mut activated: Vec<String> = Vec::new();
        for (key, label) in [("signs", "sign"), ("files", "file")] {
            for item in family[key].as_array().into_iter().flatten() {
                activated.push(format!("{} {}", label, item.as_str().unwrap_or_default()));
            }
        }
        out.push(format!(
            "  {:<16} {} skills; active with: {}",
            family["name"].as_str().unwrap_or_default(),
            family["skills"].as_array().map_or(0, Vec::len),
            if activated.is_empty() {
                "nothing (only when forced in a project)".to_string()
            } else {
                activated.join(", ")
            }
        ));
        let unknown = joined(&family["unknown_skills"]);
        if unknown != "none" {
            out.push(format!(
                "    not among the skills Claude Code lists: {}",
                unknown
            ));
        }
    }
    out.push(format!(
        "{} skills in no family stay fully listed everywhere. {}",
        view["unassigned"], PLUGIN_NOTE
    ));
    out.push("Projects:".to_string());
    for project in view["projects"].as_array().into_iter().flatten() {
        project_lines(project, &mut out);
    }
    for problem in view["folder_problems"].as_array().into_iter().flatten() {
        out.push(format!(
            "  ✗ {}: {}",
            problem["folder"].as_str().unwrap_or_default(),
            problem["problem"].as_str().unwrap_or_default()
        ));
    }
    out.push(String::new());
    out.push(format!(
        "{} {}",
        view["method"].as_str().unwrap_or_default(),
        REAL_COST
    ));
    out.join("\n")
}

fn pass_text(pass: &Value, cleared: bool) -> String {
    let mut out = Vec::new();
    let dry = pass["dry_run"] == true;
    for project in pass["projects"].as_array().into_iter().flatten() {
        let root = project["root"].as_str().unwrap_or_default();
        if let Some(refused) = project["refused"].as_str() {
            out.push(format!("✗ {}: {}", root, refused));
            continue;
        }
        let count = |key: &str| project[key].as_array().map_or(0, Vec::len);
        if project["changed"] == true {
            out.push(format!(
                "{}: {} {} entries, {} {}",
                root,
                if dry { "would add" } else { "added" },
                count("added"),
                if dry { "would remove" } else { "removed" },
                count("removed")
            ));
        } else {
            out.push(format!("{}: nothing to change", root));
        }
        if count("kept") > 0 {
            out.push(format!(
                "  left as you set them: {}",
                joined(&project["kept"])
            ));
        }
        for note in project["notes"].as_array().into_iter().flatten() {
            out.push(format!("  {}", note.as_str().unwrap_or_default()));
        }
    }
    if out.is_empty() {
        out.push(if cleared {
            "McpHub has no entry in any project: nothing to remove.".to_string()
        } else {
            "No project to apply your families to.".to_string()
        });
    }
    for note in pass["notes"].as_array().into_iter().flatten() {
        out.push(note.as_str().unwrap_or_default().to_string());
    }
    out.join("\n")
}

/// `McpHub agents profiles [list | show <dossier> | apply [<dossier>] [--dry-run] |
/// clear [<dossier>]] [--json]`. Rend le code de sortie et le document JSON ; `as_json` : ce
/// document est la seule sortie.
pub fn profiles_cli(args: &[String], as_json: bool) -> i32 {
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let plain: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--dry-run")
        .collect();
    let command = plain.first().copied().unwrap_or("list");
    let folder = plain.get(1).map(|folder| expand(folder));
    let disabled = || -> Refusal {
        (
            "disabled",
            "Project skills is off: turn it on in the dashboard (Settings, Agents) or preview with --dry-run.".to_string(),
        )
    };
    let result: Result<(Value, String), Refusal> = match command {
        "list" => view()
            .map(|view| {
                let text = list_text(&view);
                (view, text)
            })
            .map_err(|error| ("failed", error)),
        "show" => match &folder {
            Some(folder) => show(folder).map(|project| {
                let mut lines = Vec::new();
                project_lines(&project, &mut lines);
                lines.push(format!(
                    "    fully listed: {}",
                    joined(&project["visible_skills"])
                ));
                lines.push(format!(
                    "    reduced to their name: {}",
                    joined(&project["reduced_skills"])
                ));
                (project, lines.join("\n"))
            }),
            None => Err(("invalid", "show needs a folder.".to_string())),
        },
        "apply" if !dry_run && !enabled() => Err(disabled()),
        "apply" => apply(folder.as_deref(), dry_run).map(|pass| {
            let text = pass_text(&pass, false);
            (pass, text)
        }),
        "clear" => clear(folder.as_deref()).map(|pass| {
            let text = pass_text(&pass, true);
            (pass, text)
        }),
        other => Err((
            "invalid",
            format!(
                "Unknown command '{}': use list, show <folder>, apply [<folder>] [--dry-run] or clear [<folder>].",
                other
            ),
        )),
    };
    match result {
        Ok((value, text)) => {
            if as_json {
                println!("{}", value);
            } else {
                println!("{}", text);
            }
            0
        }
        Err((code, message)) => {
            if as_json {
                println!("{}", json!({"error": message, "code": code}));
            } else {
                eprintln!("{}", message);
            }
            if code == "invalid" {
                2
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_root() -> TempRoot {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mcphub-profiles-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        // canonicalize : /var contre /private/var sous macOS.
        TempRoot(dir.canonicalize().unwrap())
    }

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        if rel.ends_with('/') {
            std::fs::create_dir_all(path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    fn profiles(doc: Value) -> Profiles {
        parse(doc.as_object().unwrap().clone()).unwrap()
    }

    fn demo() -> Profiles {
        profiles(json!({
            "core": ["commit-helper"],
            "families": {
                "mobile": {"skills": ["flutter-layout", "store-listing"], "signs": ["flutter"]},
                "web": {"skills": ["svelte-forms", "store-listing"], "signs": ["sveltekit"]},
                "docs": {"skills": ["release-notes", "commit-helper"], "files": ["docs/", "mkdocs.*"]},
            },
        }))
    }

    fn listed(names: &[&str]) -> Vec<Listed> {
        names
            .iter()
            .map(|name| Listed {
                name: name.to_string(),
                origin: "perso".into(),
                full_bytes: 400,
                name_bytes: name.len(),
            })
            .collect()
    }

    const SKILLS: [&str; 6] = [
        "commit-helper",
        "flutter-layout",
        "lone-skill",
        "release-notes",
        "store-listing",
        "svelte-forms",
    ];

    fn target(root: &Path) -> Target {
        Target {
            root: root.to_path_buf(),
            ..Target::default()
        }
    }

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn un_motif_ne_designe_qu_un_chemin_relatif_simple() {
        assert!(wildcard("svelte.config.*", "svelte.config.js"));
        assert!(wildcard("*.xcodeproj", "Demo.xcodeproj"));
        assert!(wildcard("build.gradle*", "build.gradle"));
        assert!(wildcard("a*b*c", "a-b-b-c"));
        assert!(!wildcard("svelte.config.*", "svelte.config"));
        assert!(!wildcard("*.xcodeproj", "Demo.xcworkspace"));
        assert!(!wildcard("pubspec.yaml", "pubspec.yaml.bak"));
        assert!(!wildcard("a*b", "a"));
        for pattern in [
            "pubspec.yaml",
            "docs/",
            "src-tauri/tauri.conf.json",
            "ios/*.xcodeproj/",
        ] {
            assert_eq!(check_pattern(pattern), Ok(()), "{}", pattern);
        }
        for pattern in [
            "",
            "/etc/passwd",
            "../outside",
            "a/../b",
            "a//b",
            "*",
            "**/x",
            "a\\b",
            "a/b/c/d/e",
            "line\nbreak",
        ] {
            assert!(check_pattern(pattern).is_err(), "{:?}", pattern);
        }
        // Chaque signe intégré tient dans ce que le fichier source accepte.
        for sign in SIGNS {
            for pattern in sign.files {
                assert_eq!(check_pattern(pattern), Ok(()), "{}", pattern);
            }
        }
    }

    #[test]
    fn la_detection_ne_regarde_que_la_presence_des_fichiers() {
        let root = temp_root();
        let r = &root.0;
        assert_eq!(first_match(r, "pubspec.yaml"), None);
        touch(r, "pubspec.yaml");
        touch(r, "svelte.config.ts");
        touch(r, "svelte.config.js");
        touch(r, "ios/Runner.xcodeproj/");
        touch(r, "supabase");
        assert_eq!(first_match(r, "pubspec.yaml"), Some("pubspec.yaml".into()));
        // Le premier dans l'ordre des noms : la raison donnée ne change pas d'une passe à l'autre.
        assert_eq!(
            first_match(r, "svelte.config.*"),
            Some("svelte.config.js".into())
        );
        assert_eq!(
            first_match(r, "ios/*.xcodeproj/"),
            Some("ios/Runner.xcodeproj/".into())
        );
        // `supabase/` demande un dossier : un fichier de ce nom ne suffit pas.
        assert_eq!(first_match(r, "supabase/"), None);
        assert_eq!(first_match(r, "supabase"), Some("supabase".into()));
    }

    #[test]
    fn un_projet_active_plusieurs_familles_ou_aucune() {
        let root = temp_root();
        let r = &root.0;
        let skills = listed(&SKILLS);
        // Aucun signe : toutes les familles sont réduites, le noyau et le skill sans famille restent.
        let none = decide(&demo(), &target(r), &skills);
        assert!(none.active.is_empty());
        assert_eq!(none.visible, list(&["commit-helper", "lone-skill"]));
        assert_eq!(
            none.reduced,
            list(&[
                "flutter-layout",
                "release-notes",
                "store-listing",
                "svelte-forms"
            ])
        );
        touch(r, "pubspec.yaml");
        touch(r, "docs/");
        let both = decide(&demo(), &target(r), &skills);
        assert_eq!(
            both.active,
            vec![
                ("docs".to_string(), "docs/".to_string()),
                ("mobile".to_string(), "pubspec.yaml".to_string()),
            ]
        );
        // `store-listing` est aussi dans `web` : une famille active suffit à le garder.
        assert_eq!(both.reduced, list(&["svelte-forms"]));
        assert!(both.visible.contains(&"store-listing".to_string()));
    }

    /// Les familles actives d'un projet jetable qui porte `files`, avec leur raison.
    fn active_with(files: &[&str]) -> Vec<(String, String)> {
        let root = temp_root();
        for file in files {
            touch(&root.0, file);
        }
        decide(&demo(), &target(&root.0), &listed(&SKILLS)).active
    }

    fn because(family: &str, path: &str) -> Vec<(String, String)> {
        vec![(family.to_string(), path.to_string())]
    }

    #[test]
    fn un_signe_est_cherche_dans_les_sous_dossiers_jusqu_a_trois_niveaux() {
        assert_eq!(
            active_with(&["pubspec.yaml"]),
            because("mobile", "pubspec.yaml")
        );
        assert_eq!(
            active_with(&["mobile/pubspec.yaml"]),
            because("mobile", "mobile/pubspec.yaml")
        );
        assert_eq!(
            active_with(&["apps/web/svelte.config.js"]),
            because("web", "apps/web/svelte.config.js")
        );
        assert_eq!(
            active_with(&["group/demo/app/pubspec.yaml"]),
            because("mobile", "group/demo/app/pubspec.yaml")
        );
        // Au-delà de la profondeur : pas trouvé.
        assert_eq!(active_with(&["a/b/c/d/pubspec.yaml"]), vec![]);
        // La racine l'emporte, puis le dossier le plus proche, puis l'ordre des noms.
        assert_eq!(
            active_with(&["pubspec.yaml", "mobile/pubspec.yaml"]),
            because("mobile", "pubspec.yaml")
        );
        assert_eq!(
            active_with(&["a/b/pubspec.yaml", "z/pubspec.yaml", "m/pubspec.yaml"]),
            because("mobile", "m/pubspec.yaml")
        );
        // Plusieurs signes dans plusieurs sous-dossiers : chacun avec son chemin.
        assert_eq!(
            active_with(&["apps/web/svelte.config.ts", "mobile/pubspec.yaml"]),
            vec![
                ("mobile".to_string(), "mobile/pubspec.yaml".to_string()),
                ("web".to_string(), "apps/web/svelte.config.ts".to_string()),
            ]
        );
        // Les fichiers nommés par une famille gardent leur sens : relatifs à la racine.
        assert_eq!(active_with(&["site/docs/", "site/mkdocs.yml"]), vec![]);
    }

    #[test]
    fn la_recherche_n_entre_ni_dans_les_dossiers_caches_ni_dans_ceux_des_outils() {
        for skipped in [
            "node_modules",
            "target",
            "build",
            "dist",
            "vendor",
            "Pods",
            ".dart_tool",
            ".cache",
        ] {
            assert_eq!(
                active_with(&[&format!("{}/pubspec.yaml", skipped)]),
                vec![],
                "{}",
                skipped
            );
            assert_eq!(
                active_with(&[&format!("apps/{}/demo/svelte.config.js", skipped)]),
                vec![],
                "{}",
                skipped
            );
        }
        // Un nom qui ressemble seulement à un dossier écarté est parcouru.
        assert_eq!(
            active_with(&["builder/pubspec.yaml"]),
            because("mobile", "builder/pubspec.yaml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn la_recherche_ne_suit_aucun_lien_symbolique() {
        let outside = temp_root();
        touch(&outside.0, "app/pubspec.yaml");
        touch(&outside.0, "app/ios/Runner.xcodeproj/");
        let root = temp_root();
        let r = &root.0;
        touch(r, "apps/");
        std::os::unix::fs::symlink(outside.0.join("app"), r.join("linked")).unwrap();
        std::os::unix::fs::symlink(outside.0.join("app"), r.join("apps/linked")).unwrap();
        // Un dossier réel dont un sous-dossier nommé par le motif est un lien : pas suivi non plus.
        touch(r, "mobile/");
        std::os::unix::fs::symlink(outside.0.join("app/ios"), r.join("mobile/ios")).unwrap();
        let wanted: Vec<&Sign> = SIGNS.iter().collect();
        let search = search_below(r, &wanted, MAX_SIGN_DEPTH, MAX_SIGN_FOLDERS);
        assert_eq!(search.found, BTreeMap::new());
        assert_eq!(search.folders, 3, "root, apps and mobile only");
        assert!(decide(&demo(), &target(r), &listed(&SKILLS))
            .active
            .is_empty());
    }

    #[test]
    fn un_signe_de_plusieurs_noms_est_reconnu_dans_un_sous_dossier() {
        let root = temp_root();
        let r = &root.0;
        touch(r, "apps/desktop/src-tauri/tauri.conf.json");
        touch(r, "mobile/ios/Runner.xcodeproj/");
        touch(r, "mobile/android/build.gradle.kts");
        touch(r, "apps/api/supabase/");
        touch(r, "site/wrangler.toml");
        // Un fichier nommé `supabase` n'est pas le dossier demandé.
        touch(r, "apps/aaa/supabase");
        let wanted: Vec<&Sign> = SIGNS.iter().collect();
        let search = search_below(r, &wanted, MAX_SIGN_DEPTH, MAX_SIGN_FOLDERS);
        let found: Vec<(&str, &str)> = search
            .found
            .iter()
            .map(|(id, path)| (*id, path.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("cloudflare", "site/wrangler.toml"),
                ("gradle", "mobile/android/build.gradle.kts"),
                ("supabase", "apps/api/supabase/"),
                ("tauri", "apps/desktop/src-tauri/tauri.conf.json"),
                ("xcode", "mobile/ios/Runner.xcodeproj/"),
            ]
        );
        assert!(!search.stopped);
    }

    #[test]
    fn au_plafond_la_recherche_s_arrete_et_garde_ce_qu_elle_a_trouve() {
        let root = temp_root();
        let r = &root.0;
        for n in 0..10 {
            touch(r, &format!("d{}/", n));
        }
        touch(r, "d1/pubspec.yaml");
        touch(r, "d9/svelte.config.js");
        let wanted = [sign("flutter").unwrap(), sign("sveltekit").unwrap()];
        // La racine et quatre sous-dossiers lus : `d9` ne l'est pas.
        let short = search_below(r, &wanted, MAX_SIGN_DEPTH, 5);
        assert_eq!(short.folders, 5);
        assert!(short.stopped);
        assert_eq!(
            short.found,
            BTreeMap::from([("flutter", "d1/pubspec.yaml".to_string())])
        );
        // Tout lu sans dépasser le plafond : rien à signaler, même au dossier près.
        let whole = search_below(r, &wanted, MAX_SIGN_DEPTH, 11);
        assert!(!whole.stopped);
        assert_eq!(whole.found.len(), 2);
        let exact = search_below(r, &[sign("rust").unwrap()], MAX_SIGN_DEPTH, 11);
        assert_eq!((exact.folders, exact.stopped), (11, false));
        let one_short = search_below(r, &[sign("rust").unwrap()], MAX_SIGN_DEPTH, 10);
        assert_eq!((one_short.folders, one_short.stopped), (10, true));
        // Rien à chercher : aucun dossier n'est lu.
        assert_eq!(search_below(r, &[], MAX_SIGN_DEPTH, 5), Search::default());
        // La décision le porte, pour que le projet le dise.
        let decision = decide(&demo(), &target(r), &listed(&SKILLS));
        assert!(!decision.search_stopped);
        assert_eq!(decision.folders_searched, 11);
    }

    #[test]
    fn un_skill_hors_famille_ou_de_plugin_reste_toujours_visible() {
        let root = temp_root();
        let mut skills = listed(&["lone-skill", "odd \"name\""]);
        let mut everything = demo();
        everything.families[0].skills.push("odd \"name\"".into());
        let decision = decide(&everything, &target(&root.0), &skills);
        // Un nom que McpHub ne sait pas écrire sans l'échapper n'est jamais réduit.
        assert_eq!(decision.reduced, Vec::<String>::new());
        skills.push(Listed {
            name: "kit:audit".into(),
            origin: "plugin:kit".into(),
            full_bytes: 100,
            name_bytes: 9,
        });
        let agents = temp_root();
        touch(&agents.0, "skills/lone-skill/SKILL.md");
        std::fs::write(
            agents.0.join("skills/lone-skill/SKILL.md"),
            "---\nname: lone-skill\ndescription: Alone.\n---\nBody\n",
        )
        .unwrap();
        std::fs::create_dir_all(agents.0.join("plugins/kit/skills/audit")).unwrap();
        std::fs::write(
            agents.0.join("plugins/kit/skills/audit/SKILL.md"),
            "---\nname: audit\ndescription: Audit.\n---\nBody\n",
        )
        .unwrap();
        std::fs::create_dir_all(agents.0.join("skills/hidden")).unwrap();
        std::fs::write(
            agents.0.join("skills/hidden/SKILL.md"),
            "---\nname: hidden\ndescription: Hidden.\ndisable-model-invocation: true\n---\nBody\n",
        )
        .unwrap();
        // Les skills de plugins ne sont pas proposés à la réduction (skillOverrides ne les
        // couvre pas), ni ceux que Claude Code ne liste pas : leur coût reste compté à part.
        let (known, fixed) = listed_skills(&agents.0, None);
        assert_eq!(
            known
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["lone-skill"]
        );
        assert_eq!(fixed, "kit:audit".len() + "Audit.".len());
    }

    #[test]
    fn la_surcharge_d_un_projet_force_ou_exclut_une_famille() {
        let root = temp_root();
        let r = &root.0;
        touch(r, "pubspec.yaml");
        let skills = listed(&SKILLS);
        let mut forced = target(r);
        forced.rule = ProjectRule {
            force: list(&["web"]),
            exclude: list(&["mobile"]),
            off: false,
        };
        let decision = decide(&demo(), &forced, &skills);
        assert_eq!(
            decision.active,
            vec![("web".to_string(), "forced".to_string())]
        );
        assert_eq!(decision.excluded, list(&["mobile"]));
        assert_eq!(decision.reduced, list(&["flutter-layout", "release-notes"]));
        // Laissé tranquille : rien n'est voulu dans ce projet.
        forced.rule.off = true;
        assert!(desired(&demo(), &forced, &skills).is_empty());
        // Un dossier déclaré sous la racine compte aussi, et la raison dit où.
        let nested = temp_root();
        touch(&nested.0, "apps/mobile/pubspec.yaml");
        let mut below = target(&nested.0);
        below.folders = vec![nested.0.join("apps/mobile")];
        assert_eq!(
            decide(&demo(), &below, &skills).active,
            vec![("mobile".to_string(), "apps/mobile/pubspec.yaml".to_string())]
        );
    }

    #[test]
    fn la_surcharge_prime_sur_un_signe_trouve_dans_un_sous_dossier() {
        let root = temp_root();
        let r = &root.0;
        touch(r, "apps/web/svelte.config.js");
        let skills = listed(&SKILLS);
        let mut over = target(r);
        over.rule.exclude = list(&["web"]);
        over.rule.force = list(&["mobile"]);
        let decision = decide(&demo(), &over, &skills);
        assert_eq!(decision.active, because("mobile", "forced"));
        assert_eq!(decision.excluded, list(&["web"]));
        assert!(decision.reduced.contains(&"svelte-forms".to_string()));
        // Laissé tranquille : rien n'est voulu, quoi que la recherche trouve.
        over.rule.off = true;
        assert!(desired(&demo(), &over, &skills).is_empty());
    }

    #[test]
    fn le_fichier_source_est_refuse_au_moindre_doute() {
        let refused = |doc: Value| parse(doc.as_object().unwrap().clone()).unwrap_err();
        assert!(refused(json!({"core": "x"})).contains("core must be a list"));
        assert!(refused(json!({"families": []})).contains("families must be an object"));
        assert!(refused(json!({"families": {"a b": {}}})).contains("family name"));
        assert!(refused(json!({"families": {"a": {"signs": ["python"]}}}))
            .contains("not a built-in sign"));
        assert!(
            refused(json!({"families": {"a": {"files": ["../x"]}}})).contains("not a file pattern")
        );
        assert!(refused(json!({"families": {"a": {"skills": [3]}}})).contains("list of strings"));
        assert!(
            refused(json!({"projects": {"/x": {"force": ["ghost"]}}})).contains("does not exist")
        );
        assert!(refused(json!({"projects": {"/x": {"off": "yes"}}})).contains("true or false"));
        // Vide, ou avec une clé inconnue : accepté, et la clé reste quand le fichier est réécrit.
        assert_eq!(profiles(json!({})), Profiles::default());
        let kept = profiles(json!({"note": "mine", "core": ["a"]}));
        assert_eq!(kept.core, list(&["a"]));
        assert_eq!(kept.doc.get("note"), Some(&json!("mine")));
    }

    #[test]
    fn la_racine_d_un_projet_est_sa_racine_git() {
        let root = temp_root();
        let r = &root.0;
        touch(r, "repo/.git/");
        touch(r, "repo/apps/web/");
        touch(r, "plain/sub/");
        assert_eq!(project_root(&r.join("repo/apps/web")), Ok(r.join("repo")));
        assert_eq!(project_root(&r.join("repo")), Ok(r.join("repo")));
        // Sans git : le dossier lui-même.
        assert_eq!(project_root(&r.join("plain/sub")), Ok(r.join("plain/sub")));
        assert!(project_root(&r.join("missing"))
            .unwrap_err()
            .contains("not a folder"));
        assert!(project_root(Path::new("relative"))
            .unwrap_err()
            .contains("absolute"));
        assert!(project_root(Path::new("/"))
            .unwrap_err()
            .contains("home folder or above"));
        if let Some(home) = dirs::home_dir() {
            assert!(project_root(&home)
                .unwrap_err()
                .contains("home folder or above"));
        }
    }

    #[test]
    fn une_entree_deja_presente_appartient_a_l_utilisateur() {
        let root = temp_root();
        let r = &root.0;
        let want: BTreeSet<String> = list(&["a", "b", "c"]).into_iter().collect();
        // Pas de fichier : tout est à ajouter, rien n'est à McpHub.
        let found = diff(r, &want, &Kept::default()).unwrap();
        assert_eq!(found.add, list(&["a", "b", "c"]));
        assert!(found.original.is_none() && found.ours.is_empty() && found.remove.is_empty());
        touch(r, ".claude/settings.local.json");
        std::fs::write(
            overrides::settings_path(r),
            r#"{"skillOverrides":{"a":"off","b":"name-only","d":"name-only","e":"on"}}"#,
        )
        .unwrap();
        let kept = Kept {
            entries: list(&["d", "e", "gone"]),
            ..Kept::default()
        };
        let found = diff(r, &want, &kept).unwrap();
        // `a` et `b` étaient là sans que McpHub les ait posés : laissés, quelle que soit leur valeur.
        assert_eq!(found.add, list(&["c"]));
        assert_eq!(found.kept, list(&["a", "b"]));
        // `d` est à McpHub et n'est plus voulu. `e`, que l'utilisateur a passé à "on", est
        // devenu le sien ; `gone` n'est plus dans le fichier.
        assert_eq!(found.ours.iter().cloned().collect::<Vec<_>>(), list(&["d"]));
        assert_eq!(found.remove, list(&["d"]));
        std::fs::write(overrides::settings_path(r), "{oops").unwrap();
        let refused = diff(r, &want, &kept).err().expect("JSON invalide");
        assert!(refused.contains("not valid JSON"), "{}", refused);
    }

    #[test]
    fn le_cout_estime_ne_baisse_que_des_descriptions_retirees() {
        let skills = listed(&["aa", "bb"]);
        assert_eq!(listing_tokens(&skills, 40, &[]), (210, 210));
        // 400 octets deviennent les 2 du nom ; les 40 octets des plugins ne bougent pas.
        assert_eq!(listing_tokens(&skills, 40, &list(&["bb"])), (210, 111));
    }
}
