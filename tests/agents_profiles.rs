//! `McpHub agents profiles` (« project skills ») lancé comme processus enfant dans un HOME
//! jetable, sur des projets jetables. Jamais `~/.McpHub`, `~/.claude` ni un vrai projet : le
//! dossier des agents, `config.json`, `projects.json` et l'état vivent sous le HOME d'essai.
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const BIN: &str = env!("CARGO_BIN_EXE_McpHub");
const SETTINGS: &str = ".claude/settings.local.json";

struct Home(PathBuf);

impl Home {
    /// Un HOME d'essai : six skills, un skill de plugin, trois familles et un noyau.
    fn new(name: &str) -> Home {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mcphub-profiles-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // canonicalize : /var contre /private/var sous macOS.
        let home = Home(dir.canonicalize().unwrap());
        for skill in [
            "commit-helper",
            "flutter-layout",
            "lone-skill",
            "release-notes",
            "store-listing",
            "svelte-forms",
        ] {
            home.write(
                &format!(".McpHub/agents/skills/{}/SKILL.md", skill),
                &format!(
                    "---\nname: {}\ndescription: Use when the task is about {}, with its checklist and its pitfalls.\n---\n# {}\n",
                    skill, skill, skill
                ),
            );
        }
        home.write(
            ".McpHub/agents/plugins/kit/skills/audit/SKILL.md",
            "---\nname: audit\ndescription: Audit a change.\n---\n# Audit\n",
        );
        home.write(
            ".McpHub/agents/profiles.json",
            &serde_json::to_string_pretty(&json!({
                "core": ["commit-helper"],
                "families": {
                    "mobile": {"skills": ["flutter-layout", "store-listing"], "signs": ["flutter"]},
                    "web": {"skills": ["svelte-forms"], "signs": ["sveltekit"]},
                    "docs": {"skills": ["release-notes", "kit:audit"], "files": ["docs/"]},
                },
            }))
            .unwrap(),
        );
        home.enable(true);
        home
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.p(rel)).unwrap_or_else(|e| panic!("{}: {}", rel, e))
    }

    /// Le réglage `agents.projectSkills`.
    fn enable(&self, on: bool) {
        self.write(
            ".McpHub/config.json",
            &json!({"servers": {}, "settings": {"agents": {"projectSkills": on}}}).to_string(),
        );
    }

    /// Un projet jetable qui porte les fichiers `files`, connu de `projects.json`.
    fn project(&self, name: &str, files: &[&str]) -> PathBuf {
        let dir = self.p(&format!("code/{}", name));
        std::fs::create_dir_all(&dir).unwrap();
        for file in files {
            self.write(&format!("code/{}/{}", name, file), "");
        }
        self.know(name, &dir);
        dir
    }

    /// Ajoute `dir` aux projets de `projects.json`.
    fn know(&self, name: &str, dir: &Path) {
        let path = self.p(".McpHub/projects.json");
        let mut doc: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({"projects": {}}));
        doc["projects"][name] = json!({"workspaces": [dir]});
        std::fs::write(path, doc.to_string()).unwrap();
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", std::env::temp_dir());
        command
    }

    /// `McpHub agents profiles ...` : code de sortie, sortie standard et sortie d'erreur.
    fn profiles(&self, args: &[&str]) -> (i32, String, String) {
        let out = self
            .command(BIN)
            .args(["agents", "profiles"])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// La même commande avec `--json`, qui doit réussir : son document.
    fn json(&self, args: &[&str]) -> Value {
        let (code, out, err) = self.profiles(&[args, &["--json"]].concat());
        assert_eq!(code, 0, "{:?}: {}{}", args, out, err);
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{}: {}", e, out))
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self
            .command("git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn state(&self) -> PathBuf {
        self.p(".McpHub/agents-state/state/project-skills.json")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Le projet de racine `root` dans un document de `list` ou d'une passe.
fn project<'a>(doc: &'a Value, root: &Path) -> &'a Value {
    doc["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["root"] == root.display().to_string())
        .unwrap_or_else(|| panic!("{} not in {}", root.display(), doc))
}

fn overrides(dir: &Path) -> Value {
    let text = std::fs::read_to_string(dir.join(SETTINGS)).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["skillOverrides"].clone()
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn les_familles_detectees_decident_de_ce_qui_est_reduit_dans_chaque_projet() {
    let home = Home::new("detect");
    let app = home.project("app", &["pubspec.yaml"]);
    let site = home.project("site", &["svelte.config.js", "docs/index.md"]);
    let plain = home.project("plain", &["README.md"]);

    let list = home.json(&["list"]);
    assert_eq!(list["enabled"], true);
    assert_eq!(list["exists"], true);
    assert_eq!(list["core"], json!(["commit-helper"]));
    assert_eq!(list["unassigned"], 1, "lone-skill");
    // Le skill de plugin nommé dans une famille est signalé, jamais proposé à la réduction.
    let docs = &list["families"].as_array().unwrap()[0];
    assert_eq!(docs["name"], "docs");
    assert_eq!(docs["unknown_skills"], json!(["kit:audit"]));
    assert!(list["plugin_note"]
        .as_str()
        .unwrap()
        .contains("skillOverrides"));
    assert_eq!(list["estimated"], true);

    let found = project(&list, &app);
    assert_eq!(found["names"], json!(["app"]));
    assert_eq!(
        found["families"],
        json!([{"name": "mobile", "reason": "pubspec.yaml"}])
    );
    assert_eq!(found["visible"], 4);
    assert_eq!(
        found["reduced_skills"],
        json!(["release-notes", "svelte-forms"])
    );
    assert_eq!(found["written"], 0);
    assert_eq!(found["pending"], 2);
    assert!(
        found["listing_tokens_estimated_after"].as_u64().unwrap()
            < found["listing_tokens_estimated_before"].as_u64().unwrap()
    );
    // Plusieurs familles à la fois, chacune avec sa raison.
    assert_eq!(
        project(&list, &site)["families"],
        json!([
            {"name": "docs", "reason": "docs/"},
            {"name": "web", "reason": "svelte.config.js"},
        ])
    );
    // Aucune famille : tout ce qui est dans une famille est réduit, le reste reste.
    let none = project(&list, &plain);
    assert_eq!(none["families"], json!([]));
    assert_eq!(
        none["reduced_skills"],
        json!([
            "flutter-layout",
            "release-notes",
            "store-listing",
            "svelte-forms"
        ])
    );

    // Un essai à blanc dit ce qui serait fait et n'écrit rien.
    let dry = home.json(&["apply", "--dry-run"]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(
        project(&dry, &app)["added"],
        json!(["release-notes", "svelte-forms"])
    );
    assert!(!app.join(".claude").exists() && !home.state().exists());

    let applied = home.json(&["apply"]);
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["changed"], 3);
    assert_eq!(
        home.read("code/app/.claude/settings.local.json"),
        "{\n  \"skillOverrides\": {\n    \"release-notes\": \"name-only\",\n    \"svelte-forms\": \"name-only\"\n  }\n}\n"
    );
    assert_eq!(
        overrides(&site),
        json!({"flutter-layout": "name-only", "store-listing": "name-only"})
    );
    // Jamais "off", jamais le noyau, le skill sans famille ni le skill de plugin.
    let written = overrides(&plain);
    assert_eq!(written.as_object().unwrap().len(), 4);
    assert!(written
        .as_object()
        .unwrap()
        .values()
        .all(|value| value == "name-only"));
    let after = home.json(&["list"]);
    assert_eq!(project(&after, &plain)["written"], 4);
    assert_eq!(project(&after, &plain)["pending"], 0);

    // Le détail d'un dossier, et le texte de la liste.
    let shown = home.json(&["show", app.to_str().unwrap()]);
    assert_eq!(shown["known"], true);
    assert_eq!(
        shown["visible_skills"],
        json!([
            "commit-helper",
            "flutter-layout",
            "lone-skill",
            "store-listing"
        ])
    );
    let (code, text, _) = home.profiles(&["list"]);
    assert_eq!(code, 0);
    assert!(text.contains("Project skills: on"), "{}", text);
    assert!(
        text.contains("mobile (because of pubspec.yaml)"),
        "{}",
        text
    );
    assert!(
        text.contains("(estimated)") && text.contains("/context"),
        "{}",
        text
    );
}

#[test]
fn une_passe_a_vide_n_ecrit_rien() {
    let home = Home::new("idle");
    let app = home.project("app", &["pubspec.yaml"]);
    home.project("plain", &[]);
    home.json(&["apply"]);
    let watched = [
        app.join(SETTINGS),
        home.p("code/plain/.claude/settings.local.json"),
        home.state(),
        home.p(".McpHub/agents/profiles.json"),
    ];
    let before: Vec<SystemTime> = watched.iter().map(|path| mtime(path)).collect();
    let texts: Vec<String> = watched
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let again = home.json(&["apply"]);
    assert_eq!(again["changed"], 0);
    assert_eq!(again["ok"], true);
    for ((path, time), text) in watched.iter().zip(&before).zip(&texts) {
        assert_eq!(mtime(path), *time, "{} rewritten", path.display());
        assert_eq!(&std::fs::read_to_string(path).unwrap(), text);
    }
    // Aucun fichier temporaire ni copie laissé dans le projet.
    let left: Vec<String> = std::fs::read_dir(app.join(".claude"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["settings.local.json"]);
}

#[test]
fn les_entrees_de_l_utilisateur_et_le_reste_du_fichier_ne_bougent_pas() {
    let home = Home::new("user");
    let plain = home.project("plain", &[]);
    // Le fichier que Claude Code tient, avec deux réglages de l'utilisateur sur des skills que
    // McpHub aurait réduits, à une mise en page qui n'est pas celle de McpHub.
    let original = "{\n    \"permissions\": {\n        \"allow\": [\"Bash(ls *)\", \"Read(./docs/**)\"],\n        \"deny\": []\n    },\n    \"skillOverrides\": {\n        \"svelte-forms\": \"off\",\n        \"release-notes\": \"on\"\n    },\n    \"env\": {\"DEMO\": \"1\"}\n}";
    home.write("code/plain/.claude/settings.local.json", original);

    let applied = home.json(&["apply"]);
    let change = project(&applied, &plain);
    assert_eq!(change["added"], json!(["flutter-layout", "store-listing"]));
    assert_eq!(change["kept"], json!(["release-notes", "svelte-forms"]));
    // Seules les deux entrées de McpHub s'ajoutent : tout le reste est là, octet pour octet.
    let expected = original.replace(
        "        \"release-notes\": \"on\"\n",
        "        \"release-notes\": \"on\",\n        \"flutter-layout\": \"name-only\",\n        \"store-listing\": \"name-only\"\n",
    );
    assert_eq!(
        home.read("code/plain/.claude/settings.local.json"),
        expected
    );
    // Une copie du fichier d'avant la première modification est gardée dans l'état.
    let note = change["notes"][0].as_str().unwrap();
    let copy = note
        .strip_prefix("Copy of the file as it was: ")
        .expect(note);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), original);

    // L'utilisateur reprend une entrée de McpHub : elle devient la sienne.
    let edited = expected.replace(
        "\"store-listing\": \"name-only\"",
        "\"store-listing\": \"user-invocable-only\"",
    );
    home.write("code/plain/.claude/settings.local.json", &edited);
    home.json(&["apply"]);
    assert_eq!(home.read("code/plain/.claude/settings.local.json"), edited);

    // Le retrait ne reprend que ce qui est encore à McpHub ; la clé, qui existait, reste.
    home.enable(false);
    let cleared = home.json(&["clear"]);
    assert_eq!(
        project(&cleared, &plain)["removed"],
        json!(["flutter-layout"])
    );
    assert_eq!(
        home.read("code/plain/.claude/settings.local.json"),
        original.replace(
            "        \"release-notes\": \"on\"\n",
            "        \"release-notes\": \"on\",\n        \"store-listing\": \"user-invocable-only\"\n",
        )
    );
    assert!(
        !home.state().exists()
            || !home
                .read(".McpHub/agents-state/state/project-skills.json")
                .contains("plain")
    );
}

#[test]
fn un_fichier_suivi_par_git_n_est_jamais_modifie() {
    let home = Home::new("tracked");
    let app = home.project("app", &[]);
    let tracked = "{\n  \"permissions\": {\"allow\": []}\n}\n";
    home.write("code/app/.claude/settings.local.json", tracked);
    home.git(&app, &["init", "--quiet"]);
    home.git(&app, &["add", "-A"]);
    home.git(&app, &["commit", "--quiet", "-m", "init"]);

    for args in [&["apply", "--dry-run"][..], &["apply"][..]] {
        let pass = home.json(args);
        assert_eq!(pass["ok"], false);
        let refused = project(&pass, &app)["refused"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(refused.contains("tracked by git"), "{}", refused);
        assert!(
            refused.contains("never edits a versioned file"),
            "{}",
            refused
        );
        assert_eq!(project(&pass, &app)["added"], json!([]));
    }
    assert_eq!(home.read("code/app/.claude/settings.local.json"), tracked);
    assert_eq!(home.git(&app, &["status", "--porcelain"]), "");
    assert!(!home.read("code/app/.git/info/exclude").contains(".claude"));
    // Le refus est retenu : la liste (qui ne lance pas git) le montre.
    let list = home.json(&["list"]);
    assert!(project(&list, &app)["refused"]
        .as_str()
        .unwrap()
        .contains("tracked by git"));
    let (_, text, _) = home.profiles(&["apply"]);
    assert!(
        text.contains("✗") && text.contains("tracked by git"),
        "{}",
        text
    );
}

#[test]
fn un_fichier_ni_suivi_ni_ignore_est_exclu_localement() {
    let home = Home::new("exclude");
    let app = home.project("app", &["pubspec.yaml"]);
    home.git(&app, &["init", "--quiet"]);
    home.write("code/app/.gitignore", "build/\n");
    home.git(&app, &["add", "-A"]);
    home.git(&app, &["commit", "--quiet", "-m", "init"]);
    // Un dossier du dépôt : le fichier va à la racine git, pas dans le sous-dossier.
    std::fs::create_dir_all(app.join("lib/src")).unwrap();
    home.know("app", &app.join("lib/src"));

    let applied = home.json(&["apply"]);
    let change = project(&applied, &app);
    assert_eq!(change["added"], json!(["release-notes", "svelte-forms"]));
    assert!(change["notes"][0]
        .as_str()
        .unwrap()
        .contains(".git/info/exclude"));
    assert!(app.join(SETTINGS).is_file() && !app.join("lib/src/.claude").exists());
    let exclude = home.read("code/app/.git/info/exclude");
    assert_eq!(exclude.matches("/.claude/settings.local.json\n").count(), 1);
    // Rien à commiter, et le `.gitignore` du projet n'a pas changé.
    assert_eq!(home.git(&app, &["status", "--porcelain"]), "");
    assert_eq!(home.read("code/app/.gitignore"), "build/\n");

    // Une famille de plus à réduire : le fichier est déjà exclu, la ligne n'est pas doublée.
    let profiles = home
        .read(".McpHub/agents/profiles.json")
        .replace("\"core\": [\n    \"commit-helper\"\n  ]", "\"core\": []");
    home.write(".McpHub/agents/profiles.json", &profiles);
    home.json(&["apply"]);
    assert_eq!(
        home.read("code/app/.git/info/exclude")
            .matches(".claude")
            .count(),
        1
    );

    // Déjà ignoré par le projet : `.git/info/exclude` n'est pas touché.
    let ignored = home.project("ignored", &[]);
    home.git(&ignored, &["init", "--quiet"]);
    home.write("code/ignored/.gitignore", ".claude/settings.local.json\n");
    let before = home.read("code/ignored/.git/info/exclude");
    let applied = home.json(&["apply"]);
    assert_eq!(project(&applied, &ignored)["notes"], json!([]));
    assert_eq!(home.read("code/ignored/.git/info/exclude"), before);
    assert!(ignored.join(SETTINGS).is_file());
}

#[test]
fn un_fichier_douteux_est_refuse_sans_etre_touche() {
    let home = Home::new("doubt");
    let plain = home.project("plain", &[]);
    for (content, said) in [
        ("{\"skillOverrides\": {", "not valid JSON"),
        ("[1, 2]", "not a JSON object"),
        (
            "{\"skillOverrides\": [\"flutter-layout\"]}",
            "not an object",
        ),
        (
            "{\"skillOverrides\": {\"mine\": \"off\"}, \"skillOverrides\": {}}",
            "could not be edited safely",
        ),
    ] {
        home.write("code/plain/.claude/settings.local.json", content);
        let pass = home.json(&["apply"]);
        assert_eq!(pass["ok"], false, "{}", content);
        let refused = project(&pass, &plain)["refused"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(refused.contains(said), "{} -> {}", content, refused);
        assert!(refused.contains("not modified"), "{}", refused);
        assert_eq!(home.read("code/plain/.claude/settings.local.json"), content);
    }
    // Un lien symbolique n'est pas suivi.
    std::fs::remove_file(plain.join(SETTINGS)).unwrap();
    home.write("elsewhere.json", "{}\n");
    std::os::unix::fs::symlink(home.p("elsewhere.json"), plain.join(SETTINGS)).unwrap();
    let pass = home.json(&["apply"]);
    assert!(project(&pass, &plain)["refused"]
        .as_str()
        .unwrap()
        .contains("symbolic link"));
    assert_eq!(home.read("elsewhere.json"), "{}\n");

    // Un fichier source invalide : une erreur, et rien n'est posé ni retiré.
    std::fs::remove_file(plain.join(SETTINGS)).unwrap();
    let good = home.read(".McpHub/agents/profiles.json");
    home.json(&["apply"]);
    let written = home.read("code/plain/.claude/settings.local.json");
    home.write(
        ".McpHub/agents/profiles.json",
        &good.replace("\"flutter\"", "\"python\""),
    );
    let (code, out, _) = home.profiles(&["apply", "--json"]);
    assert_eq!(code, 1, "{}", out);
    let answer: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(answer["code"], "failed");
    assert!(answer["error"]
        .as_str()
        .unwrap()
        .contains("not a built-in sign"));
    assert_eq!(home.read("code/plain/.claude/settings.local.json"), written);
    assert!(home.json(&["list"])["error"]
        .as_str()
        .unwrap()
        .contains("not a built-in sign"));
}

#[test]
fn eteindre_la_fonction_reprend_les_entrees_et_ce_qui_avait_ete_cree() {
    let home = Home::new("off");
    let fresh = home.project("fresh", &[]);
    let kept_dir = home.project("kept-dir", &[".claude/commands/hello.md"]);
    let shared = home.project("shared", &[]);
    home.write(
        "code/shared/.claude/settings.local.json",
        "{\n  \"model\": \"demo\"\n}\n",
    );
    home.json(&["apply"]);
    assert!(fresh.join(SETTINGS).is_file() && kept_dir.join(SETTINGS).is_file());
    // Claude Code écrit ses permissions dans un fichier que McpHub avait créé : il reste.
    let grown = home
        .read("code/kept-dir/.claude/settings.local.json")
        .replace(
            "{\n  \"skillOverrides\"",
            "{\n  \"permissions\": {\"allow\": [\"Bash(ls *)\"]},\n  \"skillOverrides\"",
        );
    home.write("code/kept-dir/.claude/settings.local.json", &grown);

    // Éteinte : la commande refuse d'écrire, l'essai à blanc reste permis.
    home.enable(false);
    let (code, out, _) = home.profiles(&["apply", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(
        serde_json::from_str::<Value>(out.trim()).unwrap()["code"],
        "disabled"
    );
    assert_eq!(home.json(&["apply", "--dry-run"])["enabled"], false);

    let cleared = home.json(&["clear"]);
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["changed"], 3);
    // Créé par McpHub et vide : le fichier part, et le dossier `.claude` qu'il avait créé aussi.
    assert!(!fresh.join(".claude").exists());
    // Le dossier existait, ou le fichier porte autre chose : ils restent, sans la clé.
    assert!(kept_dir.join(".claude/commands/hello.md").is_file());
    assert_eq!(
        home.read("code/kept-dir/.claude/settings.local.json"),
        "{\n  \"permissions\": {\"allow\": [\"Bash(ls *)\"]}\n}\n"
    );
    assert_eq!(
        home.read("code/shared/.claude/settings.local.json"),
        "{\n  \"model\": \"demo\"\n}\n"
    );
    assert!(shared.join(SETTINGS).is_file());
    assert_eq!(
        home.read(".McpHub/agents-state/state/project-skills.json")
            .trim(),
        "{\n  \"projects\": {}\n}"
    );
    let (_, text, _) = home.profiles(&["clear"]);
    assert!(text.contains("nothing to remove"), "{}", text);
}

#[test]
fn un_projet_sorti_de_la_liste_perd_les_entrees_de_mcphub() {
    let home = Home::new("gone");
    let app = home.project("app", &["pubspec.yaml"]);
    let plain = home.project("plain", &[]);
    home.json(&["apply"]);
    assert!(app.join(SETTINGS).is_file() && plain.join(SETTINGS).is_file());

    // `projects.json` illisible : aucun projet n'est dit sorti, rien n'est retiré.
    let known = home.read(".McpHub/projects.json");
    home.write(".McpHub/projects.json", "{broken");
    let pass = home.json(&["apply"]);
    assert!(pass["notes"][0]
        .as_str()
        .unwrap()
        .contains("left as they are"));
    assert!(app.join(SETTINGS).is_file() && plain.join(SETTINGS).is_file());

    let mut doc: Value = serde_json::from_str(&known).unwrap();
    doc["projects"].as_object_mut().unwrap().remove("plain");
    home.write(".McpHub/projects.json", &doc.to_string());
    let pass = home.json(&["apply"]);
    assert_eq!(
        project(&pass, &plain)["removed"].as_array().unwrap().len(),
        4
    );
    assert!(!plain.join(".claude").exists());
    assert!(app.join(SETTINGS).is_file());

    // Fichier source absent : la fonction ne pose rien, et reprend ce qu'elle avait posé.
    std::fs::remove_file(home.p(".McpHub/agents/profiles.json")).unwrap();
    let list = home.json(&["list"]);
    assert_eq!(list["exists"], false);
    let pass = home.json(&["apply"]);
    assert_eq!(pass["ok"], true);
    assert!(!app.join(".claude").exists());
    assert_eq!(home.json(&["apply"])["projects"], json!([]));
}

#[test]
fn un_dossier_donne_et_sa_surcharge_sont_retenus_dans_le_fichier_source() {
    let home = Home::new("explicit");
    let extra = home.p("elsewhere/demo");
    std::fs::create_dir_all(extra.join("packages/ui")).unwrap();
    home.write("elsewhere/demo/pubspec.yaml", "");
    let arg = extra.join("packages/ui");
    let arg = arg.to_str().unwrap();

    // Inconnu : `show` le décrit sans rien écrire.
    let shown = home.json(&["show", arg]);
    assert_eq!(shown["known"], false);
    assert_eq!(
        shown["root"],
        extra.join("packages/ui").display().to_string()
    );
    assert!(!home
        .read(".McpHub/agents/profiles.json")
        .contains("elsewhere"));
    home.json(&["apply", arg, "--dry-run"]);
    assert!(!home
        .read(".McpHub/agents/profiles.json")
        .contains("elsewhere"));

    // Avec git, la racine du projet est la racine du dépôt.
    home.git(&extra, &["init", "--quiet"]);
    let applied = home.json(&["apply", arg]);
    assert_eq!(applied["projects"].as_array().unwrap().len(), 1);
    assert_eq!(
        project(&applied, &extra)["added"],
        json!(["release-notes", "svelte-forms"])
    );
    assert!(applied["notes"][0].as_str().unwrap().contains("now listed"));
    let source: Value = serde_json::from_str(&home.read(".McpHub/agents/profiles.json")).unwrap();
    assert_eq!(source["projects"][extra.to_str().unwrap()], json!({}));
    // Le reste du fichier source est gardé.
    assert_eq!(source["core"], json!(["commit-helper"]));
    assert_eq!(source["families"]["mobile"]["signs"], json!(["flutter"]));

    // Surcharge écrite à la main : `web` forcée, `mobile` exclue.
    let mut edited = source.clone();
    edited["projects"][extra.to_str().unwrap()] = json!({"force": ["web"], "exclude": ["mobile"]});
    home.write(".McpHub/agents/profiles.json", &edited.to_string());
    let list = home.json(&["list"]);
    let found = project(&list, &extra);
    assert_eq!(found["explicit"], true);
    assert_eq!(
        found["families"],
        json!([{"name": "web", "reason": "forced"}])
    );
    assert_eq!(found["detected_but_excluded"], json!(["mobile"]));
    home.json(&["apply"]);
    assert_eq!(
        overrides(&extra),
        json!({
            "flutter-layout": "name-only",
            "release-notes": "name-only",
            "store-listing": "name-only",
        })
    );

    // `clear <dossier>` reprend les entrées et note le projet « off » : la passe suivante le laisse.
    let cleared = home.json(&["clear", extra.to_str().unwrap()]);
    assert!(cleared["notes"][0]
        .as_str()
        .unwrap()
        .contains("marked \"off\""));
    assert!(!extra.join(".claude").exists());
    let source: Value = serde_json::from_str(&home.read(".McpHub/agents/profiles.json")).unwrap();
    assert_eq!(source["projects"][extra.to_str().unwrap()]["off"], true);
    assert_eq!(project(&home.json(&["apply"]), &extra)["changed"], false);
    assert!(!extra.join(".claude").exists());
    // `apply <dossier>` le reprend.
    home.json(&["apply", extra.to_str().unwrap()]);
    assert!(extra.join(SETTINGS).is_file());

    // Ce qui n'est pas un dossier de projet est refusé.
    for bad in [
        "relative/path",
        home.p("missing").to_str().unwrap(),
        home.0.to_str().unwrap(),
    ] {
        let (code, out, _) = home.profiles(&["apply", bad, "--json"]);
        assert_eq!(code, 2, "{}: {}", bad, out);
        assert_eq!(
            serde_json::from_str::<Value>(out.trim()).unwrap()["code"],
            "invalid"
        );
    }
    let (code, _, err) = home.profiles(&["frobnicate"]);
    assert_eq!(code, 2);
    assert!(err.contains("Unknown command"), "{}", err);
}

#[test]
fn les_cles_de_l_utilisateur_un_dossier_lie_et_un_dossier_disparu_sont_respectes() {
    let home = Home::new("kept");
    let plain = home.project("plain", &[]);
    let away = home.project("away", &[]);

    // Une clé que McpHub ne connaît pas, dans une famille : gardée quand il réécrit le fichier.
    let mut source: Value =
        serde_json::from_str(&home.read(".McpHub/agents/profiles.json")).unwrap();
    source["families"]["mobile"]["description"] = json!("my note");
    source["note"] = json!("mine");
    home.write(".McpHub/agents/profiles.json", &source.to_string());
    home.json(&["apply"]);
    home.json(&["clear", plain.to_str().unwrap()]);
    let rewritten: Value =
        serde_json::from_str(&home.read(".McpHub/agents/profiles.json")).unwrap();
    assert_eq!(rewritten["families"]["mobile"]["description"], "my note");
    assert_eq!(rewritten["note"], "mine");
    assert_eq!(
        rewritten["projects"][plain.to_str().unwrap()],
        json!({"off": true})
    );
    assert_eq!(rewritten["families"], source["families"]);

    // Un dossier `.claude` lié mènerait l'écriture hors du projet : refusé.
    let linked = home.project("linked", &[]);
    std::fs::create_dir_all(home.p("outside")).unwrap();
    std::os::unix::fs::symlink(home.p("outside"), linked.join(".claude")).unwrap();
    let pass = home.json(&["apply"]);
    let refused = project(&pass, &linked)["refused"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        refused.contains("folder that is a symbolic link"),
        "{}",
        refused
    );
    assert_eq!(std::fs::read_dir(home.p("outside")).unwrap().count(), 0);

    // Un dossier introuvable un temps (disque débranché) : à son retour, McpHub sait encore
    // quelles entrées sont les siennes et les reprend.
    assert!(away.join(SETTINGS).is_file());
    std::fs::rename(&away, home.p("code/away-unplugged")).unwrap();
    let pass = home.json(&["apply"]);
    assert!(pass["notes"]
        .to_string()
        .contains("not a folder on this machine"));
    assert!(home
        .read(".McpHub/agents-state/state/project-skills.json")
        .contains("code/away\""));
    std::fs::rename(home.p("code/away-unplugged"), &away).unwrap();
    home.enable(false);
    home.json(&["clear"]);
    assert!(!away.join(".claude").exists());
}
