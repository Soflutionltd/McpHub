//! Le catalogue des skills, règles et plugins du dossier `agents`, tel que le tableau de bord
//! le liste.
//!
//! Ce module ne fait que lire. La source est `catalog.json`, que `McpHub agents sync` (et
//! MemoryPilot, tant que le dossier est à son ancien emplacement) régénère dans le dossier
//! `agents`. Le catalogue est rendu tel quel, avec pour chaque skill la description lue dans
//! le front matter de son `SKILL.md`. C'est le démon qui lit, jamais un serveur enfant. Les
//! actions (synchroniser, mettre à jour, ajouter) sont dans `agents_api.rs`.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

/// Longueur maximale d'une description rendue à la page, en caractères.
const DESCRIPTION_MAX: usize = 320;
/// Un front matter tient dans les premiers kilo-octets : inutile de lire un fichier entier.
const FRONT_MATTER_MAX: u64 = 16 * 1024;

/// Dossier `agents` (voir `agents/layout.rs` pour son emplacement).
pub use mcp_hub::agents::agents_dir;

/// Dossier d'un item, s'il est permis de le lire : un chemin relatif reste dans `agents` (aucun
/// `..`), un chemin absolu n'est accepté que pour un item `external` sous le dossier personnel.
/// Les liens symboliques sont résolus avant la vérification.
fn item_dir(item: &Value, agents: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let path = Path::new(item.get("path")?.as_str()?);
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let (root, candidate) = if path.is_absolute() {
        if item.get("origin").and_then(Value::as_str) != Some("external") {
            return None;
        }
        (home?, path.to_path_buf())
    } else {
        (agents, agents.join(path))
    };
    let resolved = candidate.canonicalize().ok()?;
    resolved
        .starts_with(root.canonicalize().ok()?)
        .then_some(resolved)
}

/// Champ `description` d'un front matter YAML (`---` ... `---`), sur une ligne ou replié
/// (`>`, `|`). `None` sans front matter ou sans description.
fn front_matter_description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let block: Vec<&str> = lines.take_while(|line| line.trim_end() != "---").collect();
    let start = block
        .iter()
        .position(|line| line.starts_with("description:"))?;
    let first = block[start]["description:".len()..].trim();
    let folded = first.is_empty() || first.starts_with('>') || first.starts_with('|');
    let value = if folded {
        // Lignes indentées qui suivent, jusqu'à la clé suivante.
        block[start + 1..]
            .iter()
            .take_while(|line| line.starts_with(' ') || line.starts_with('\t') || line.is_empty())
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        let quoted = (first.starts_with('"') && first.ends_with('"'))
            || (first.starts_with('\'') && first.ends_with('\''));
        if quoted && first.len() >= 2 {
            first[1..first.len() - 1].to_string()
        } else {
            first.to_string()
        }
    };
    (!value.is_empty()).then(|| crate::util::truncate_chars(&value, DESCRIPTION_MAX, "..."))
}

/// Dossier d'un skill que le catalogue dit `external` (installé par un autre outil, hors du
/// dossier `agents`), s'il est permis de le lire : sous le dossier personnel, liens résolus.
pub fn external_skill_dir(agents: &Path, home: Option<&Path>, name: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(agents.join("catalog.json")).ok()?;
    let catalog: Value = serde_json::from_str(&text).ok()?;
    let item = catalog.get("items")?.as_array()?.iter().find(|item| {
        item.get("type").and_then(Value::as_str) == Some("skill")
            && item.get("origin").and_then(Value::as_str) == Some("external")
            && item.get("name").and_then(Value::as_str) == Some(name)
    })?;
    item_dir(item, agents, home)
}

