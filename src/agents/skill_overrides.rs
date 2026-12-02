//! La clé `skillOverrides` du fichier de réglages local d'un projet
//! (`<projet>/.claude/settings.local.json`), que Claude Code lit pour décider de ce qu'il
//! liste de chaque skill.
//!
//! Source, relue le 2026-12-02 : https://code.claude.com/docs/en/skills, « Override skill
//! visibility from settings ». Chaque clé est un nom de skill, chaque valeur `"on"`,
//! `"name-only"` (le nom reste listé, la description non), `"user-invocable-only"` ou `"off"` ;
//! un skill absent vaut `"on"`. « Plugin skills are not affected by skillOverrides » : McpHub
//! n'écrit donc rien pour eux.
//!
//! Ce module ne fait que lire le fichier et modifier son texte, comme `enforced.rs` le fait
//! pour `permissions.deny` : tout le reste du fichier (ordre des clés, mise en page, fin de
//! ligne) reste tel quel, et le résultat est comparé à la même modification faite sur le JSON
//! analysé. `profiles.rs` décide de ce qui est posé ou retiré.

use super::enforced::{cut, insert_member, members, style_of, UNSAFE_EDIT};
use super::sync::skip_ws;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const KEY: &str = "skillOverrides";
/// La seule valeur que McpHub écrit : le nom reste listé à l'agent, la description non.
pub const NAME_ONLY: &str = "name-only";
pub const DOC: &str = "https://code.claude.com/docs/en/skills";

/// Le fichier de réglages local du projet de racine `root`.
pub fn settings_path(root: &Path) -> PathBuf {
    root.join(".claude").join("settings.local.json")
}

/// Un nom que McpHub sait écrire comme clé sans l'échapper : sinon le skill reste visible.
pub fn writable_name(name: &str) -> bool {
    // Échappé, le nom serait plus long que lui-même entre guillemets.
    !name.is_empty()
        && serde_json::to_string(name).is_ok_and(|quoted| quoted.len() == name.len() + 2)
}

/// Le texte d'un fichier de réglages et les entrées de son `skillOverrides`.
pub type Settings = (String, Map<String, Value>);

/// Le texte du fichier et les entrées de son `skillOverrides`. `None` quand le fichier
/// n'existe pas. Une erreur au moindre doute (lien symbolique, texte illisible, JSON invalide,
/// type inattendu) : rien n'y est alors écrit.
pub fn read(path: &Path) -> Result<Option<Settings>, String> {
    let wrong = |what: String| format!("{} {}: not modified", path.display(), what);
    // Un dossier `.claude` lié mènerait l'écriture hors du projet.
    let linked =
        |dir: &Path| std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink());
    if path.parent().is_some_and(linked) {
        return Err(wrong("is in a folder that is a symbolic link".into()));
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({})", path.display(), e)),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(wrong("is a symbolic link".into()))
        }
        Ok(meta) if !meta.is_file() => return Err(wrong("is not a file".into())),
        Ok(_) => {}
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("{} cannot be read ({})", path.display(), e))?;
    let text = String::from_utf8(bytes).map_err(|_| wrong("is not UTF-8 text".into()))?;
    let root = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(root)) => root,
        Ok(_) => return Err(wrong("is not a JSON object".into())),
        Err(e) => return Err(wrong(format!("is not valid JSON ({})", e))),
    };
    let entries = match root.get(KEY) {
        None => Map::new(),
        Some(Value::Object(entries)) => entries.clone(),
        Some(_) => return Err(wrong(format!("has a \"{}\" that is not an object", KEY))),
    };
    Ok(Some((text, entries)))
}

fn unsafe_edit() -> String {
    UNSAFE_EDIT.to_string()
}