/// Catalogue du dossier `agents` tel quel, plus `available: true` et la description de chaque skill.
/// Fichier absent : `{"available": false}`. Fichier illisible ou JSON invalide : erreur.
pub fn catalog(agents: &Path, home: Option<&Path>) -> Result<Value, String> {
    let file = agents.join("catalog.json");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "available": false }))
        }
        Err(e) => return Err(format!("{} cannot be read: {}", file.display(), e)),
    };
    let mut catalog: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON: {}", file.display(), e))?;
    let root = catalog
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", file.display()))?;
    if let Some(items) = root.get_mut("items").and_then(Value::as_array_mut) {
        // Plugin skills have distinct names even when two plugins use the same slug.
        for (name, _, dir) in mcp_hub::agents::skills::plugin_dirs(agents) {
            if !dir.join("SKILL.md").is_file() {
                continue;
            }
            if let Ok(path) = dir.strip_prefix(agents) {
                if !items
                    .iter()
                    .any(|i| i["type"] == "skill" && i["name"] == name)
                {
                    items.push(json!({"type":"skill","origin":"plugin","path":path,"name":name}));
                }
            }
        }
        for item in items.iter_mut() {
            if item.get("type").and_then(Value::as_str) != Some("skill") {
                continue;
            }
            let Some(dir) = item_dir(item, agents, home) else {
                continue;
            };
            let mut description = None;
            if let Ok(file) = std::fs::File::open(dir.join("SKILL.md")) {
                let mut bytes = Vec::new();
                if file.take(FRONT_MATTER_MAX).read_to_end(&mut bytes).is_err() {
                    continue;
                }
                let head = String::from_utf8_lossy(&bytes);
                description = front_matter_description(&head);
                let field = mcp_hub::agents::skills::frontmatter_field;
                let info = format!(
                    "{} {}",
                    item["origin"].as_str().unwrap_or_default(),
                    field(&head, "description").unwrap_or_default()
                );
                item["suggestion"] = json!(crate::categories::suggestion(
                    item["name"].as_str().unwrap_or_default(),
                    &info
                ));
                item["frontCategory"] = json!(field(&head, "category"));
            }
            if let (Some(text), Some(fields)) = (description, item.as_object_mut()) {
                fields.insert("description".into(), json!(text));
            }
        }
    }
    root.insert("available".into(), json!(true));
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Dossier personnel d'essai, avec son dossier `agents`. Supprimé en fin de test.
    struct Home(PathBuf);

    impl Home {
        fn new(label: &str) -> Home {
            let dir = std::env::temp_dir().join(format!(
                "mcphub-skills-{}-{}",
                std::process::id(),
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("agents")).unwrap();
            Home(dir)
        }
        fn agents(&self) -> PathBuf {
            self.0.join("agents")
        }
        fn skill(&self, path: &str, front_matter: &str) {
            let dir = self.0.join(path);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), front_matter).unwrap();
        }
        fn catalog(&self, items: Value) -> Result<Value, String> {
            fs::write(
                self.agents().join("catalog.json"),
                json!({"generated_by": "test", "tools": ["claude"], "items": items}).to_string(),
            )
            .unwrap();
            catalog(&self.agents(), Some(&self.0))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fichier_absent_n_est_pas_une_erreur() {
        let home = Home::new("absent");
        assert_eq!(
            catalog(&home.agents(), Some(&home.0)),
            Ok(json!({"available": false}))
        );
    }

    #[test]
    fn json_invalide_est_une_erreur_explicite() {
        let home = Home::new("invalide");
        fs::write(home.agents().join("catalog.json"), "{ nope").unwrap();
        let err = catalog(&home.agents(), Some(&home.0)).unwrap_err();
        assert!(err.contains("is not valid JSON"), "{}", err);
        fs::write(home.agents().join("catalog.json"), "[]").unwrap();
        let err = catalog(&home.agents(), Some(&home.0)).unwrap_err();
        assert!(err.contains("is not a JSON object"), "{}", err);
    }

    #[test]
    fn le_catalogue_est_rendu_tel_quel_avec_les_descriptions() {
        let home = Home::new("descriptions");
        home.skill(
            "agents/skills/alpha",
            "---\nname: alpha\ndescription: Does one thing well.\n---\n# Alpha\n",
        );
        home.skill(
            "agents/vendor/folded",
            "---\nname: folded\ndescription: >-\n  First line\n  second line.\nlicense: MIT\n---\n",
        );
        home.skill(
            "agents/skills/quoted",
            "---\ndescription: \"Quoted: with a colon\"\n---\n",
        );
        fs::create_dir_all(home.agents().join("skills/bare")).unwrap();
        home.skill(
            "agents/skills/plain",
            "# No front matter\ndescription: nope\n",
        );
        let out = home
            .catalog(json!([
                {"name": "alpha", "type": "skill", "origin": "perso", "path": "skills/alpha", "status": "ok"},
                {"name": "folded", "type": "skill", "origin": "vendor", "path": "vendor/folded"},
                {"name": "quoted", "type": "skill", "path": "skills/quoted"},
                {"name": "bare", "type": "skill", "path": "skills/bare"},
                {"name": "plain", "type": "skill", "path": "skills/plain"},
                {"name": "missing", "type": "skill", "path": "skills/missing"},
                {"name": "no-path", "type": "skill"},
                {"name": "AGENTS.md", "type": "rule", "path": "skills/alpha"},
            ]))
            .unwrap();
        assert_eq!(out["available"], true);
        assert_eq!(out["generated_by"], "test");
        assert_eq!(out["tools"], json!(["claude"]));
        let items = out["items"].as_array().unwrap();
        assert_eq!(items.len(), 8);
        assert_eq!(items[0]["description"], "Does one thing well.");
        assert_eq!(items[0]["status"], "ok");
        assert_eq!(items[1]["description"], "First line second line.");
        assert_eq!(items[2]["description"], "Quoted: with a colon");
        // Sans SKILL.md, sans front matter, dossier absent, sans chemin : pas de description.
        for item in &items[3..7] {
            assert!(item.get("description").is_none(), "{}", item);
        }
        // Seuls les skills ont un SKILL.md : une règle n'est pas lue.
        assert!(items[7].get("description").is_none());
    }

    #[test]
    fn la_lecture_ne_sort_jamais_du_dossier_agents() {
        let home = Home::new("limites");
        home.skill("secret", "---\ndescription: outside agents\n---\n");
        home.skill("tools/ext", "---\ndescription: external skill\n---\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(home.0.join("secret"), home.agents().join("link")).unwrap();
        let outside =
            std::env::temp_dir().join(format!("mcphub-skills-{}-out", std::process::id()));
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("SKILL.md"),
            "---\ndescription: outside home\n---\n",
        )
        .unwrap();
        let out = home
            .catalog(json!([
                {"name": "dotdot", "type": "skill", "origin": "perso", "path": "../secret"},
                {"name": "nested", "type": "skill", "origin": "perso", "path": "skills/../../secret"},
                {"name": "absolute", "type": "skill", "origin": "perso", "path": home.0.join("secret")},
                {"name": "symlink", "type": "skill", "origin": "perso", "path": "link"},
                {"name": "external", "type": "skill", "origin": "external", "path": home.0.join("tools/ext")},
                {"name": "far", "type": "skill", "origin": "external", "path": outside},
            ]))
            .unwrap();
        fs::remove_dir_all(&outside).unwrap();
        let described: Vec<(&str, Option<&str>)> = out["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["name"].as_str().unwrap(), item["description"].as_str()))
            .collect();
        assert_eq!(
            described,
            [
                ("dotdot", None),
                ("nested", None),
                // Chemin absolu : seulement pour un item `external`, et sous le dossier personnel.
                ("absolute", None),
                ("symlink", None),
                ("external", Some("external skill")),
                ("far", None),
            ]
        );
    }

    #[test]
    fn description_coupee_sur_une_frontiere_de_caractere() {
        let home = Home::new("multi-octets");
        let long = "é日🙂".repeat(200);
        home.skill(
            "agents/skills/long",
            &format!("---\ndescription: {}\n---\n", long),
        );
        home.skill(
            "agents/skills/short",
            "---\ndescription: Résumé, 日本語\n---\n",
        );
        let out = home
            .catalog(json!([
                {"name": "long", "type": "skill", "path": "skills/long"},
                {"name": "short", "type": "skill", "path": "skills/short"},
            ]))
            .unwrap();
        let cut = out["items"][0]["description"].as_str().unwrap();
        assert_eq!(cut.chars().count(), DESCRIPTION_MAX + 3);
        assert!(cut.ends_with("..."));
        assert!(long.starts_with(cut.trim_end_matches("...")));
        assert_eq!(out["items"][1]["description"], "Résumé, 日本語");
    }
}