/// Ajoute une entrée `"name-only"` par nom de `names` au `skillOverrides` du texte JSON
/// `text` (un objet), sans rien changer d'autre. Rend le nouveau texte, et vrai quand il a
/// fallu créer la clé. Un nom déjà présent est une erreur : il appartient à l'utilisateur.
pub fn add(text: &str, names: &[String]) -> Result<(String, bool), String> {
    let mut expected: Value = serde_json::from_str(text).map_err(|_| unsafe_edit())?;
    let item = json!(NAME_ONLY).to_string();
    let mut current = text.to_string();
    let mut created = false;
    for name in names {
        if !writable_name(name) {
            return Err(unsafe_edit());
        }
        let entries = expected
            .as_object_mut()
            .ok_or_else(unsafe_edit)?
            .entry(KEY)
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(unsafe_edit)?;
        if entries.insert(name.clone(), json!(NAME_ONLY)).is_some() {
            return Err(unsafe_edit());
        }
        let root = skip_ws(current.as_bytes(), 0);
        let (root_members, root_close) = members(&current, root).ok_or_else(unsafe_edit)?;
        let style = style_of(&current, root, &root_members);
        current = match root_members.iter().find(|member| member.key == KEY) {
            None => {
                created = true;
                let render = |indent: &str, multiline: bool| {
                    if !multiline {
                        return format!("{{\"{}\": {}}}", name, item);
                    }
                    format!(
                        "{{{nl}{indent}{unit}\"{name}\": {item}{nl}{indent}}}",
                        nl = style.newline,
                        unit = style.unit,
                    )
                };
                insert_member(
                    &current,
                    (root, root_close),
                    &root_members,
                    KEY,
                    &style,
                    render,
                )
            }
            Some(object) => {
                let (inner, close) = members(&current, object.value).ok_or_else(unsafe_edit)?;
                insert_member(
                    &current,
                    (object.value, close),
                    &inner,
                    name,
                    &style,
                    |_, _| item.clone(),
                )
            }
        };
    }
    (serde_json::from_str::<Value>(&current).ok().as_ref() == Some(&expected))
        .then_some((current, created))
        .ok_or_else(unsafe_edit)
}

/// Retire les entrées `names` du `skillOverrides` du texte JSON `text`, sans rien changer
/// d'autre. `drop_key` : la clé, si elle en devient vide, est retirée avec elles (McpHub
/// l'avait créée).
pub fn remove(text: &str, names: &[String], drop_key: bool) -> Result<String, String> {
    let mut expected: Value = serde_json::from_str(text).map_err(|_| unsafe_edit())?;
    let mut current = text.to_string();
    for name in names {
        let root = skip_ws(current.as_bytes(), 0);
        let (root_members, _) = members(&current, root).ok_or_else(unsafe_edit)?;
        let Some(object) = root_members.iter().find(|member| member.key == KEY) else {
            break;
        };
        let (inner, close) = members(&current, object.value).ok_or_else(unsafe_edit)?;
        let Some(index) = inner.iter().position(|member| member.key == *name) else {
            continue;
        };
        let (start, end) = cut((object.value, close), &inner, index);
        current.replace_range(start..end, "");
        expected[KEY]
            .as_object_mut()
            .ok_or_else(unsafe_edit)?
            .remove(name);
    }
    let emptied = expected
        .get(KEY)
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty);
    if drop_key && emptied {
        let root = skip_ws(current.as_bytes(), 0);
        let (root_members, root_close) = members(&current, root).ok_or_else(unsafe_edit)?;
        let at = root_members
            .iter()
            .position(|member| member.key == KEY)
            .ok_or_else(unsafe_edit)?;
        let (start, end) = cut((root, root_close), &root_members, at);
        current.replace_range(start..end, "");
        expected
            .as_object_mut()
            .ok_or_else(unsafe_edit)?
            .remove(KEY);
    }
    (serde_json::from_str::<Value>(&current).ok().as_ref() == Some(&expected))
        .then_some(current)
        .ok_or_else(unsafe_edit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    /// Ajoute puis retire : le fichier revient à son texte de départ, octet pour octet.
    fn round_trip(original: &str, expected_after_add: &str, expected_created: bool) {
        let (added, created) = add(original, &names(&["demo-skill", "other-skill"])).unwrap();
        assert_eq!(added, expected_after_add);
        assert_eq!(created, expected_created);
        assert_eq!(
            remove(&added, &names(&["demo-skill", "other-skill"]), created).unwrap(),
            original
        );
    }

    #[test]
    fn les_entrees_s_ajoutent_sans_toucher_au_reste_du_fichier() {
        // Le fichier que Claude Code tient : ses permissions restent telles quelles.
        round_trip(
            "{\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls *)\"\n    ]\n  }\n}\n",
            "{\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls *)\"\n    ]\n  },\n  \"skillOverrides\": {\n    \"demo-skill\": \"name-only\",\n    \"other-skill\": \"name-only\"\n  }\n}\n",
            true,
        );
        // Une clé déjà là, avec une entrée de l'utilisateur : elle reste, la clé aussi.
        round_trip(
            "{\n    \"skillOverrides\": {\n        \"mine\": \"off\"\n    },\n    \"z\": 1\n}",
            "{\n    \"skillOverrides\": {\n        \"mine\": \"off\",\n        \"demo-skill\": \"name-only\",\n        \"other-skill\": \"name-only\"\n    },\n    \"z\": 1\n}",
            false,
        );
        round_trip(
            "{\"skillOverrides\":{\"mine\":\"on\"},\"z\":1}",
            "{\"skillOverrides\":{\"mine\":\"on\",\"demo-skill\": \"name-only\",\"other-skill\": \"name-only\"},\"z\":1}",
            false,
        );
        round_trip(
            "{\r\n\t\"a\": 1\r\n}\r\n",
            "{\r\n\t\"a\": 1,\r\n\t\"skillOverrides\": {\r\n\t\t\"demo-skill\": \"name-only\",\r\n\t\t\"other-skill\": \"name-only\"\r\n\t}\r\n}\r\n",
            true,
        );
        round_trip(
            "{}\n",
            "{\n  \"skillOverrides\": {\n    \"demo-skill\": \"name-only\",\n    \"other-skill\": \"name-only\"\n  }\n}\n",
            true,
        );
    }

    #[test]
    fn une_cle_vide_de_l_utilisateur_reste_apres_le_retrait() {
        let original = "{\n  \"skillOverrides\": {}\n}\n";
        let (added, created) = add(original, &names(&["demo-skill"])).unwrap();
        assert_eq!(
            added,
            "{\n  \"skillOverrides\": {\n    \"demo-skill\": \"name-only\"\n  }\n}\n"
        );
        assert!(!created);
        assert_eq!(
            remove(&added, &names(&["demo-skill"]), created).unwrap(),
            original
        );
        // Créée par McpHub puis enrichie à la main : elle n'est plus vide, elle reste.
        let shared = "{\"skillOverrides\":{\"demo-skill\":\"name-only\",\"mine\":\"off\"}}";
        assert_eq!(
            remove(shared, &names(&["demo-skill", "absent"]), true).unwrap(),
            "{\"skillOverrides\":{\"mine\":\"off\"}}"
        );
        assert_eq!(remove("{}", &names(&["demo-skill"]), true).unwrap(), "{}");
    }

    #[test]
    fn un_texte_ambigu_ou_un_nom_deja_pris_n_est_pas_modifie() {
        // Deux clés `skillOverrides` : l'analyse garde la seconde, le texte montre la première.
        let twice = "{\"skillOverrides\":{\"a\":\"off\"},\"skillOverrides\":{}}";
        assert!(add(twice, &names(&["demo-skill"])).is_err());
        assert!(add("[]", &names(&["demo-skill"])).is_err());
        assert!(add("{\"skillOverrides\": 3}", &names(&["demo-skill"])).is_err());
        // Déjà présent, quelle que soit sa valeur : il appartient à l'utilisateur.
        assert!(add(
            "{\"skillOverrides\":{\"demo-skill\":\"on\"}}",
            &names(&["demo-skill"])
        )
        .is_err());
        assert!(add("{}", &names(&["with \"quote\""])).is_err());
        assert!(writable_name("demo-skill_2.x"));
        assert!(!writable_name("back\\slash"));
        assert!(!writable_name(""));
    }

    #[test]
    fn la_lecture_refuse_au_moindre_doute() {
        let dir = std::env::temp_dir().join(format!("mcphub-overrides-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.local.json");
        assert_eq!(read(&file), Ok(None));
        std::fs::write(&file, "{\"skillOverrides\":{\"a\":\"off\"},\"b\":1}").unwrap();
        let (_, entries) = read(&file).unwrap().unwrap();
        assert_eq!(entries.get("a"), Some(&json!("off")));
        for (content, said) in [
            ("{not json", "not valid JSON"),
            ("[]", "not a JSON object"),
            ("{\"skillOverrides\":[]}", "not an object"),
        ] {
            std::fs::write(&file, content).unwrap();
            let refused = read(&file).unwrap_err();
            assert!(
                refused.contains(said) && refused.contains("not modified"),
                "{}",
                refused
            );
        }
        std::fs::write(&file, [0xff, 0xfe]).unwrap();
        assert!(read(&file).unwrap_err().contains("UTF-8"));
        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::fs::write(&file, "{}").unwrap();
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(read(&link).unwrap_err().contains("symbolic link"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
