//! `McpHub agents setup`, `sync`, `uninstall` et `list-tools` lancés comme processus enfants
//! dans un HOME jetable, avec un environnement vide (ni CLAUDE_CONFIG_DIR, ni CODEX_HOME, ...,
//! ni le vrai PATH). Jamais les dossiers `~/.McpHub` et `~/.MemoryPilot` ni les outils de
//! l'utilisateur. Un HOME neuf range le dossier des agents dans celui du hub
//! (`~/.McpHub/agents`) ; l'ancien emplacement et `agents move` ont leurs essais en fin de
//! fichier.
#![cfg(unix)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_McpHub");

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mcphub-agents-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // canonicalize : /var contre /private/var sous macOS.
        Home(dir.canonicalize().unwrap())
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = Command::new(BIN)
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.p("bin"))
            .env("TMPDIR", std::env::temp_dir())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?} failed: {}\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn stdout(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.run(args).stdout).into_owned()
    }

    /// Comme `run`, avec des variables en plus et sans exiger le succès : code de sortie,
    /// sortie standard et sortie d'erreur.
    fn run_env(&self, args: &[&str], vars: &[(&str, &Path)]) -> (i32, String, String) {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.p("bin"))
            .env("TMPDIR", std::env::temp_dir());
        for (key, value) in vars {
            command.env(key, value);
        }
        let out = command.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Comme `run`, avec `git` dans le PATH et sans exiger le succès : code de sortie, sortie
    /// standard et sortie d'erreur.
    fn run_with_git(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(BIN)
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.path_with_git())
            .env("TMPDIR", std::env::temp_dir())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn path_with_git(&self) -> String {
        format!("{}:/usr/bin:/bin", self.p("bin").display())
    }

    /// Une commande `git` dans `dir`, avec une identité d'essai et sans la configuration de
    /// l'utilisateur.
    fn git(&self, dir: &Path, args: &[&str]) {
        let out = Command::new("git")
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
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.path_with_git())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn mkdirs(&self, rels: &[&str]) {
        for rel in rels {
            std::fs::create_dir_all(self.p(rel)).unwrap();
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.p(rel)).unwrap_or_else(|e| panic!("{}: {}", rel, e))
    }

    fn add_skill(&self, name: &str) {
        self.write(
            &format!(".McpHub/agents/skills/{}/SKILL.md", name),
            &format!(
                "---\nname: {}\ndescription: test skill\n---\nDo it.\n",
                name
            ),
        );
    }

    fn add_legacy_skill(&self, name: &str) {
        self.write(
            &format!(".MemoryPilot/agents/skills/{}/SKILL.md", name),
            &skill_md(name),
        );
    }

    fn manifest(&self) -> Value {
        serde_json::from_str(&self.read(".McpHub/agents/.manifest.json")).unwrap()
    }

    fn rules(&self) -> PathBuf {
        self.p(".McpHub/agents/rules/AGENTS.md")
    }

    fn all_tools(&self) {
        self.mkdirs(&[
            ".claude",
            ".cursor",
            ".codex",
            ".gemini",
            ".copilot",
            ".config/opencode",
            "Documents/Cline",
            ".roo",
            ".codeium/windsurf",
        ]);
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_link_to(link: &Path, target: &Path) -> bool {
    std::fs::read_link(link)
        .map(|t| t == target)
        .unwrap_or(false)
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            if entry.file_type().unwrap().is_dir() {
                out.push(format!("{}/", rel));
                walk(base, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn mtimes(paths: &[PathBuf]) -> Vec<SystemTime> {
    paths
        .iter()
        .map(|p| std::fs::symlink_metadata(p).unwrap().modified().unwrap())
        .collect()
}

#[test]
fn une_installation_neuve_cree_un_dossier_vide() {
    let home = Home::new("fresh");
    let out = home.stdout(&["agents", "setup"]);
    let agents = home.p(".McpHub/agents");
    assert_eq!(
        files_under(&agents),
        vec![
            ".manifest.json",
            "catalog.json",
            "rules/",
            "rules/AGENTS.md",
            "skills/",
            "vendor/"
        ]
    );
    let rules = home.read(".McpHub/agents/rules/AGENTS.md");
    let trimmed = rules.trim();
    assert!(
        trimmed.starts_with("<!--")
            && trimmed.ends_with("-->")
            && trimmed.matches("-->").count() == 1,
        "{}",
        rules
    );
    assert!(
        out.contains("rules/AGENTS.md") && out.contains("SKILL.md") && out.contains("Wired: none"),
        "{}",
        out
    );
    assert!(out.contains("Claude Desktop"), "{}", out);
    // Rien de détecté : rien d'autre n'est écrit dans HOME.
    assert_eq!(
        files_under(&home.0),
        vec![
            ".McpHub/",
            ".McpHub/agents/",
            ".McpHub/agents/.manifest.json",
            ".McpHub/agents/catalog.json",
            ".McpHub/agents/rules/",
            ".McpHub/agents/rules/AGENTS.md",
            ".McpHub/agents/skills/",
            ".McpHub/agents/vendor/",
            "bin/"
        ]
    );
}

#[test]
fn list_tools_ne_montre_que_les_outils_detectes() {
    let home = Home::new("detect");
    home.mkdirs(&[".claude", ".codex"]);
    home.write("bin/gemini", "");
    let out = home.stdout(&["agents", "list-tools"]);
    assert_eq!(
        out,
        "claude\tClaude Code\ncodex\tCodex\ngemini\tGemini CLI\n"
    );
    assert!(
        !home.p(".McpHub").exists() && !home.p(".MemoryPilot").exists(),
        "list-tools must not write"
    );
}

#[test]
fn relancer_ne_cree_aucun_doublon() {
    let home = Home::new("rerun");
    home.all_tools();
    home.run(&["agents", "setup"]);
    home.add_skill("alpha");
    for _ in 0..2 {
        home.run(&["agents", "setup"]);
    }
    let rules = home.rules().display().to_string();
    let import = format!("@{}", rules);
    assert_eq!(home.read(".claude/CLAUDE.md").matches(&import).count(), 1);
    let gemini = home.read(".gemini/GEMINI.md");
    assert_eq!(gemini.matches("MemoryPilot agents: begin").count(), 1);
    assert!(!gemini.contains(&import), "{}", gemini);
    assert_eq!(
        home.read(".codex/AGENTS.md")
            .matches("MemoryPilot agents: begin")
            .count(),
        1
    );
    assert_eq!(
        home.read(".copilot/copilot-instructions.md")
            .matches("MemoryPilot agents: begin")
            .count(),
        1
    );
    assert_eq!(
        home.read(".config/devin/AGENTS.md")
            .matches("MemoryPilot agents: begin")
            .count(),
        1
    );
    let opencode: Value =
        serde_json::from_str(&home.read(".config/opencode/opencode.json")).unwrap();
    assert_eq!(opencode["instructions"], serde_json::json!([rules]));
    assert!(is_link_to(
        &home.p(".claude/skills/alpha"),
        &home.p(".McpHub/agents/skills/alpha")
    ));
    assert!(is_link_to(
        &home.p(".agents/skills/alpha"),
        &home.p(".McpHub/agents/skills/alpha")
    ));
    assert!(is_link_to(
        &home.p("Documents/Cline/Rules/memorypilot-agents.md"),
        &home.rules()
    ));
    assert!(is_link_to(
        &home.p(".roo/rules/memorypilot-agents.md"),
        &home.rules()
    ));
    assert!(
        !home.p(".cursor/skills").exists(),
        "nothing in ~/.cursor/skills"
    );
    let mdc = home.read(".cursor/rules/agents.mdc");
    assert!(
        mdc.starts_with("---\ndescription: ") && mdc.contains("\nglobs:\nalwaysApply: true\n---\n"),
        "{}",
        mdc
    );
    let manifest = home.manifest();
    let entries = manifest["entries"].as_array().unwrap();
    let mut paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    let total = paths.len();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), total, "duplicate manifest entries");
}

#[test]
fn les_fichiers_existants_et_les_noms_pris_sont_gardes() {
    let home = Home::new("existing");
    home.mkdirs(&[".claude", ".codex"]);
    home.write(".claude/CLAUDE.md", "# My own rules\n\nBe brief.\n");
    home.write(".codex/AGENTS.md", "# Codex rules of mine\n");
    // Le dossier d'un utilisateur déjà en place, avec ses propres règles et skills.
    home.write(".McpHub/agents/rules/AGENTS.md", "Always write tests.\n");
    home.add_skill("deploy");
    home.add_skill("review");
    home.add_skill("adopted");
    // Noms pris : un vrai dossier de skill pour Claude, un lien étranger pour les autres.
    home.write(
        ".claude/skills/deploy/SKILL.md",
        "user's own deploy skill\n",
    );
    std::fs::create_dir_all(home.p(".agents/skills")).unwrap();
    std::os::unix::fs::symlink("/elsewhere/review", home.p(".agents/skills/review")).unwrap();
    // Déjà lié à agents/ (comme sur une machine réglée à la main) : adopté.
    std::os::unix::fs::symlink(
        home.p(".McpHub/agents/skills/adopted"),
        home.p(".claude/skills/adopted"),
    )
    .unwrap();

    let out = home.stdout(&["agents", "setup", "--tools", "claude,codex"]);
    assert!(out.contains("left as is"), "{}", out);
    assert!(
        out.contains("skipped: ~/.claude/skills/deploy (name already taken)"),
        "{}",
        out
    );
    assert!(
        out.contains("skipped: ~/.agents/skills/review (name already taken)"),
        "{}",
        out
    );
    assert_eq!(
        home.read(".McpHub/agents/rules/AGENTS.md"),
        "Always write tests.\n"
    );
    assert!(
        !home.p(".McpHub/agents/vendor").exists(),
        "existing folder untouched"
    );
    assert_eq!(
        home.read(".claude/skills/deploy/SKILL.md"),
        "user's own deploy skill\n"
    );
    assert_eq!(
        std::fs::read_link(home.p(".agents/skills/review")).unwrap(),
        PathBuf::from("/elsewhere/review")
    );
    assert!(is_link_to(
        &home.p(".claude/skills/review"),
        &home.p(".McpHub/agents/skills/review")
    ));
    assert!(is_link_to(
        &home.p(".agents/skills/deploy"),
        &home.p(".McpHub/agents/skills/deploy")
    ));
    let claude = home.read(".claude/CLAUDE.md");
    assert!(
        claude.starts_with("# My own rules\n\nBe brief.\n\n<!-- MemoryPilot agents"),
        "{}",
        claude
    );
    let codex = home.read(".codex/AGENTS.md");
    assert!(
        codex.starts_with("# Codex rules of mine\n\n<!-- MemoryPilot agents: begin -->")
            && codex.contains("Always write tests."),
        "{}",
        codex
    );
    let manifest = home.manifest();
    let adopted = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["path"]
                .as_str()
                .unwrap()
                .ends_with(".claude/skills/adopted")
        })
        .expect("adopted link recorded");
    assert_eq!(adopted["adopted"], true);
    assert!(!manifest.to_string().contains(".claude/skills/deploy"));

    // Désinstallation complète : seul ce que nous avons ajouté part. Le lien adopté était là
    // avant McpHub : il reste, et le compte rendu le dit.
    let out = home.stdout(&["agents", "uninstall"]);
    assert!(
        out.contains("kept: ~/.claude/skills/adopted: link was there before McpHub, left in place"),
        "{}",
        out
    );
    assert_eq!(
        home.read(".claude/CLAUDE.md"),
        "# My own rules\n\nBe brief.\n"
    );
    assert_eq!(home.read(".codex/AGENTS.md"), "# Codex rules of mine\n");
    assert_eq!(
        home.read(".claude/skills/deploy/SKILL.md"),
        "user's own deploy skill\n"
    );
    assert_eq!(
        std::fs::read_link(home.p(".agents/skills/review")).unwrap(),
        PathBuf::from("/elsewhere/review")
    );
    assert!(std::fs::symlink_metadata(home.p(".claude/skills/review")).is_err());
    assert!(
        is_link_to(
            &home.p(".claude/skills/adopted"),
            &home.p(".McpHub/agents/skills/adopted")
        ),
        "a link the user made is not McpHub's to remove"
    );
    assert_eq!(home.manifest()["entries"], serde_json::json!([]));
    assert_eq!(
        home.read(".McpHub/agents/rules/AGENTS.md"),
        "Always write tests.\n"
    );
    assert!(home.p(".McpHub/agents/skills/deploy/SKILL.md").is_file());
}

#[test]
fn un_claude_md_lie_n_est_pas_ecrit() {
    let home = Home::new("symlinked");
    home.write("dotfiles/CLAUDE.md", "# kept in dotfiles\n");
    home.mkdirs(&[".claude"]);
    std::os::unix::fs::symlink(home.p("dotfiles/CLAUDE.md"), home.p(".claude/CLAUDE.md")).unwrap();
    let out = home.stdout(&["agents", "setup", "--tools", "claude"]);
    assert!(out.contains("is a symbolic link"), "{}", out);
    assert_eq!(home.read("dotfiles/CLAUDE.md"), "# kept in dotfiles\n");
}

#[test]
fn sync_branche_les_nouveaux_skills_puis_n_ecrit_rien() {
    let home = Home::new("sync");
    home.mkdirs(&[".claude", ".codex", ".cursor"]);
    home.run(&["agents", "setup"]);
    home.add_skill("fresh");
    home.run(&["agents", "sync"]);
    let claude_link = home.p(".claude/skills/fresh");
    let shared_link = home.p(".agents/skills/fresh");
    assert!(is_link_to(
        &claude_link,
        &home.p(".McpHub/agents/skills/fresh")
    ));
    assert!(is_link_to(
        &shared_link,
        &home.p(".McpHub/agents/skills/fresh")
    ));
    assert!(!home.p(".cursor/skills").exists());

    let watched = vec![
        home.p(".McpHub/agents/.manifest.json"),
        home.p(".claude/CLAUDE.md"),
        home.p(".codex/AGENTS.md"),
        home.p(".cursor/rules/agents.mdc"),
        claude_link.clone(),
        shared_link.clone(),
    ];
    let before = mtimes(&watched);
    let files_before = files_under(&home.0);
    std::thread::sleep(Duration::from_millis(30));
    let runs = 20;
    let started = Instant::now();
    for _ in 0..runs {
        home.run(&["agents", "sync"]);
    }
    let per_run = started.elapsed() / runs;
    println!(
        "agents sync with nothing to do: {:?} per run (debug build, process spawn included)",
        per_run
    );
    assert_eq!(mtimes(&watched), before, "a no-op sync wrote something");
    assert_eq!(files_under(&home.0), files_before);
    assert!(per_run < Duration::from_millis(200), "{:?}", per_run);

    // Un skill supprimé est débranché à la synchronisation suivante.
    std::fs::remove_dir_all(home.p(".McpHub/agents/skills/fresh")).unwrap();
    home.run(&["agents", "sync"]);
    assert!(std::fs::symlink_metadata(&claude_link).is_err());
    assert!(std::fs::symlink_metadata(&shared_link).is_err());
}

#[test]
fn sync_n_echoue_jamais() {
    let home = Home::new("sync-errors");
    // Pas de manifeste : rien n'est écrit.
    home.run(&["agents", "sync"]);
    assert_eq!(files_under(&home.0), vec!["bin/"]);
    home.write(".McpHub/agents/.manifest.json", "{ not json");
    let out = home.run(&["agents", "sync"]);
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    assert!(home
        .read(".McpHub/agents-state/logs/agents-sync.log")
        .contains("sync:"));
}

#[test]
fn un_changement_de_regles_regenere_les_copies() {
    let home = Home::new("regen");
    home.mkdirs(&[".cursor", ".codex", ".copilot"]);
    home.write(".copilot/copilot-instructions.md", "Mine first.\n");
    home.run(&["agents", "setup"]);
    std::fs::write(home.rules(), "Use tabs.\n").unwrap();
    home.run(&["agents", "sync"]);
    let mdc = home.read(".cursor/rules/agents.mdc");
    assert!(mdc.ends_with("---\nUse tabs.\n"), "{}", mdc);
    let codex = home.read(".codex/AGENTS.md");
    assert!(
        codex.contains("Use tabs.") && !codex.contains("Your personal rules"),
        "{}",
        codex
    );
    let copilot = home.read(".copilot/copilot-instructions.md");
    assert!(
        copilot.starts_with("Mine first.\n\n<!-- MemoryPilot agents: begin -->")
            && copilot.contains("Use tabs."),
        "{}",
        copilot
    );
    assert_eq!(copilot.matches("MemoryPilot agents: begin").count(), 1);

    // Une copie modifiée à la main n'est jamais écrasée.
    std::fs::write(home.p(".cursor/rules/agents.mdc"), "my edit\n").unwrap();
    std::fs::write(home.rules(), "Use spaces.\n").unwrap();
    home.run(&["agents", "sync"]);
    assert_eq!(home.read(".cursor/rules/agents.mdc"), "my edit\n");
    assert!(home.read(".codex/AGENTS.md").contains("Use spaces."));
}

/// Remet Gemini CLI comme une version précédente l'avait branché : les règles importées par
/// une ligne `@chemin` sous son commentaire marqueur dans `gemini_md`, l'entrée `import` au
/// manifeste, et une empreinte d'avant le changement de branchement.
fn gemini_wired_by_import(home: &Home, gemini_md: &str, created_file: bool) -> String {
    let import = format!(
        "<!-- MemoryPilot agents: your rules, imported from MemoryPilot -->\n@{}\n",
        home.rules().display()
    );
    home.write(".gemini/GEMINI.md", &gemini_md.replace("{import}", &import));
    let mut manifest = home.manifest();
    let entries = manifest["entries"].as_array_mut().unwrap();
    let noted = entries
        .iter_mut()
        .find(|entry| entry["tool"] == "gemini")
        .expect("gemini entry");
    assert_eq!(noted["kind"], "block");
    *noted = serde_json::json!({
        "kind": "import",
        "tool": "gemini",
        "path": home.p(".gemini/GEMINI.md"),
        "text": import,
        "created_file": created_file,
    });
    manifest["inputs"] = "fingerprint of the previous wiring".into();
    home.write(
        ".McpHub/agents/.manifest.json",
        &serde_json::to_string_pretty(&manifest).unwrap(),
    );
    import
}

fn gemini_entries(home: &Home) -> Vec<String> {
    home.manifest()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["tool"] == "gemini")
        .map(|entry| entry["kind"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn gemini_recoit_les_regles_en_bloc_a_cote_du_contenu_de_l_utilisateur() {
    let home = Home::new("gemini-block");
    home.mkdirs(&[".gemini"]);
    home.write(".gemini/GEMINI.md", "Gemini own.\n");
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    let out = home.stdout(&["agents", "setup"]);
    assert!(
        out.contains("write rules block in ~/.gemini/GEMINI.md"),
        "{}",
        out
    );
    // Aucune ligne d'import : Gemini CLI refuse un chemin hors de ~/.gemini.
    assert_eq!(
        home.read(".gemini/GEMINI.md"),
        "Gemini own.\n\n<!-- MemoryPilot agents: begin -->\n<!-- Generated from ~/.McpHub/agents/rules/AGENTS.md by MemoryPilot: edit that file, not this block. -->\nBe brief.\n<!-- MemoryPilot agents: end -->\n"
    );
    assert_eq!(gemini_entries(&home), ["block"]);
    std::fs::write(home.rules(), "Be precise.\n").unwrap();
    home.run(&["agents", "sync"]);
    let gemini = home.read(".gemini/GEMINI.md");
    assert!(
        gemini.starts_with("Gemini own.\n\n") && gemini.contains("Be precise."),
        "{}",
        gemini
    );
    assert!(!gemini.contains("Be brief."), "{}", gemini);
    home.run(&["agents", "uninstall"]);
    assert_eq!(home.read(".gemini/GEMINI.md"), "Gemini own.\n");
}

#[test]
fn l_import_pose_dans_gemini_md_devient_un_bloc_sans_toucher_au_reste() {
    let home = Home::new("gemini-migrate");
    home.mkdirs(&[".gemini"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.run(&["agents", "setup"]);
    let import = gemini_wired_by_import(
        &home,
        "# Mine\n\nBefore.\n\n{import}\nAfter, with `code` and a [link](https://example.com).\n",
        false,
    );
    let kept = "# Mine\n\nBefore.\n\nAfter, with `code` and a [link](https://example.com).\n";

    // Un essai à blanc annonce la migration sans rien écrire.
    let before = home.read(".gemini/GEMINI.md");
    let out = home.stdout(&["agents", "setup", "--dry-run"]);
    assert!(
        out.contains("would remove rules import from ~/.gemini/GEMINI.md")
            && out.contains("would write rules block in ~/.gemini/GEMINI.md"),
        "{}",
        out
    );
    assert_eq!(home.read(".gemini/GEMINI.md"), before);
    assert_eq!(gemini_entries(&home), ["import"]);

    // La synchronisation suivante retire l'import et pose le bloc, une fois.
    home.run(&["agents", "sync"]);
    let gemini = home.read(".gemini/GEMINI.md");
    assert_eq!(
        gemini,
        format!(
            "{}\n<!-- MemoryPilot agents: begin -->\n<!-- Generated from ~/.McpHub/agents/rules/AGENTS.md by MemoryPilot: edit that file, not this block. -->\nBe brief.\n<!-- MemoryPilot agents: end -->\n",
            kept
        )
    );
    assert!(!gemini.contains(&import) && !gemini.contains("imported from MemoryPilot"));
    assert_eq!(gemini_entries(&home), ["block"]);
    let log = home.read(".McpHub/agents-state/logs/agents-sync.log");
    assert!(
        log.contains("remove rules import from ~/.gemini/GEMINI.md")
            && log.contains("write rules block in ~/.gemini/GEMINI.md"),
        "{}",
        log
    );

    // Relancer n'écrit plus rien et ne double rien.
    let watched = vec![
        home.p(".gemini/GEMINI.md"),
        home.p(".McpHub/agents/.manifest.json"),
    ];
    let written = mtimes(&watched);
    std::thread::sleep(Duration::from_millis(30));
    home.run(&["agents", "sync"]);
    home.run(&["agents", "setup"]);
    assert_eq!(home.read(".gemini/GEMINI.md"), gemini);
    assert_eq!(mtimes(&watched[..1]), written[..1]);

    home.run(&["agents", "uninstall"]);
    assert_eq!(home.read(".gemini/GEMINI.md"), kept);
}

#[test]
fn un_gemini_md_cree_pour_l_import_ne_garde_que_le_bloc() {
    let home = Home::new("gemini-migrate-created");
    home.mkdirs(&[".gemini"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.run(&["agents", "setup"]);
    gemini_wired_by_import(&home, "{import}", true);
    home.run(&["agents", "sync"]);
    let gemini = home.read(".gemini/GEMINI.md");
    assert!(
        gemini.starts_with("<!-- MemoryPilot agents: begin -->\n")
            && gemini.ends_with("Be brief.\n<!-- MemoryPilot agents: end -->\n"),
        "{}",
        gemini
    );
    assert_eq!(gemini_entries(&home), ["block"]);
    // Le fichier n'existait que pour McpHub : le débranchement le retire.
    home.run(&["agents", "uninstall"]);
    assert!(!home.p(".gemini/GEMINI.md").exists());
}

#[test]
fn un_gemini_md_lie_est_ecrit_dans_le_fichier_reel_et_reste_un_lien() {
    let home = Home::new("gemini-linked");
    home.mkdirs(&[".gemini", ".config/devin"]);
    home.write("dotfiles/GEMINI.md", "My gemini.\n");
    home.write("dotfiles/DEVIN.md", "My devin.\n");
    std::os::unix::fs::symlink(home.p("dotfiles/GEMINI.md"), home.p(".gemini/GEMINI.md")).unwrap();
    std::os::unix::fs::symlink(
        home.p("dotfiles/DEVIN.md"),
        home.p(".config/devin/AGENTS.md"),
    )
    .unwrap();
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.run(&["agents", "setup"]);
    for (link, real) in [
        (".gemini/GEMINI.md", "dotfiles/GEMINI.md"),
        (".config/devin/AGENTS.md", "dotfiles/DEVIN.md"),
    ] {
        assert!(is_link_to(&home.p(link), &home.p(real)), "{}", link);
        let text = home.read(real);
        assert!(
            text.starts_with("My ")
                && text.ends_with("Be brief.\n<!-- MemoryPilot agents: end -->\n"),
            "{}",
            text
        );
    }

    // L'import d'une version précédente est retiré du fichier réel, pas laissé derrière le lien.
    let import = gemini_wired_by_import(&home, "My gemini.\n\n{import}", false);
    assert!(is_link_to(
        &home.p(".gemini/GEMINI.md"),
        &home.p("dotfiles/GEMINI.md")
    ));
    home.run(&["agents", "sync"]);
    assert!(is_link_to(
        &home.p(".gemini/GEMINI.md"),
        &home.p("dotfiles/GEMINI.md")
    ));
    let text = home.read("dotfiles/GEMINI.md");
    assert!(!text.contains(&import), "{}", text);
    assert!(
        text.starts_with("My gemini.\n\n<!-- MemoryPilot agents: begin -->"),
        "{}",
        text
    );
    assert_eq!(text.matches("MemoryPilot agents: begin").count(), 1);

    home.run(&["agents", "uninstall"]);
    assert_eq!(home.read("dotfiles/GEMINI.md"), "My gemini.\n");
    assert_eq!(home.read("dotfiles/DEVIN.md"), "My devin.\n");
    assert!(is_link_to(
        &home.p(".gemini/GEMINI.md"),
        &home.p("dotfiles/GEMINI.md")
    ));

    // Un lien qui ne mène nulle part n'est pas remplacé par un fichier.
    std::fs::remove_file(home.p("dotfiles/GEMINI.md")).unwrap();
    let out = home.stdout(&["agents", "setup", "--tools", "gemini"]);
    assert!(
        out.contains("~/.gemini/GEMINI.md is a symbolic link to a missing file: not modified"),
        "{}",
        out
    );
    assert!(std::fs::read_link(home.p(".gemini/GEMINI.md")).is_ok());
    assert!(out.contains("! Gemini CLI, rules: not written."), "{}", out);
}

#[test]
fn ce_qui_a_disparu_depuis_n_est_plus_dit_ecrit() {
    let home = Home::new("gone");
    home.mkdirs(&[".gemini", ".codex"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.add_skill("alpha");
    let out = home.stdout(&["agents", "setup"]);
    assert!(!out.contains("  ! "), "{}", out);
    assert_eq!(
        home.stdout(&["agents", "list-tools"]),
        "codex\tCodex\ngemini\tGemini CLI\n"
    );
    // Ce qui a été effacé n'est plus dit écrit, jusqu'à la synchronisation qui le remet.
    std::fs::remove_file(home.p(".gemini/GEMINI.md")).unwrap();
    std::fs::remove_file(home.p(".agents/skills/alpha")).unwrap();
    let listed = home.stdout(&["agents", "list-tools"]);
    for expected in [
        "# Gemini CLI, rules: not written. McpHub wrote this, and it is no longer there.",
        "# Gemini CLI, skills: not written.",
        "# Codex, skills: not written.",
    ] {
        assert!(listed.contains(expected), "{:?} in:\n{}", expected, listed);
    }
    assert!(!listed.contains("# Codex, rules"), "{}", listed);
    assert!(
        listed.contains("Missing, put back by the next sync (use Sync now): alpha."),
        "{}",
        listed
    );
    // La synchronisation le remet, sans que les règles aient changé.
    home.run(&["agents", "sync"]);
    assert!(home.p(".gemini/GEMINI.md").is_file());
    assert!(is_link_to(
        &home.p(".agents/skills/alpha"),
        &home.p(".McpHub/agents/skills/alpha")
    ));
    assert_eq!(
        home.stdout(&["agents", "list-tools"]),
        "codex\tCodex\ngemini\tGemini CLI\n"
    );
    // `agents setup` aussi.
    std::fs::remove_file(home.p(".gemini/GEMINI.md")).unwrap();
    home.run(&["agents", "setup"]);
    assert!(home.p(".gemini/GEMINI.md").is_file());
    assert_eq!(
        home.stdout(&["agents", "list-tools"]),
        "codex\tCodex\ngemini\tGemini CLI\n"
    );

    // Un AGENTS.override.md prend la place d'AGENTS.md chez Codex.
    home.write(".codex/AGENTS.override.md", "Override.\n");
    let listed = home.stdout(&["agents", "list-tools"]);
    assert!(
        listed.contains("# Codex, rules: written, not guaranteed to be read. ~/.codex/AGENTS.override.md exists"),
        "{}",
        listed
    );
}

#[test]
fn un_import_modifie_a_la_main_reste_a_cote_du_bloc() {
    let home = Home::new("gemini-migrate-edited");
    home.mkdirs(&[".gemini"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.run(&["agents", "setup"]);
    gemini_wired_by_import(&home, "{import}", false);
    // L'utilisateur a réécrit le commentaire : ce texte n'est plus celui que McpHub a posé.
    let edited = home
        .read(".gemini/GEMINI.md")
        .replace("your rules, imported from MemoryPilot", "my rules");
    home.write(".gemini/GEMINI.md", &edited);
    home.run(&["agents", "sync"]);
    let gemini = home.read(".gemini/GEMINI.md");
    assert!(
        gemini.starts_with(&edited) && gemini.matches("MemoryPilot agents: begin").count() == 1,
        "{}",
        gemini
    );
    assert_eq!(gemini_entries(&home), ["block"]);
}

#[test]
fn chaque_reserve_a_sa_ligne_dans_la_sortie() {
    let home = Home::new("caveats");
    home.mkdirs(&[".cursor", ".codex"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    // Avant tout branchement, la liste dit déjà la réserve connue, en commentaire.
    let listed = home.stdout(&["agents", "list-tools"]);
    assert!(
        listed.starts_with(
            "cursor\tCursor\ncodex\tCodex\n# Cursor, rules: written, not guaranteed to be read."
        ),
        "{}",
        listed
    );
    assert_eq!(listed.lines().count(), 3, "{}", listed);

    let out = home.stdout(&["agents", "setup"]);
    let caveats: Vec<&str> = out
        .lines()
        .filter(|line| line.starts_with("  ! "))
        .collect();
    assert_eq!(caveats.len(), 1, "{}", out);
    assert!(
        caveats[0].starts_with("  ! Cursor, rules: written, not guaranteed to be read.")
            && caveats[0].contains("self-hosted workers")
            && caveats[0].ends_with("Paste your rules in Cursor: Customize → Rules → User Rules."),
        "{}",
        out
    );
    assert!(
        out.contains("A session that is already open keeps the rules it loaded when it started"),
        "{}",
        out
    );
    assert!(!out.to_lowercase().contains("verified"), "{}", out);

    // Des règles au-delà de la limite que Codex documente : il n'est plus dit qu'il les lit.
    std::fs::write(home.rules(), "Be brief, at length.\n".repeat(1700)).unwrap();
    home.run(&["agents", "sync"]);
    assert!(home.read(".codex/AGENTS.md").len() > 32 * 1024);
    let listed = home.stdout(&["agents", "list-tools"]);
    assert!(
        listed.contains("# Codex, rules: written, not guaranteed to be read. This file is 36 KiB. Codex stops reading instructions once they reach 32 KiB"),
        "{}",
        listed
    );

    // Sans outil branché, rien à redire.
    let out = home.stdout(&["agents", "uninstall"]);
    assert!(!out.contains("  ! "), "{}", out);
}

#[test]
fn windsurf_devenu_devin_est_detecte_et_recoit_les_regles() {
    // Chacun de ces signes suffit à proposer l'outil.
    for (tag, dir, command) in [
        ("devin-config", Some(".config/devin"), None),
        ("devin-home", Some(".devin"), None),
        ("devin-legacy", Some(".codeium/windsurf"), None),
        ("devin-cli", None, Some("bin/devin")),
        ("devin-editor", None, Some("bin/windsurf")),
    ] {
        let home = Home::new(tag);
        if let Some(dir) = dir {
            home.mkdirs(&[dir]);
        }
        if let Some(command) = command {
            home.write(command, "");
        }
        assert_eq!(
            home.stdout(&["agents", "list-tools"]),
            "windsurf\tWindsurf / Devin\n",
            "{}",
            tag
        );
    }

    let home = Home::new("devin-rules");
    home.mkdirs(&[".config/devin"]);
    home.write(".config/devin/AGENTS.md", "# My Global Rules\n\n- Mine.\n");
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.add_skill("alpha");
    let out = home.stdout(&["agents", "setup"]);
    assert!(
        out.contains("write rules block in ~/.config/devin/AGENTS.md"),
        "{}",
        out
    );
    assert_eq!(
        home.read(".config/devin/AGENTS.md"),
        "# My Global Rules\n\n- Mine.\n\n<!-- MemoryPilot agents: begin -->\n<!-- Generated from ~/.McpHub/agents/rules/AGENTS.md by MemoryPilot: edit that file, not this block. -->\nBe brief.\n<!-- MemoryPilot agents: end -->\n"
    );
    assert!(is_link_to(
        &home.p(".agents/skills/alpha"),
        &home.p(".McpHub/agents/skills/alpha")
    ));
    std::fs::write(home.rules(), "Be precise.\n").unwrap();
    home.run(&["agents", "sync"]);
    let rules = home.read(".config/devin/AGENTS.md");
    assert!(
        rules.contains("Be precise.") && !rules.contains("Be brief."),
        "{}",
        rules
    );
    assert_eq!(rules.matches("MemoryPilot agents: begin").count(), 1);
    home.run(&["agents", "uninstall"]);
    assert_eq!(
        home.read(".config/devin/AGENTS.md"),
        "# My Global Rules\n\n- Mine.\n"
    );
}

#[test]
fn un_windsurf_deja_branche_recoit_ses_regles_a_la_synchronisation_suivante() {
    let home = Home::new("devin-existing");
    home.mkdirs(&[".codeium/windsurf"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.run(&["agents", "setup"]);
    // Comme une version précédente l'avait laissé : branché, sans aucune règle posée.
    std::fs::remove_dir_all(home.p(".config/devin")).unwrap();
    let mut manifest = home.manifest();
    assert_eq!(manifest["tools"], serde_json::json!(["windsurf"]));
    manifest["entries"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| entry["tool"] != "windsurf");
    manifest["inputs"] = "fingerprint of the previous wiring".into();
    home.write(
        ".McpHub/agents/.manifest.json",
        &serde_json::to_string_pretty(&manifest).unwrap(),
    );
    home.run(&["agents", "sync"]);
    let rules = home.read(".config/devin/AGENTS.md");
    assert!(
        rules.starts_with("<!-- MemoryPilot agents: begin -->\n")
            && rules.ends_with("Be brief.\n<!-- MemoryPilot agents: end -->\n"),
        "{}",
        rules
    );
    // Le fichier n'existait que pour McpHub : le débranchement le retire.
    home.run(&["agents", "uninstall"]);
    assert!(!home.p(".config/devin/AGENTS.md").exists());
}

#[test]
fn desinstaller_un_outil_puis_tous() {
    let home = Home::new("uninstall");
    home.all_tools();
    home.write(".codex/AGENTS.md", "# Codex own\n");
    home.write(".gemini/GEMINI.md", "Gemini own.\n");
    home.write(
        ".config/opencode/opencode.json",
        "{\n  \"theme\": \"dark\",\n  \"instructions\": [\"CONTRIBUTING.md\"]\n}\n",
    );
    home.write(".agents/skills/mine/SKILL.md", "not ours\n");
    home.run(&["agents", "setup"]);
    home.add_skill("one");
    home.run(&["agents", "sync"]);

    let out = home.stdout(&["agents", "uninstall", "--tools", "codex"]);
    assert!(out.contains("Unwired: Codex"), "{}", out);
    assert_eq!(home.read(".codex/AGENTS.md"), "# Codex own\n");
    assert!(home
        .read(".gemini/GEMINI.md")
        .contains("MemoryPilot agents"));
    assert!(home
        .read(".claude/CLAUDE.md")
        .contains("MemoryPilot agents"));
    assert!(is_link_to(
        &home.p(".agents/skills/one"),
        &home.p(".McpHub/agents/skills/one")
    ));
    assert_eq!(home.manifest()["tools"].as_array().unwrap().len(), 8);
    // Codex reste débranché à la synchronisation suivante.
    std::fs::write(home.rules(), "Changed.\n").unwrap();
    home.run(&["agents", "sync"]);
    assert_eq!(home.read(".codex/AGENTS.md"), "# Codex own\n");
    assert!(home
        .read(".copilot/copilot-instructions.md")
        .contains("Changed."));

    home.run(&["agents", "uninstall"]);
    assert_eq!(home.read(".gemini/GEMINI.md"), "Gemini own.\n");
    assert_eq!(
        home.read(".config/opencode/opencode.json"),
        "{\n  \"theme\": \"dark\",\n  \"instructions\": [\"CONTRIBUTING.md\"]\n}\n"
    );
    assert_eq!(home.read(".agents/skills/mine/SKILL.md"), "not ours\n");
    for gone in [
        ".claude/CLAUDE.md",
        ".copilot/copilot-instructions.md",
        ".config/devin/AGENTS.md",
        ".cursor/rules/agents.mdc",
        ".claude/skills/one",
        ".agents/skills/one",
        "Documents/Cline/Rules/memorypilot-agents.md",
        ".roo/rules/memorypilot-agents.md",
    ] {
        assert!(
            std::fs::symlink_metadata(home.p(gone)).is_err(),
            "{} still there",
            gone
        );
    }
    assert_eq!(home.read(".McpHub/agents/rules/AGENTS.md"), "Changed.\n");
    assert!(home.p(".McpHub/agents/skills/one/SKILL.md").is_file());
    assert_eq!(home.manifest()["tools"], serde_json::json!([]));
    // Plus rien de branché : la synchronisation ne fait rien.
    home.add_skill("two");
    home.run(&["agents", "sync"]);
    assert!(std::fs::symlink_metadata(home.p(".claude/skills/two")).is_err());
}

#[test]
fn un_essai_a_blanc_n_ecrit_rien() {
    let home = Home::new("dry");
    home.mkdirs(&[".claude"]);
    let out = home.stdout(&["agents", "setup", "--dry-run"]);
    assert!(out.contains("Dry run"), "{}", out);
    assert_eq!(files_under(&home.0), vec![".claude/", "bin/"]);
}

/// Faux `claude` dans `~/bin` : note chaque appel et tient les deux fichiers lus pour
/// savoir ce qui est installé.
fn fake_claude(home: &Home) {
    home.write(
        "bin/claude",
        r#"#!/bin/sh
PATH=/bin:/usr/bin
P="$HOME/.claude/plugins"
mkdir -p "$P"
echo "$*" >> "$HOME/claude-calls.log"
case "$1 $2 $3" in
  "plugin marketplace add") echo '{"McpHub":{}}' > "$P/known_marketplaces.json" ;;
  "plugin marketplace remove") echo '{}' > "$P/known_marketplaces.json" ;;
esac
case "$1 $2" in
  "plugin install")
    old=$(cat "$P/installed.list" 2>/dev/null)
    printf '%s\n%s\n' "$old" "$3" | grep . > "$P/installed.list" ;;
  "plugin uninstall")
    grep -vx "$3" "$P/installed.list" > "$P/installed.tmp"; mv "$P/installed.tmp" "$P/installed.list" ;;
esac
{ printf '{"plugins":{'; sep=""; while read -r id; do printf '%s"%s":[{}]' "$sep" "$id"; sep=","; done < "$P/installed.list"; printf '}}'; } > "$P/installed_plugins.json" 2>/dev/null
exit 0
"#,
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(home.p("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn claude_calls(home: &Home) -> Vec<String> {
    std::fs::read_to_string(home.p("claude-calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn les_plugins_s_installent_dans_claude_code_une_fois_pour_cursor_et_se_mettent_a_jour() {
    let home = Home::new("plugins");
    home.mkdirs(&[".claude", ".cursor"]);
    fake_claude(&home);
    home.run(&["agents", "setup", "--tools", "claude,cursor"]);
    let plugins = ".McpHub/agents/plugins";
    home.write(
        &format!("{}/kit/.claude-plugin/plugin.json", plugins),
        r#"{"name":"kit","version":"1.0.0"}"#,
    );
    home.write(
        &format!("{}/kit/skills/audit/SKILL.md", plugins),
        "---\nname: audit\n---\n",
    );
    home.write(
        &format!("{}/kit/cursor/.cursor-plugin/plugin.json", plugins),
        r#"{"name":"kit"}"#,
    );
    home.write(
        &format!("{}/solo/.claude-plugin/plugin.json", plugins),
        r#"{"name":"solo"}"#,
    );
    home.write(
        &format!("{}/solo/skills/polish/SKILL.md", plugins),
        "---\nname: polish\n---\n",
    );

    home.run(&["agents", "sync"]);
    let calls = claude_calls(&home);
    assert_eq!(
        calls,
        vec![
            format!("plugin marketplace add {}", home.p(plugins).display()),
            "plugin install kit@McpHub --scope user".to_string(),
            "plugin install solo@McpHub --scope user".to_string(),
        ]
    );
    let market: Value =
        serde_json::from_str(&home.read(&format!("{}/.claude-plugin/marketplace.json", plugins)))
            .unwrap();
    assert_eq!(market["name"], "McpHub");
    assert_eq!(market["plugins"].as_array().unwrap().len(), 2);
    // Cursor importe les plugins de Claude Code : ni variante Cursor, ni lien de skill partagé.
    assert!(
        std::fs::symlink_metadata(home.p(".cursor/plugins/local/kit")).is_err(),
        "single source: the Claude Code plugin"
    );
    assert!(std::fs::symlink_metadata(home.p(".agents/skills/polish")).is_err());
    assert!(std::fs::symlink_metadata(home.p(".agents/skills/audit")).is_err());
    let catalog: Value = serde_json::from_str(&home.read(".McpHub/agents/catalog.json")).unwrap();
    let kit = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "kit")
        .cloned()
        .unwrap();
    assert_eq!(
        (
            kit["targets"]["cursor"].as_bool(),
            kit["cursor_via"].as_str(),
            kit["status"].as_str()
        ),
        (Some(true), Some("claude_code"), Some("ok"))
    );

    home.run(&["agents", "sync"]);
    assert_eq!(
        claude_calls(&home).len(),
        3,
        "nothing changed: no claude call"
    );

    home.write(
        &format!("{}/kit/skills/audit/SKILL.md", plugins),
        "---\nname: audit\n---\nv2\n",
    );
    home.run(&["agents", "sync"]);
    assert_eq!(
        claude_calls(&home)[3..],
        [
            "plugin marketplace update McpHub".to_string(),
            "plugin update kit@McpHub --scope user --json".to_string()
        ]
    );

    home.write(&format!("{}/kit/cursor/README.md", plugins), "cursor only");
    home.run(&["agents", "sync"]);
    assert_eq!(
        claude_calls(&home).len(),
        5,
        "a change in cursor/ needs no Claude Code update"
    );

    home.run(&["agents", "uninstall", "--tools", "claude"]);
    assert_eq!(
        claude_calls(&home)[5..],
        [
            "plugin uninstall kit@McpHub --scope user".to_string(),
            "plugin uninstall solo@McpHub --scope user".to_string(),
            "plugin marketplace remove McpHub".to_string(),
        ]
    );
    assert!(!home
        .p(&format!("{}/.claude-plugin/marketplace.json", plugins))
        .exists());
    home.run(&["agents", "sync"]);
    assert!(
        is_link_to(
            &home.p(".cursor/plugins/local/kit"),
            &home.p(&format!("{}/kit/cursor", plugins))
        ),
        "Cursor alone gets its variant"
    );
    assert!(is_link_to(
        &home.p(".agents/skills/polish"),
        &home.p(&format!("{}/solo/skills/polish", plugins))
    ));
    assert!(
        std::fs::symlink_metadata(home.p(".agents/skills/audit")).is_err(),
        "kit has a Cursor variant: no shared skill link"
    );
}

#[test]
fn un_appel_claude_en_echec_est_retente_a_la_synchronisation_suivante() {
    let home = Home::new("plugins-retry");
    home.mkdirs(&[".claude"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.write(
        ".McpHub/agents/plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit"}"#,
    );
    home.run(&["agents", "sync"]);
    assert!(home
        .read(".McpHub/agents-state/logs/agents-sync.log")
        .contains("claude command not found"));
    assert_eq!(
        home.manifest()["inputs"],
        "",
        "empty print: next session retries"
    );
    fake_claude(&home);
    home.run(&["agents", "sync"]);
    assert_eq!(
        claude_calls(&home).last().unwrap(),
        "plugin install kit@McpHub --scope user"
    );
}

#[test]
fn cursor_voit_chaque_skill_une_fois() {
    let home = Home::new("cursor-once");
    home.mkdirs(&[".cursor/skills"]);
    home.add_skill("mine");
    home.add_skill("theirs");
    // Lien fait à la main vers le dossier des agents (ancien branchement) et skill d'un
    // tiers du même nom que l'un des nôtres.
    std::os::unix::fs::symlink(
        home.p(".McpHub/agents/skills/mine"),
        home.p(".cursor/skills/mine"),
    )
    .unwrap();
    home.write(".cursor/skills/theirs/SKILL.md", "---\nname: theirs\n---\n");
    home.run(&["agents", "setup", "--tools", "cursor"]);
    assert!(
        std::fs::symlink_metadata(home.p(".cursor/skills/mine")).is_err(),
        "legacy link removed"
    );
    assert!(is_link_to(
        &home.p(".agents/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));
    assert!(
        std::fs::symlink_metadata(home.p(".agents/skills/theirs")).is_err(),
        "no second copy for Cursor"
    );
    assert!(
        home.p(".cursor/skills/theirs/SKILL.md").is_file(),
        "third-party folder untouched"
    );
    home.run(&["agents", "sync"]);
    assert!(std::fs::symlink_metadata(home.p(".agents/skills/theirs")).is_err());
}

#[test]
fn cursor_lit_les_liens_de_claude_quand_les_deux_sont_branches() {
    // Cursor lit ~/.claude/skills : pas de second jeu dans ~/.agents/skills, et le jeu
    // laissé par un branchement antérieur avec Codex part quand Codex part.
    let home = Home::new("cursor-claude");
    home.mkdirs(&[".claude", ".cursor", ".codex"]);
    home.add_skill("mine");
    home.run(&["agents", "setup", "--tools", "claude,cursor,codex"]);
    assert!(
        is_link_to(
            &home.p(".agents/skills/mine"),
            &home.p(".McpHub/agents/skills/mine")
        ),
        "Codex needs the shared link"
    );
    home.run(&["agents", "uninstall", "--tools", "codex"]);
    assert!(
        std::fs::symlink_metadata(home.p(".agents/skills/mine")).is_err(),
        "no second copy for Cursor"
    );
    assert!(is_link_to(
        &home.p(".claude/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));
    let catalog: Value = serde_json::from_str(&home.read(".McpHub/agents/catalog.json")).unwrap();
    let mine = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "mine")
        .cloned()
        .unwrap();
    assert_eq!(
        (mine["targets"]["cursor"].as_bool(), mine["status"].as_str()),
        (Some(true), Some("ok"))
    );
}

#[test]
fn les_skills_de_tiers_sont_lies_sauf_si_un_skill_personnel_porte_le_nom() {
    let home = Home::new("vendor-links");
    home.mkdirs(&[".claude", ".cursor"]);
    home.add_skill("mine");
    home.write(
        ".McpHub/agents/vendor/theirs/SKILL.md",
        "---\nname: theirs\n---\n",
    );
    home.write(
        ".McpHub/agents/vendor/mine/SKILL.md",
        "---\nname: mine\n---\n",
    );
    home.run(&["agents", "setup", "--tools", "claude,cursor"]);
    assert!(is_link_to(
        &home.p(".claude/skills/theirs"),
        &home.p(".McpHub/agents/vendor/theirs")
    ));
    assert!(
        is_link_to(
            &home.p(".claude/skills/mine"),
            &home.p(".McpHub/agents/skills/mine")
        ),
        "own skill wins"
    );
    let catalog: Value = serde_json::from_str(&home.read(".McpHub/agents/catalog.json")).unwrap();
    let theirs = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "theirs")
        .cloned()
        .unwrap();
    assert_eq!(
        (
            theirs["targets"]["cursor"].as_bool(),
            theirs["status"].as_str()
        ),
        (Some(true), Some("ok"))
    );
    // Un nouveau skill de tiers est branché à la synchronisation suivante, son retrait aussi.
    home.write(
        ".McpHub/agents/vendor/later/SKILL.md",
        "---\nname: later\n---\n",
    );
    home.run(&["agents", "sync"]);
    assert!(is_link_to(
        &home.p(".claude/skills/later"),
        &home.p(".McpHub/agents/vendor/later")
    ));
    std::fs::remove_dir_all(home.p(".McpHub/agents/vendor/later")).unwrap();
    home.run(&["agents", "sync"]);
    assert!(std::fs::symlink_metadata(home.p(".claude/skills/later")).is_err());
}

#[test]
fn le_nettoyage_de_cursor_epargne_les_autres_outils_et_les_dossiers_lies() {
    // ~/.cursor/skills est lui-même un lien vers le dossier des agents : rien n'est retiré.
    let home = Home::new("cursor-linked");
    home.mkdirs(&[".cursor"]);
    home.add_skill("mine");
    std::os::unix::fs::symlink(home.p(".McpHub/agents/skills"), home.p(".cursor/skills")).unwrap();
    home.run(&["agents", "setup", "--tools", "cursor"]);
    assert!(home.p(".McpHub/agents/skills/mine/SKILL.md").is_file());
    assert!(is_link_to(
        &home.p(".agents/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));

    // Un dossier d'un tiers du même nom dans ~/.cursor/skills ne coûte pas son lien à
    // Codex ; un lien vers vendor n'est pas retiré.
    let home = Home::new("cursor-codex");
    home.mkdirs(&[".cursor/skills", ".codex"]);
    home.add_skill("foo");
    home.write(".cursor/skills/foo/SKILL.md", "---\nname: foo\n---\n");
    home.write(
        ".McpHub/agents/vendor/bar/SKILL.md",
        "---\nname: bar\n---\n",
    );
    std::os::unix::fs::symlink(
        home.p(".McpHub/agents/vendor/bar"),
        home.p(".cursor/skills/bar"),
    )
    .unwrap();
    home.run(&["agents", "setup", "--tools", "cursor,codex"]);
    assert!(
        is_link_to(
            &home.p(".agents/skills/foo"),
            &home.p(".McpHub/agents/skills/foo")
        ),
        "Codex keeps the skill"
    );
    assert!(
        is_link_to(
            &home.p(".cursor/skills/bar"),
            &home.p(".McpHub/agents/vendor/bar")
        ),
        "vendor link kept"
    );
}

/// Les lignes de `done` ou de `skipped` d'un compte rendu JSON.
fn lines(answer: &Value, key: &str) -> Vec<String> {
    answer[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn une_destination_disparue_est_remise_sans_que_les_sources_changent() {
    let home = Home::new("drift-gone");
    home.mkdirs(&[".claude", ".cursor", ".codex", ".config/opencode", ".roo"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.write(".codex/AGENTS.md", "# Mine\n");
    home.add_skill("alpha");
    home.add_skill("beta");
    home.run(&["agents", "setup"]);
    let print = home.manifest()["inputs"].as_str().unwrap().to_string();
    assert!(!print.is_empty());
    let entries = home.manifest()["entries"].clone();

    // Un outil réinstallé, une configuration restaurée, une suppression à la main : chaque
    // sorte de destination disparaît, les sources ne bougent pas.
    std::fs::remove_file(home.p(".claude/skills/alpha")).unwrap();
    std::fs::remove_file(home.p(".agents/skills/beta")).unwrap();
    home.write(".claude/CLAUDE.md", "# Restored\n");
    home.write(".codex/AGENTS.md", "# Mine\n");
    std::fs::remove_file(home.p(".cursor/rules/agents.mdc")).unwrap();
    home.write(".config/opencode/opencode.json", "{}\n");
    std::fs::remove_file(home.p(".roo/rules/memorypilot-agents.md")).unwrap();

    let answer = sync_json(&home);
    let done = lines(&answer, "done");
    for expected in [
        "link ~/.claude/skills/alpha",
        "link ~/.agents/skills/beta",
        "import rules in ~/.claude/CLAUDE.md",
        "write rules block in ~/.codex/AGENTS.md",
        "generate ~/.cursor/rules/agents.mdc",
        "add rules to ~/.config/opencode/opencode.json",
        "link ~/.roo/rules/memorypilot-agents.md",
    ] {
        assert!(
            done.contains(&expected.to_string()),
            "{} in {:?}",
            expected,
            done
        );
    }
    assert_eq!(done.len(), 7, "only what was missing: {:?}", done);
    assert_eq!(lines(&answer, "skipped"), Vec::<String>::new());
    assert!(is_link_to(
        &home.p(".claude/skills/alpha"),
        &home.p(".McpHub/agents/skills/alpha")
    ));
    assert!(home
        .read(".claude/CLAUDE.md")
        .starts_with("# Restored\n\n<!-- MemoryPilot agents"));
    assert!(home
        .read(".codex/AGENTS.md")
        .starts_with("# Mine\n\n<!-- MemoryPilot agents: begin -->"));
    assert!(home
        .read(".cursor/rules/agents.mdc")
        .ends_with("Be brief.\n"));
    assert!(home
        .read(".config/opencode/opencode.json")
        .contains("rules/AGENTS.md"));
    let manifest = home.manifest();
    assert_eq!(manifest["inputs"], print.as_str());
    assert_eq!(manifest["entries"], entries, "the same wiring is noted");
    assert_eq!(
        home.stdout(&["agents", "list-tools"])
            .lines()
            .filter(|line| line.contains("not written"))
            .count(),
        0
    );

    // Tout est en place : la passe suivante ne fait et n'écrit rien.
    let before = files_under(&home.0);
    let manifest_written = mtimes(&[home.p(".McpHub/agents/.manifest.json")]);
    std::thread::sleep(Duration::from_millis(30));
    let answer = sync_json(&home);
    assert_eq!(lines(&answer, "done"), Vec::<String>::new());
    assert_eq!(files_under(&home.0), before);
    assert_eq!(
        mtimes(&[home.p(".McpHub/agents/.manifest.json")]),
        manifest_written
    );
}

#[test]
fn une_destination_modifiee_par_quelqu_un_d_autre_n_est_pas_ecrasee() {
    let home = Home::new("drift-edited");
    home.mkdirs(&[".claude", ".cursor", ".codex"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    home.add_skill("alpha");
    home.add_skill("beta");
    home.run(&["agents", "setup", "--tools", "claude,cursor,codex"]);

    // Un lien repointé ailleurs, un bloc et un fichier généré retouchés à la main.
    home.write(
        "elsewhere/alpha/SKILL.md",
        "---\nname: alpha\n---\nTheirs.\n",
    );
    std::fs::remove_file(home.p(".claude/skills/alpha")).unwrap();
    std::os::unix::fs::symlink(home.p("elsewhere/alpha"), home.p(".claude/skills/alpha")).unwrap();
    let block = home
        .read(".codex/AGENTS.md")
        .replace("Be brief.", "Be brief, mostly.");
    home.write(".codex/AGENTS.md", &block);
    let rule = home.read(".cursor/rules/agents.mdc") + "One more line of mine.\n";
    home.write(".cursor/rules/agents.mdc", &rule);

    let answer = sync_json(&home);
    assert_eq!(lines(&answer, "done"), Vec::<String>::new());
    let skipped = lines(&answer, "skipped");
    assert_eq!(
        skipped,
        [
            "~/.claude/skills/alpha (name already taken)",
            "~/.cursor/rules/agents.mdc (file already exists or edited by hand)",
            "~/.codex/AGENTS.md: MemoryPilot block edited by hand, not regenerated",
        ]
    );
    assert!(is_link_to(
        &home.p(".claude/skills/alpha"),
        &home.p("elsewhere/alpha")
    ));
    assert_eq!(home.read(".codex/AGENTS.md"), block);
    assert_eq!(home.read(".cursor/rules/agents.mdc"), rule);
    assert!(home
        .read(".McpHub/agents-state/logs/agents-sync.log")
        .contains("sync: skipped ~/.claude/skills/alpha (name already taken)"));

    // L'état de chaque outil le dit, avec le nom du lien que McpHub n'a pas touché.
    let listed = home.stdout(&["agents", "list-tools"]);
    for expected in [
        "# Claude Code, skills: not written. 1 of 2 skills linked. Not linked, the name is taken there by something McpHub did not write: alpha.",
        "# Cursor, rules: not written. McpHub left this file alone",
        "# Codex, rules: not written. McpHub left this file alone",
    ] {
        assert!(listed.contains(expected), "{:?} in:\n{}", expected, listed);
    }
    assert!(!listed.contains("# Codex, skills"), "{}", listed);

    // Ce qui n'est plus à McpHub n'est plus noté : la passe suivante est à vide, et la
    // désinstallation le laisse.
    let manifest_written = mtimes(&[home.p(".McpHub/agents/.manifest.json")]);
    std::thread::sleep(Duration::from_millis(30));
    let answer = sync_json(&home);
    assert_eq!(lines(&answer, "skipped"), Vec::<String>::new());
    assert_eq!(
        mtimes(&[home.p(".McpHub/agents/.manifest.json")]),
        manifest_written
    );
    home.run(&["agents", "uninstall"]);
    assert!(is_link_to(
        &home.p(".claude/skills/alpha"),
        &home.p("elsewhere/alpha")
    ));
    assert_eq!(home.read(".codex/AGENTS.md"), block);
    assert_eq!(home.read(".cursor/rules/agents.mdc"), rule);
    assert!(std::fs::symlink_metadata(home.p(".claude/skills/beta")).is_err());
}

#[test]
fn un_fichier_illisible_n_est_jamais_reecrit() {
    // Un fichier enregistré dans un autre encodage n'est pas un fichier vide : ni la pose, ni
    // la passe qui remet ce qui manque ne le réécrivent.
    let home = Home::new("unreadable");
    home.mkdirs(&[".claude", ".codex", ".config/opencode"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "Be brief.\n");
    let latin1: &[u8] = b"# Mes r\xe8gles\nCaf\xe9 noir\n";
    std::fs::write(home.p(".codex/AGENTS.md"), latin1).unwrap();
    let out = home.stdout(&["agents", "setup", "--tools", "claude,codex,opencode"]);
    assert!(
        out.contains("skipped: ~/.codex/AGENTS.md cannot be read as text: not modified"),
        "{}",
        out
    );
    assert_eq!(std::fs::read(home.p(".codex/AGENTS.md")).unwrap(), latin1);

    // Les fichiers où McpHub a écrit deviennent illisibles : ils restent tels quels, la
    // synchronisation ne fait rien, et ce qui est noté le reste.
    let entries = home.manifest()["entries"].clone();
    std::fs::write(home.p(".claude/CLAUDE.md"), latin1).unwrap();
    std::fs::write(home.p(".config/opencode/opencode.json"), latin1).unwrap();
    let answer = sync_json(&home);
    assert_eq!(lines(&answer, "done"), Vec::<String>::new());
    assert_eq!(std::fs::read(home.p(".claude/CLAUDE.md")).unwrap(), latin1);
    assert_eq!(
        std::fs::read(home.p(".config/opencode/opencode.json")).unwrap(),
        latin1
    );
    assert_eq!(home.manifest()["entries"], entries);
    // Même quand les règles changent.
    std::fs::write(home.rules(), "Be precise.\n").unwrap();
    let answer = sync_json(&home);
    assert!(
        lines(&answer, "skipped")
            .contains(&"~/.claude/CLAUDE.md cannot be read as text: not modified".to_string()),
        "{:?}",
        answer
    );
    for file in [
        ".claude/CLAUDE.md",
        ".codex/AGENTS.md",
        ".config/opencode/opencode.json",
    ] {
        assert_eq!(std::fs::read(home.p(file)).unwrap(), latin1, "{}", file);
    }
}

#[test]
fn un_premier_branchement_en_echec_est_retente_a_la_synchronisation_suivante() {
    let home = Home::new("setup-retry");
    home.mkdirs(&[".claude"]);
    home.write(
        ".McpHub/agents/plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit"}"#,
    );
    // Pas de commande `claude` : l'installation du plugin échoue dès `agents setup`.
    let out = home.stdout(&["agents", "setup", "--tools", "claude"]);
    assert!(out.contains("claude command not found"), "{}", out);
    assert_eq!(
        home.manifest()["inputs"],
        "",
        "empty print: the next sync retries"
    );
    fake_claude(&home);
    home.run(&["agents", "sync"]);
    assert_eq!(
        claude_calls(&home).last().unwrap(),
        "plugin install kit@McpHub --scope user"
    );
    assert_ne!(home.manifest()["inputs"], "");
    // Un branchement sans erreur note son empreinte : la synchronisation n'a rien à refaire.
    home.run(&["agents", "setup", "--tools", "claude"]);
    assert_ne!(home.manifest()["inputs"], "");
    let calls = claude_calls(&home).len();
    home.run(&["agents", "sync"]);
    assert_eq!(claude_calls(&home).len(), calls);
}

/// Deux plugins dans `agents` : `kit` (skill `audit`) a une variante Cursor, `solo` (skill
/// `polish`) n'en a pas.
fn two_plugins(home: &Home, agents: &str) {
    home.write(
        &format!("{}/plugins/kit/.claude-plugin/plugin.json", agents),
        r#"{"name":"kit","version":"1.0.0"}"#,
    );
    home.write(
        &format!("{}/plugins/kit/skills/audit/SKILL.md", agents),
        &skill_md("audit"),
    );
    home.write(
        &format!("{}/plugins/kit/cursor/.cursor-plugin/plugin.json", agents),
        r#"{"name":"kit"}"#,
    );
    home.write(
        &format!("{}/plugins/solo/.claude-plugin/plugin.json", agents),
        r#"{"name":"solo"}"#,
    );
    home.write(
        &format!("{}/plugins/solo/skills/polish/SKILL.md", agents),
        &skill_md("polish"),
    );
}

#[test]
fn chaque_outil_recoit_les_skills_des_plugins_quelle_que_soit_la_variante_cursor() {
    const TWICE: &str = "it may list those skills twice";
    // (outils, audit lié, polish lié, variante de Cursor liée, plugins dont Cursor liste
    // les skills deux fois)
    let cases: [(&str, bool, bool, bool, Option<u8>); 6] = [
        // Claude Code seul : ses plugins lui suffisent, rien dans ~/.agents/skills.
        ("claude", false, false, false, None),
        // Cursor seul : la variante de `kit`, et les skills de `solo` qui n'en a pas.
        ("cursor", false, true, true, None),
        // Codex seul : les skills des deux plugins, variante Cursor ou non.
        ("codex", true, true, false, None),
        // Claude Code et Cursor : Cursor importe les plugins de Claude Code, rien de plus.
        ("claude,cursor", false, false, false, None),
        // Cursor et Codex : Codex reçoit tout ; Cursor a déjà `audit` par sa variante.
        ("cursor,codex", true, true, true, Some(1)),
        // Les trois : Codex reçoit tout ; Cursor a déjà les deux par Claude Code.
        ("claude,cursor,codex", true, true, false, Some(2)),
    ];
    for (tools, audit, polish, variant, twice) in cases {
        let home = Home::new("plugin-skills");
        home.mkdirs(&[".claude", ".cursor", ".codex"]);
        fake_claude(&home);
        two_plugins(&home, ".McpHub/agents");
        home.run(&["agents", "setup", "--tools", tools]);
        let plugins = home.p(".McpHub/agents/plugins");
        for (link, target, wanted) in [
            (".agents/skills/audit", "kit/skills/audit", audit),
            (".agents/skills/polish", "solo/skills/polish", polish),
            (".cursor/plugins/local/kit", "kit/cursor", variant),
        ] {
            assert_eq!(
                is_link_to(&home.p(link), &plugins.join(target)),
                wanted,
                "{} with {}",
                link,
                tools
            );
            assert_eq!(
                std::fs::symlink_metadata(home.p(link)).is_ok(),
                wanted,
                "{} with {}",
                link,
                tools
            );
        }
        let installs = claude_calls(&home)
            .iter()
            .filter(|call| call.starts_with("plugin install"))
            .count();
        assert_eq!(
            installs,
            if tools.contains("claude") { 2 } else { 0 },
            "{}",
            tools
        );
        // Le doublon chez Cursor, quand il ne peut pas être évité, est dit dans son état.
        let listed = home.stdout(&["agents", "list-tools"]);
        let said = listed
            .lines()
            .find(|line| line.starts_with("# Cursor, plugins:") && line.contains(TWICE));
        match twice {
            Some(count) => assert!(
                said.is_some_and(|line| line.contains(&format!(
                    "the skills of {} of your plugins are linked for your other tools",
                    count
                ))),
                "{}:\n{}",
                tools,
                listed
            ),
            None => assert!(!listed.contains(TWICE), "{}:\n{}", tools, listed),
        }
        // Rien à refaire à la passe suivante.
        assert_eq!(lines(&sync_json(&home), "done"), Vec::<String>::new());
    }
}

#[test]
fn retirer_la_variante_cursor_ne_change_rien_pour_codex() {
    let home = Home::new("plugin-variant");
    home.mkdirs(&[".codex"]);
    two_plugins(&home, ".McpHub/agents");
    home.run(&["agents", "setup", "--tools", "codex"]);
    let audit = home.p(".agents/skills/audit");
    let target = home.p(".McpHub/agents/plugins/kit/skills/audit");
    assert!(is_link_to(&audit, &target));
    std::fs::remove_dir_all(home.p(".McpHub/agents/plugins/kit/cursor")).unwrap();
    assert_eq!(lines(&sync_json(&home), "done"), Vec::<String>::new());
    assert!(is_link_to(&audit, &target));
}

#[test]
fn un_lien_adopte_reste_quand_son_outil_est_debranche() {
    let home = Home::new("adopted-unwire");
    home.mkdirs(&[".claude", ".codex", ".agents/skills"]);
    home.add_skill("mine");
    home.add_skill("ours");
    // Lié à la main avant McpHub, vers le bon dossier.
    std::os::unix::fs::symlink(
        home.p(".McpHub/agents/skills/mine"),
        home.p(".agents/skills/mine"),
    )
    .unwrap();
    home.run(&["agents", "setup", "--tools", "claude,codex"]);
    let out = home.stdout(&["agents", "uninstall", "--tools", "codex"]);
    assert!(
        out.contains("kept: ~/.agents/skills/mine: link was there before McpHub, left in place"),
        "{}",
        out
    );
    assert!(is_link_to(
        &home.p(".agents/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));
    assert!(
        std::fs::symlink_metadata(home.p(".agents/skills/ours")).is_err(),
        "a link McpHub made goes"
    );
    // Claude Code reste branché, avec ses liens.
    assert!(is_link_to(
        &home.p(".claude/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));
    home.run(&["agents", "sync"]);
    assert!(is_link_to(
        &home.p(".agents/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));

    // Un skill retiré du dossier : le lien que McpHub a fait part, celui de l'utilisateur
    // reste, même s'il ne mène plus nulle part.
    home.run(&["agents", "setup", "--tools", "codex"]);
    std::fs::remove_dir_all(home.p(".McpHub/agents/skills/mine")).unwrap();
    let answer = sync_json(&home);
    assert!(lines(&answer, "done").contains(&"unlink ~/.claude/skills/mine".to_string()));
    assert!(std::fs::symlink_metadata(home.p(".agents/skills/mine")).is_ok());
}

#[test]
fn le_nettoyage_de_cursor_ne_retire_que_les_liens_vers_le_dossier_des_agents() {
    let home = Home::new("cursor-owned");
    home.mkdirs(&[".cursor/skills", ".McpHub/agents/skills"]);
    // `shared` vit dans un dépôt de l'utilisateur ; le dossier des agents y mène par un lien.
    home.write("repo/shared/SKILL.md", &skill_md("shared"));
    std::os::unix::fs::symlink(
        home.p("repo/shared"),
        home.p(".McpHub/agents/skills/shared"),
    )
    .unwrap();
    home.add_skill("mine");
    // Dans ~/.cursor/skills : un lien de l'utilisateur vers son dépôt, et un lien vers le
    // dossier des agents (le branchement fait à la main avant McpHub).
    std::os::unix::fs::symlink(home.p("repo/shared"), home.p(".cursor/skills/shared")).unwrap();
    std::os::unix::fs::symlink(
        home.p(".McpHub/agents/skills/mine"),
        home.p(".cursor/skills/mine"),
    )
    .unwrap();
    let out = home.stdout(&["agents", "setup", "--tools", "cursor"]);
    assert!(
        is_link_to(&home.p(".cursor/skills/shared"), &home.p("repo/shared")),
        "not a link into the agents folder: left to the user"
    );
    assert!(std::fs::symlink_metadata(home.p(".cursor/skills/mine")).is_err());
    assert!(
        out.contains("remove legacy link ~/.cursor/skills/mine")
            && !out.contains("remove legacy link ~/.cursor/skills/shared"),
        "{}",
        out
    );
    // Cursor a déjà `shared` chez lui : pas de second lien pour lui.
    assert!(std::fs::symlink_metadata(home.p(".agents/skills/shared")).is_err());
    assert!(is_link_to(
        &home.p(".agents/skills/mine"),
        &home.p(".McpHub/agents/skills/mine")
    ));
}

#[test]
fn un_plugin_renomme_remplace_l_ancien() {
    let home = Home::new("plugin-rename");
    home.mkdirs(&[".claude"]);
    fake_claude(&home);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.write(
        ".McpHub/agents/plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit"}"#,
    );
    home.run(&["agents", "sync"]);
    home.write(
        ".McpHub/agents/plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit2"}"#,
    );
    home.run(&["agents", "sync"]);
    let calls = claude_calls(&home);
    assert!(
        calls.contains(&"plugin uninstall kit@McpHub --scope user".to_string()),
        "{:?}",
        calls
    );
    assert_eq!(
        calls.last().unwrap(),
        "plugin install kit2@McpHub --scope user"
    );
}

#[test]
fn le_catalogue_liste_les_elements_avec_leurs_cibles() {
    let home = Home::new("catalog");
    home.mkdirs(&[".claude"]);
    home.write(".McpHub/agents/rules/AGENTS.md", "# Rules\n");
    home.add_skill("mine");
    home.write(
        ".McpHub/agents/vendor/theirs/SKILL.md",
        "---\nname: theirs\n---\n",
    );
    home.write(".mcphub/config.json", r#"{"servers":{"gh":{"command":"npx","args":["-y","@modelcontextprotocol/server-github@2025.4.8"],"env":{"GITHUB_TOKEN":"ghp_secret_value"}}}}"#);
    home.write(
        ".claude/skills/packaged/SKILL.md",
        "---\nname: packaged\n---\n",
    );
    home.write(
        ".claude/skills/synced/bucket/cached/SKILL.md",
        "---\nname: cached\n---\n",
    );
    home.write(
        ".agents/.skill-lock.json",
        r#"{"skills":{"packaged":{"source":"someone/skills"}}}"#,
    );
    home.write(
        "lib/node_modules/some-pkg/skills/linked/SKILL.md",
        "---\nname: linked\n---\n",
    );
    home.mkdirs(&[".cursor/skills"]);
    std::os::unix::fs::symlink(
        home.p("lib/node_modules/some-pkg/skills/linked"),
        home.p(".cursor/skills/linked"),
    )
    .unwrap();
    home.run(&["agents", "setup", "--tools", "claude"]);
    let text = home.read(".McpHub/agents/catalog.json");
    assert!(
        !text.contains("ghp_secret_value"),
        "never copies MCP environment"
    );
    let catalog: Value = serde_json::from_str(&text).unwrap();
    let item = |name: &str| {
        catalog["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .cloned()
            .unwrap()
    };
    assert_eq!(item("AGENTS.md")["type"], "rule");
    let packaged = item("packaged");
    assert_eq!(
        (
            packaged["origin"].as_str(),
            packaged["managed_by"].as_str(),
            packaged["source"].as_str()
        ),
        (Some("external"), Some("npx skills"), Some("someone/skills"))
    );
    assert_eq!(
        packaged["path"].as_str(),
        home.p(".claude/skills/packaged").to_str()
    );
    let linked = item("linked");
    assert_eq!(
        (
            linked["origin"].as_str(),
            linked["managed_by"].as_str(),
            linked["source"].as_str()
        ),
        (Some("external"), Some("npm"), Some("some-pkg"))
    );
    assert_eq!(
        (
            linked["targets"]["claude_code"].as_bool(),
            linked["path"].as_str()
        ),
        (Some(false), home.p(".cursor/skills/linked").to_str())
    );
    assert!(
        catalog["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["name"] != "cached"),
        "the claude.ai cache is not listed"
    );
    assert_eq!(
        item("mine")["origin"],
        "perso",
        "a linked skill stays perso, not external"
    );
    let mine = item("mine");
    assert_eq!(
        (
            mine["origin"].as_str(),
            mine["targets"]["claude_code"].as_bool(),
            mine["status"].as_str()
        ),
        (Some("perso"), Some(true), Some("ok"))
    );
    let theirs = item("theirs");
    assert_eq!(
        (theirs["origin"].as_str(), theirs["status"].as_str()),
        (Some("vendor"), Some("ok"))
    );
    let gh = item("gh");
    assert_eq!(
        (
            gh["type"].as_str(),
            gh["version"].as_str(),
            gh["source"].as_str()
        ),
        (
            Some("mcp"),
            Some("2025.4.8"),
            Some("@modelcontextprotocol/server-github")
        )
    );
}

#[test]
fn un_skill_de_tiers_s_ajoute_se_met_a_jour_et_s_annule_en_ligne_de_commande() {
    let home = Home::new("vendor-cli");
    home.mkdirs(&[".claude", "upstream"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    let repo = home.p("upstream");
    let skill = |body: &str| format!("---\nname: alpha\ndescription: First.\n---\n{}\n", body);
    home.git(&repo, &["init", "--quiet", "--initial-branch", "main"]);
    home.write("upstream/skills/alpha/SKILL.md", &skill("Alpha v1"));
    home.git(&repo, &["add", "-A"]);
    home.git(&repo, &["commit", "--quiet", "-m", "v1"]);
    let spec = format!("{}@alpha", repo.display());
    let stored = ".McpHub/agents/vendor/alpha/SKILL.md";

    // Sans dépôt : l'usage, code 2. Rien n'est écrit.
    let (code, _, err) = home.run_with_git(&["agents", "add-skill"]);
    assert_eq!(code, 2);
    assert!(err.contains("Usage: McpHub agents add-skill"), "{}", err);
    let (code, _, err) = home.run_with_git(&["agents", "add-skill", "--apply"]);
    assert!(code == 2 && err.contains("Usage:"), "{} {}", code, err);

    // Préparer montre le skill et la commande pour l'appliquer, sans rien installer.
    let (code, out, err) = home.run_with_git(&["agents", "add-skill", &spec]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.contains("alpha: new skill from"), "{}", out);
    let apply = format!(
        "Apply after review: McpHub agents add-skill {} --apply",
        spec
    );
    assert!(out.contains(&apply), "{}", out);
    assert!(
        !home.p(stored).exists(),
        "rien n'est installé avant --apply"
    );

    let (code, out, err) = home.run_with_git(&["agents", "add-skill", &spec, "--apply"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(
        out.contains("alpha: commit ") && out.contains(" applied"),
        "{}",
        out
    );
    assert!(home.read(stored).contains("Alpha v1"));
    assert!(
        is_link_to(
            &home.p(".claude/skills/alpha"),
            &home.p(".McpHub/agents/vendor/alpha")
        ),
        "appliquer synchronise les outils"
    );

    // L'amont avance : `update-skills` prépare, `--apply` installe et garde la copie précédente.
    home.write("upstream/skills/alpha/SKILL.md", &skill("Alpha v2"));
    home.git(&repo, &["commit", "--quiet", "-am", "v2"]);
    let (code, out, err) = home.run_with_git(&["agents", "update-skills", "alpha"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(
        out.contains("Apply after review: McpHub agents update-skills alpha --apply"),
        "{}",
        out
    );
    assert!(home.read(stored).contains("Alpha v1"));
    let (code, out, err) = home.run_with_git(&["agents", "update-skills", "alpha", "--apply"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.contains("previous copy in"), "{}", out);
    assert!(home.read(stored).contains("Alpha v2"));
    let (code, _, err) = home.run_with_git(&["agents", "update-skills", "absent"]);
    assert!(
        code == 2 && err.contains("No vendor skill named absent"),
        "{} {}",
        code,
        err
    );

    // Annuler remet v1 et note la version annulée dans l'état des mises à jour.
    for bad in [
        vec!["agents", "rollback-update"],
        vec!["agents", "rollback-update", "../x"],
    ] {
        let (code, _, err) = home.run_with_git(&bad);
        assert!(
            code == 2 && err.contains("Usage: McpHub agents rollback-update"),
            "{:?} {}",
            bad,
            err
        );
    }
    let (code, _, err) = home.run_with_git(&["agents", "rollback-update", "absent"]);
    assert!(
        code == 2 && err.contains("no vendor skill or plugin folder"),
        "{} {}",
        code,
        err
    );
    let (code, out, err) = home.run_with_git(&["agents", "rollback-update", "alpha"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.contains("alpha: previous copy restored"), "{}", out);
    assert!(home.read(stored).contains("Alpha v1"));
    let state: Value =
        serde_json::from_str(&home.read(".McpHub/agents-state/state/agents-updates.json")).unwrap();
    assert!(
        state["items"]["skill:alpha"]["rejected"].is_string(),
        "{}",
        state
    );

    // Une passe sans relecture : la version annulée n'est pas réinstallée, le verrou est rendu.
    let (code, out, err) = home.run_with_git(&["agents", "auto-update"]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.starts_with("0 updated, 0 held back, "), "{}", out);
    assert!(home.read(stored).contains("Alpha v1"));
    let state: Value =
        serde_json::from_str(&home.read(".McpHub/agents-state/state/agents-updates.json")).unwrap();
    assert!(state["last_run"].as_u64().unwrap() > 0, "{}", state);
    let locks = files_under(&home.p(".McpHub/agents-state/state"))
        .into_iter()
        .filter(|name| name.ends_with(".lock"))
        .count();
    assert_eq!(locks, 0, "le verrou des passes est rendu");
    assert!(home
        .read(".McpHub/agents-state/logs/agents-updates.log")
        .contains("alpha: rolled back"));

    // Pas de plugin, commande inconnue : code 2.
    let (code, _, err) = home.run_with_git(&["agents", "update-plugins"]);
    assert!(
        code == 2 && err.contains("No plugin in"),
        "{} {}",
        code,
        err
    );
    let (code, _, err) = home.run_with_git(&["agents", "nope"]);
    assert!(
        code == 2 && err.contains("Usage: McpHub agents <command>"),
        "{} {}",
        code,
        err
    );
}

#[test]
fn les_commandes_json_rendent_un_seul_document() {
    let home = Home::new("json-cli");
    let json = |args: &[&str]| -> (i32, Value) {
        let (code, out, err) = home.run_with_git(args);
        let value = serde_json::from_str(out.trim())
            .unwrap_or_else(|e| panic!("{:?}: {} in {:?} ({})", args, e, out, err));
        (code, value)
    };

    // Avant `setup` : un refus lisible par une machine, pas un texte.
    let (code, refused) = json(&["agents", "sync", "--json"]);
    assert_eq!(code, 1, "{}", refused);
    assert_eq!(refused["code"], "not_set_up");
    let (code, refused) = json(&["agents", "update-skills", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_set_up")));

    home.mkdirs(&[".claude", "upstream"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.add_skill("mine");
    let (code, synced) = json(&["agents", "sync", "--json"]);
    assert_eq!(code, 0, "{}", synced);
    assert_eq!(synced["ok"], true);
    assert!(synced["done"].to_string().contains("mine"), "{}", synced);
    let (_, again) = json(&["agents", "sync", "--json"]);
    assert_eq!(again["done"], serde_json::json!([]));

    // La ligne de commande accepte un dépôt local (la page, elle, le refuse avant d'arriver ici).
    let repo = home.p("upstream");
    let skill = |body: &str| format!("---\nname: alpha\ndescription: First.\n---\n{}\n", body);
    home.git(&repo, &["init", "--quiet", "--initial-branch", "main"]);
    home.write("upstream/skills/alpha/SKILL.md", &skill("Alpha v1"));
    home.write("upstream/skills/alpha/run.sh", "echo hi\n");
    home.git(&repo, &["add", "-A"]);
    home.git(&repo, &["commit", "--quiet", "-m", "v1"]);
    let location = repo.display().to_string();
    let stored = ".McpHub/agents/vendor/alpha/SKILL.md";

    let (code, staged) = json(&["agents", "add-skill", &location, "--json"]);
    assert_eq!(code, 0, "{}", staged);
    assert_eq!(staged["status"], "staged");
    assert_eq!(staged["name"], "alpha");
    assert_eq!(staged["repo"], location);
    let files = staged["review"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{}", staged);
    assert_eq!(files[1]["path"], "run.sh");
    assert_eq!(files[1]["text"], false, "un script est signalé");
    assert!(!home.p(stored).exists(), "préparer n'installe rien");

    let (code, refused) = json(&["agents", "add-skill", &location, "--apply", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("invalid")));
    let (code, applied) = json(&[
        "agents",
        "add-skill",
        &location,
        "--skill",
        "alpha",
        "--apply",
        "--json",
    ]);
    assert_eq!(code, 0, "{}", applied);
    assert_eq!(applied["sync"]["ok"], true);
    assert!(home.read(stored).contains("Alpha v1"));

    home.write("upstream/skills/alpha/SKILL.md", &skill("Alpha v2"));
    home.git(&repo, &["commit", "--quiet", "-am", "v2"]);
    let (code, checked) = json(&["agents", "update-skills", "--json"]);
    assert_eq!(code, 0, "{}", checked);
    assert_eq!(checked["items"][0]["status"], "update");
    assert!(
        checked["items"][0]["review"]["diff"]
            .as_str()
            .unwrap()
            .contains("+Alpha v2"),
        "{}",
        checked
    );
    let (code, refused) = json(&["agents", "update-skills", "--apply", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("invalid")));
    let (code, updated) = json(&["agents", "update-skills", "alpha", "--apply", "--json"]);
    assert_eq!(code, 0, "{}", updated);
    assert!(home.read(stored).contains("Alpha v2"));

    let (code, undone) = json(&["agents", "rollback-update", "alpha", "--json"]);
    assert_eq!(code, 0, "{}", undone);
    assert_eq!(undone["restored"], true);
    assert!(home.read(stored).contains("Alpha v1"));
    let (code, refused) = json(&["agents", "rollback-update", "alpha", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("no_backup")));
    let (code, refused) = json(&["agents", "rollback-update", "absent", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_found")));

    // Pas de plugin de tiers : une liste vide, pas une erreur.
    let (code, plugins) = json(&["agents", "update-plugins", "--json"]);
    assert_eq!(code, 0, "{}", plugins);
    assert_eq!(plugins["items"], serde_json::json!([]));
}

// ─── Où est le dossier, et son déménagement ──────────────────────────────

const OLD: &str = ".MemoryPilot/agents";
const NEW: &str = ".McpHub/agents";

#[test]
fn brancher_et_debrancher_rendent_un_document_json() {
    let home = Home::new("json-wiring");
    let json = |args: &[&str]| -> (i32, Value) {
        let (code, out, err) = home.run_env(args, &[]);
        let value = serde_json::from_str(out.trim())
            .unwrap_or_else(|e| panic!("{:?}: {} in {:?} ({})", args, e, out, err));
        (code, value)
    };
    home.mkdirs(&[".codex"]);

    // Un outil inconnu est refusé avant toute écriture.
    for command in ["setup", "uninstall"] {
        let (code, refused) = json(&["agents", command, "--tools", "notepad", "--json"]);
        if command == "setup" {
            assert_eq!(code, 1, "{}", refused);
            assert_eq!(refused["code"], "invalid");
            assert!(refused["error"].as_str().unwrap().contains("notepad"));
        } else {
            // Sans manifeste il n'y a rien à retirer, quel que soit l'outil nommé.
            assert_eq!(code, 0, "{}", refused);
            assert_eq!(refused["removed"], serde_json::json!([]));
        }
    }
    assert!(!home.p(".McpHub").exists());

    // Un essai à blanc dit ce qui serait fait et n'écrit rien.
    let (code, planned) = json(&["agents", "setup", "--tools", "codex", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{}", planned);
    assert_eq!(planned["dry_run"], true);
    assert_eq!(planned["created"], true);
    assert!(!home.p(".McpHub").exists());

    // Sur une machine vierge, le premier branchement crée le dossier des agents.
    let (code, wired) = json(&["agents", "setup", "--tools", "codex", "--json"]);
    assert_eq!(code, 0, "{}", wired);
    assert_eq!(wired["ok"], true);
    assert_eq!(wired["created"], true);
    assert_eq!(wired["tools"], serde_json::json!(["codex"]));
    assert!(
        wired["done"].to_string().contains(".codex/AGENTS.md"),
        "{}",
        wired
    );
    assert_eq!(home.manifest()["tools"], serde_json::json!(["codex"]));
    assert!(home.rules().is_file());

    // Sans `--tools`, `setup` branche ce qui est détecté, en plus de ce qui l'est déjà.
    home.mkdirs(&[".gemini"]);
    let (_, wired) = json(&["agents", "setup", "--json"]);
    assert_eq!(wired["created"], false);
    assert_eq!(wired["tools"], serde_json::json!(["codex", "gemini"]));

    let (code, refused) = json(&["agents", "uninstall", "--tools", "notepad", "--json"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("invalid")));

    let (code, unwired) = json(&["agents", "uninstall", "--tools", "codex", "--json"]);
    assert_eq!(code, 0, "{}", unwired);
    assert_eq!(unwired["ok"], true);
    assert_eq!(unwired["removed"], serde_json::json!(["codex"]));
    assert_eq!(unwired["tools"], serde_json::json!(["gemini"]));
    assert_eq!(unwired["sync"]["ok"], true, "{}", unwired);
    assert!(!home.p(".codex/AGENTS.md").exists());
    assert_eq!(home.manifest()["tools"], serde_json::json!(["gemini"]));

    // Sans `--tools`, tout ce qui reste est débranché ; le dossier des agents demeure.
    let (_, unwired) = json(&["agents", "uninstall", "--json"]);
    assert_eq!(unwired["removed"], serde_json::json!(["gemini"]));
    assert_eq!(unwired["tools"], serde_json::json!([]));
    assert!(home.rules().is_file());
}

fn skill_md(name: &str) -> String {
    format!(
        "---\nname: {}\ndescription: test skill\n---\nDo it.\n",
        name
    )
}

/// Un `claude` d'essai qui note, comme le vrai, le dossier de la place de marché.
fn fake_claude_with_marketplace_path(home: &Home) {
    home.write(
        "bin/claude",
        r#"#!/bin/sh
PATH=/bin:/usr/bin
P="$HOME/.claude/plugins"
mkdir -p "$P"
echo "$*" >> "$HOME/claude-calls.log"
case "$1 $2 $3" in
  "plugin marketplace add") printf '{"memorypilot":{"source":{"source":"directory","path":"%s"},"installLocation":"%s"}}' "$4" "$4" > "$P/known_marketplaces.json" ;;
  "plugin marketplace remove") echo '{}' > "$P/known_marketplaces.json" ;;
esac
case "$1 $2" in
  "plugin install")
    old=$(cat "$P/installed.list" 2>/dev/null)
    printf '%s\n%s\n' "$old" "$3" | grep . > "$P/installed.list" ;;
  "plugin uninstall")
    grep -vx "$3" "$P/installed.list" > "$P/installed.tmp"; mv "$P/installed.tmp" "$P/installed.list" ;;
esac
{ printf '{"plugins":{'; sep=""; while read -r id; do printf '%s"%s":[{}]' "$sep" "$id"; sep=","; done < "$P/installed.list"; printf '}}'; } > "$P/installed_plugins.json" 2>/dev/null
exit 0
"#,
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(home.p("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Tout ce que HOME contient, sans suivre les liens : chemin, puis cible d'un lien ou
/// contenu d'un fichier.
fn snapshot(home: &Home) -> Vec<(String, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.push((rel, format!("-> {}", target.display())));
            } else if kind.is_dir() {
                out.push((format!("{}/", rel), String::new()));
                walk(base, &path, out);
            } else {
                let content = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                out.push((rel, content));
            }
        }
    }
    let mut out = Vec::new();
    walk(&home.0, &home.0, &mut out);
    out.sort();
    out
}

/// Une installation à l'ancien emplacement : tous les outils branchés, un skill personnel, un
/// skill de tiers, deux plugins, l'état des mises à jour sous la racine de MemoryPilot, et un
/// import des règles écrit à la main dans GEMINI.md.
fn legacy_install(tag: &str) -> Home {
    let home = Home::new(tag);
    home.all_tools();
    fake_claude_with_marketplace_path(&home);
    home.write(
        &format!("{}/plugins/.claude-plugin/marketplace.json", OLD),
        r#"{"name":"memorypilot"}"#,
    );
    home.write(&format!("{}/skills/mine/SKILL.md", OLD), &skill_md("mine"));
    home.write(
        &format!("{}/vendor/theirs/SKILL.md", OLD),
        &skill_md("theirs"),
    );
    home.write(&format!("{}/rules/AGENTS.md", OLD), "Be brief.\n");
    home.write(
        &format!("{}/plugins/kit/.claude-plugin/plugin.json", OLD),
        r#"{"name":"kit","version":"1.0.0"}"#,
    );
    home.write(
        &format!("{}/plugins/kit/skills/audit/SKILL.md", OLD),
        &skill_md("audit"),
    );
    home.write(
        &format!("{}/plugins/kit/cursor/.cursor-plugin/plugin.json", OLD),
        r#"{"name":"kit"}"#,
    );
    home.write(
        &format!("{}/plugins/solo/.claude-plugin/plugin.json", OLD),
        r#"{"name":"solo"}"#,
    );
    home.write(
        &format!("{}/plugins/solo/skills/polish/SKILL.md", OLD),
        &skill_md("polish"),
    );
    home.write(
        ".gemini/GEMINI.md",
        &format!(
            "# Mine\n\n@{}\n",
            home.p(OLD).join("rules/AGENTS.md").display()
        ),
    );
    home.write(
        ".config/opencode/opencode.json",
        "{\n  \"theme\": \"x\"\n}\n",
    );
    home.run(&["agents", "setup"]);
    home.write(
        ".MemoryPilot/config/agents-updates.json",
        r#"{"auto":false}"#,
    );
    home.write(
        ".MemoryPilot/state/agents-updates.json",
        r#"{"last_run":7}"#,
    );
    home.write(".MemoryPilot/state/memory.db", "not an agents file");
    home.write(".MemoryPilot/logs/hooks.log", "not an agents file");
    home.write(
        ".MemoryPilot/logs/agents-sync.log",
        "2026-11-30 09:00:00 sync: link ~/.claude/skills/mine\n",
    );
    assert!(
        !home.p(".McpHub").exists(),
        "everything is at the old place"
    );
    home
}

/// Les chemins (relatifs à HOME) de ce qui désigne encore l'ancien dossier, la souche
/// laissée à l'ancien chemin et le journal des appels du faux `claude` mis à part.
fn pointing_at_old(home: &Home) -> Vec<String> {
    let old = home.p(OLD).display().to_string();
    snapshot(home)
        .into_iter()
        .filter(|(path, _)| !path.starts_with(OLD) && path != "claude-calls.log")
        .filter(|(path, content)| {
            // Les journaux racontent le déménagement : ils nomment l'ancien dossier.
            !path.ends_with(".log")
                && (content.contains(&old) || content.contains("~/.MemoryPilot/agents"))
        })
        .map(|(path, _)| path)
        .collect()
}

#[test]
fn le_dossier_est_celui_du_hub_sauf_si_seul_l_ancien_existe() {
    // Rien n'existe : nouvelle installation, dans le dossier du hub.
    let fresh = Home::new("where-fresh");
    fresh.run(&["agents", "setup"]);
    assert!(fresh.p(NEW).join("rules/AGENTS.md").is_file());
    assert!(!fresh.p(".MemoryPilot").exists());

    // Seul l'ancien existe : il sert, avec son état sous la racine de MemoryPilot.
    let legacy = Home::new("where-legacy");
    legacy.mkdirs(&[".claude"]);
    legacy.add_legacy_skill("mine");
    legacy.run(&["agents", "setup", "--tools", "claude"]);
    assert!(is_link_to(
        &legacy.p(".claude/skills/mine"),
        &legacy.p(OLD).join("skills/mine")
    ));
    legacy.add_legacy_skill("second");
    legacy.run(&["agents", "sync"]);
    assert!(legacy.p(".MemoryPilot/logs/agents-sync.log").is_file());
    assert!(!legacy.p(".McpHub").exists(), "nothing in the hub folder");

    // Les deux existent : celui du hub.
    let both = Home::new("where-both");
    both.mkdirs(&[".claude"]);
    both.add_legacy_skill("old-one");
    both.write(
        &format!("{}/skills/new-one/SKILL.md", NEW),
        &skill_md("new-one"),
    );
    both.run(&["agents", "setup", "--tools", "claude"]);
    assert!(is_link_to(
        &both.p(".claude/skills/new-one"),
        &both.p(NEW).join("skills/new-one")
    ));
    assert!(std::fs::symlink_metadata(both.p(".claude/skills/old-one")).is_err());
    assert!(!both.p(OLD).join(".manifest.json").exists());

    // MCPHUB_AGENTS_DIR passe avant tout, MCPHUB_HOME déplace le dossier du hub.
    let custom = both.p("elsewhere/agents");
    std::fs::create_dir_all(custom.join("skills/third")).unwrap();
    std::fs::write(custom.join("skills/third/SKILL.md"), skill_md("third")).unwrap();
    let (code, out, err) = both.run_env(
        &["agents", "setup", "--tools", "claude"],
        &[("MCPHUB_AGENTS_DIR", &custom)],
    );
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(custom.join(".manifest.json").is_file());
    assert!(is_link_to(
        &both.p(".claude/skills/third"),
        &custom.join("skills/third")
    ));
    let moved_hub = Home::new("where-hub-home");
    let hub = moved_hub.p("hub");
    let (code, out, err) = moved_hub.run_env(&["agents", "setup"], &[("MCPHUB_HOME", &hub)]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(hub.join("agents/rules/AGENTS.md").is_file());
    assert!(!moved_hub.p(".McpHub").exists());
}

#[test]
fn a_l_ancien_emplacement_le_branchement_de_memorypilot_est_garde() {
    // MemoryPilot synchronise encore ce dossier avec son branchement : McpHub garde le même,
    // sans quoi les deux se déferaient l'un l'autre à chaque session.
    let home = Home::new("wiring-legacy");
    home.mkdirs(&[".gemini", ".config/devin", ".codex"]);
    home.write(&format!("{}/rules/AGENTS.md", OLD), "Be brief.\n");
    home.write(".gemini/GEMINI.md", "Gemini own.\n");
    two_plugins(&home, OLD);
    let out = home.stdout(&["agents", "setup", "--tools", "gemini,windsurf,codex"]);
    let import = format!(
        "<!-- MemoryPilot agents: your rules, imported from MemoryPilot -->\n@{}\n",
        home.p(OLD).join("rules/AGENTS.md").display()
    );
    assert_eq!(
        home.read(".gemini/GEMINI.md"),
        format!("Gemini own.\n\n{}", import),
        "the import MemoryPilot writes, no block"
    );
    assert!(
        !home.p(".config/devin/AGENTS.md").exists(),
        "no Devin block"
    );
    assert!(
        std::fs::symlink_metadata(home.p(".agents/skills/audit")).is_err(),
        "a plugin with a Cursor variant: no skill link, as MemoryPilot does"
    );
    assert!(is_link_to(
        &home.p(".agents/skills/polish"),
        &home.p(OLD).join("plugins/solo/skills/polish")
    ));
    let manifest: Value =
        serde_json::from_str(&home.read(&format!("{}/.manifest.json", OLD))).unwrap();
    let kinds: Vec<(&str, &str)> = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["tool"] != "shared")
        .map(|entry| {
            (
                entry["tool"].as_str().unwrap(),
                entry["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(kinds, [("codex", "block"), ("gemini", "import")]);

    // L'état de chaque outil dit pourquoi, avec le geste à faire.
    for listed in [out, home.stdout(&["agents", "list-tools"])] {
        for expected in [
            "Gemini CLI, rules: not written. Your agents folder is still at ~/.MemoryPilot/agents, which MemoryPilot also syncs with its own wiring: McpHub keeps the import line there, which Gemini CLI refuses because it leaves ~/.gemini.",
            "Windsurf / Devin, rules: not written. Your agents folder is still at ~/.MemoryPilot/agents, which MemoryPilot also syncs with its own wiring: McpHub writes no rules for Devin there.",
            "Codex, plugins: not written.",
        ] {
            let line = listed
                .lines()
                .find(|line| line.contains(expected))
                .unwrap_or_else(|| panic!("{:?} in:\n{}", expected, listed));
            assert!(line.ends_with("Run McpHub agents move."), "{}", line);
        }
    }

    // Une synchronisation n'y change rien, ni un changement de règles.
    let watched = [
        home.p(&format!("{}/.manifest.json", OLD)),
        home.p(".gemini/GEMINI.md"),
    ];
    let before = mtimes(&watched);
    std::thread::sleep(Duration::from_millis(30));
    home.run(&["agents", "sync"]);
    assert_eq!(mtimes(&watched), before, "a no-op sync wrote something");
    home.write(&format!("{}/rules/AGENTS.md", OLD), "Be precise.\n");
    home.run(&["agents", "sync"]);
    assert_eq!(
        home.read(".gemini/GEMINI.md"),
        format!("Gemini own.\n\n{}", import)
    );
    assert!(!home.p(".config/devin/AGENTS.md").exists());
    assert!(home.read(".codex/AGENTS.md").contains("Be precise."));

    // Une fois le dossier dans celui du hub, le branchement d'aujourd'hui s'applique.
    home.run(&["agents", "move"]);
    let gemini = home.read(".gemini/GEMINI.md");
    assert!(
        gemini.starts_with("Gemini own.\n\n<!-- MemoryPilot agents: begin -->")
            && gemini.contains("Be precise.")
            && !gemini.contains("\n@"),
        "{}",
        gemini
    );
    assert!(home.read(".config/devin/AGENTS.md").contains("Be precise."));
    assert!(is_link_to(
        &home.p(".agents/skills/audit"),
        &home.p(NEW).join("plugins/kit/skills/audit")
    ));
    let listed = home.stdout(&["agents", "list-tools"]);
    assert!(!listed.contains("agents move"), "{}", listed);
    assert_eq!(lines(&sync_json(&home), "done"), Vec::<String>::new());
}

#[test]
fn le_demenagement_emmene_le_dossier_son_etat_et_recable_les_outils() {
    let home = legacy_install("move");
    let (old, new) = (home.p(OLD), home.p(NEW));
    assert!(is_link_to(
        &home.p(".claude/skills/mine"),
        &old.join("skills/mine")
    ));
    let calls_before = claude_calls(&home);
    assert_eq!(
        calls_before[0],
        format!("plugin marketplace add {}", old.join("plugins").display())
    );

    let out = home.stdout(&["agents", "move"]);
    assert!(out.contains("moved to ~/.McpHub/agents/"), "{}", out);
    assert!(!out.contains('✗'), "{}", out);

    // Le dossier est là-bas, avec son manifeste ; l'état des agents l'a suivi, et lui seul.
    assert!(new.join("skills/mine/SKILL.md").is_file());
    assert_eq!(home.manifest()["agents_dir"], new.display().to_string());
    assert_eq!(
        home.read(".McpHub/agents-state/config/agents-updates.json"),
        r#"{"auto":false}"#
    );
    assert_eq!(
        home.read(".McpHub/agents-state/state/agents-updates.json"),
        r#"{"last_run":7}"#
    );
    assert!(home
        .read(".McpHub/agents-state/logs/agents-sync.log")
        .contains("move: repoint link ~/.claude/skills/mine"));
    assert_eq!(
        files_under(&home.p(".MemoryPilot")),
        vec![
            "agents/",
            "agents/README.md",
            "agents/plugins",
            "agents/rules",
            "agents/skills",
            "agents/vendor",
            "config/",
            "logs/",
            "logs/hooks.log",
            "state/",
            "state/memory.db",
        ]
    );

    // La souche : un vrai dossier, quatre liens vers les nouveaux, une note, pas de manifeste.
    assert!(!std::fs::symlink_metadata(&old)
        .unwrap()
        .file_type()
        .is_symlink());
    for name in ["skills", "vendor", "plugins", "rules"] {
        assert!(is_link_to(&old.join(name), &new.join(name)), "{}", name);
    }
    assert!(home
        .read(".MemoryPilot/agents/README.md")
        .contains(&new.display().to_string()));
    // Une session déjà ouverte lit encore ses règles et ses skills à l'ancien chemin.
    assert_eq!(
        std::fs::read_to_string(old.join("rules/AGENTS.md")).unwrap(),
        "Be brief.\n"
    );
    assert!(old.join("skills/mine/SKILL.md").is_file());

    // Plus rien ne désigne l'ancien dossier : ni lien, ni import, ni copie de règles, ni
    // place de marché, ni manifeste.
    assert_eq!(pointing_at_old(&home), Vec::<String>::new());
    for (link, target) in [
        (".claude/skills/mine", "skills/mine"),
        (".claude/skills/theirs", "vendor/theirs"),
        (".agents/skills/mine", "skills/mine"),
        (".agents/skills/polish", "plugins/solo/skills/polish"),
        (
            "Documents/Cline/Rules/memorypilot-agents.md",
            "rules/AGENTS.md",
        ),
        (".roo/rules/memorypilot-agents.md", "rules/AGENTS.md"),
    ] {
        assert!(is_link_to(&home.p(link), &new.join(target)), "{}", link);
    }
    let new_rules = new.join("rules/AGENTS.md").display().to_string();
    // L'import noté au manifeste comme celui écrit à la main, chacun une seule fois.
    assert_eq!(
        home.read(".claude/CLAUDE.md")
            .matches(&format!("@{}", new_rules))
            .count(),
        1
    );
    // Dans GEMINI.md, l'import écrit à la main suit le dossier et le bloc est régénéré.
    let gemini = home.read(".gemini/GEMINI.md");
    assert!(
        gemini.starts_with(&format!(
            "# Mine\n\n@{}\n\n<!-- MemoryPilot agents: begin -->",
            new_rules
        )),
        "{}",
        gemini
    );
    assert!(
        gemini.contains("Generated from ~/.McpHub/agents/rules/AGENTS.md by MemoryPilot")
            && gemini.ends_with("Be brief.\n<!-- MemoryPilot agents: end -->\n"),
        "{}",
        gemini
    );
    assert_eq!(gemini.matches("MemoryPilot agents: begin").count(), 1);
    assert!(home
        .read(".codex/AGENTS.md")
        .contains("Generated from ~/.McpHub/agents/rules/AGENTS.md by MemoryPilot"));
    assert!(home
        .read(".cursor/rules/agents.mdc")
        .contains("Personal rules from ~/.McpHub/agents/rules/AGENTS.md"));
    let opencode: Value =
        serde_json::from_str(&home.read(".config/opencode/opencode.json")).unwrap();
    assert_eq!(opencode["instructions"], serde_json::json!([new_rules]));
    assert_eq!(opencode["theme"], "x");

    // La place de marché garde son nom et change d'adresse ; aucun plugin n'est désinstallé
    // ni réinstallé (leur état, activé ou non, reste celui de Claude Code).
    assert_eq!(
        claude_calls(&home)[calls_before.len()..],
        [format!(
            "plugin marketplace add {}",
            new.join("plugins").display()
        )]
    );
    let known: Value =
        serde_json::from_str(&home.read(".claude/plugins/known_marketplaces.json")).unwrap();
    assert_eq!(
        known["memorypilot"]["source"]["path"],
        new.join("plugins").display().to_string()
    );
    assert!(home
        .read(".claude/plugins/installed_plugins.json")
        .contains("kit@memorypilot"));

    // Tout est en accord : la synchronisation suivante n'a rien à faire.
    let before = snapshot(&home);
    let out = home.stdout(&["agents", "sync", "--json"]);
    let answer: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(answer["done"], serde_json::json!([]), "{}", out);
    assert_eq!(answer["skipped"], serde_json::json!([]), "{}", out);
    assert_eq!(snapshot(&home), before);
}

#[test]
fn un_demenagement_a_blanc_n_ecrit_rien() {
    let home = legacy_install("move-dry");
    let before = snapshot(&home);
    let out = home.stdout(&["agents", "move", "--dry-run"]);
    assert_eq!(snapshot(&home), before, "nothing written, nothing moved");
    for expected in [
        "Dry run: nothing written.",
        "~/.MemoryPilot/agents/ would be moved to ~/.McpHub/agents/",
        "state/agents-updates.json, config/agents-updates.json, logs/agents-sync.log",
        "would repoint link ~/.claude/skills/mine",
        "would repoint rules import in ~/.claude/CLAUDE.md",
        "would repoint rules import in ~/.gemini/GEMINI.md",
        "would repoint rules in ~/.config/opencode/opencode.json",
        "would point Claude Code marketplace memorypilot at ~/.McpHub/agents/plugins",
        "would regenerate ~/.codex/AGENTS.md",
        "would write rules block in ~/.gemini/GEMINI.md",
        "would write rules block in ~/.config/devin/AGENTS.md",
        "would regenerate ~/.cursor/rules/agents.mdc",
    ] {
        assert!(
            out.contains(expected),
            "missing {:?} in:\n{}",
            expected,
            out
        );
    }
    let (code, out, _) = home.run_env(&["agents", "move", "--dry-run", "--json"], &[]);
    let answer: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(code, 0);
    assert_eq!(
        (
            answer["ok"].as_bool(),
            answer["dry_run"].as_bool(),
            answer["moved"].as_bool()
        ),
        (Some(true), Some(true), Some(true))
    );
    assert_eq!(answer["to"], home.p(NEW).display().to_string());
    assert_eq!(snapshot(&home), before);
}

#[test]
fn le_demenagement_refuse_sans_rien_modifier() {
    let refused = |home: &Home, vars: &[(&str, &Path)], code_wanted: &str, said: &str| {
        let before = snapshot(home);
        let (code, out, err) = home.run_env(&["agents", "move"], vars);
        assert_eq!(code, 1, "{}{}", out, err);
        assert!(err.contains(said), "{:?} not in {:?}", said, err);
        let (code, out, _) = home.run_env(&["agents", "move", "--json"], vars);
        let answer: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(code, 1);
        assert_eq!(answer["code"], code_wanted, "{}", out);
        assert!(answer["error"].as_str().unwrap().contains(said), "{}", out);
        assert_eq!(snapshot(home), before, "a refusal changes nothing");
    };

    // Pas de source : rien à déménager, même avec un dossier déjà dans le hub.
    let fresh = Home::new("move-nothing");
    refused(&fresh, &[], "not_found", "does not exist");
    fresh.run(&["agents", "setup"]);
    refused(&fresh, &[], "not_found", "does not exist");

    // Une destination qui contient déjà quelque chose.
    let both = legacy_install("move-conflict");
    both.write(
        &format!("{}/skills/other/SKILL.md", NEW),
        &skill_md("other"),
    );
    refused(&both, &[], "conflict", "already exists and is not empty");

    // Une passe de mise à jour en cours : son verrou est tenu par un processus vivant.
    let busy = legacy_install("move-busy");
    use sha2::{Digest, Sha256};
    let lock: String = Sha256::digest(b"agents-updates")
        .iter()
        .take(16)
        .map(|byte| format!("{:02x}", byte))
        .collect();
    let lock = format!(".MemoryPilot/state/ingest-{}.lock", lock);
    busy.write(&lock, &std::process::id().to_string());
    refused(&busy, &[], "busy", "An update run is in progress");
    let (code, out, err) = busy.run_env(&["agents", "move", "--dry-run"], &[]);
    assert!(
        code == 1 && err.contains("An update run is in progress"),
        "{}{}",
        out,
        err
    );
    // Le verrou d'une passe morte n'arrête rien, une destination vide non plus.
    busy.write(&lock, &u32::MAX.to_string());
    busy.mkdirs(&[NEW]);
    busy.run(&["agents", "move"]);
    assert!(busy.p(NEW).join(".manifest.json").is_file());
    assert!(!busy.p(&lock).exists(), "the lock is given back");

    // MCPHUB_AGENTS_DIR : le dossier est là où la variable le dit.
    let custom = legacy_install("move-custom");
    let elsewhere = custom.p("elsewhere/agents");
    refused(
        &custom,
        &[("MCPHUB_AGENTS_DIR", &elsewhere)],
        "conflict",
        "MCPHUB_AGENTS_DIR is set",
    );
}

#[test]
fn relancer_le_demenagement_ne_refait_que_le_recablage() {
    let home = legacy_install("move-again");
    let (old, new) = (home.p(OLD), home.p(NEW));
    home.run(&["agents", "move"]);

    // Sans rien à réparer : rien ne change, et aucun appel à Claude Code. Un fichier posé
    // dans la souche (le Finder y laisse un .DS_Store) ne la fait pas prendre pour un dossier
    // à déménager.
    home.write(".MemoryPilot/agents/.DS_Store", "finder");
    // Use a distinct second even on very fast machines.
    home.write(
        ".McpHub/agents-state/state/agent-health.json",
        r#"{"last_success":1,"last_attempt":1}"#,
    );
    let done = snapshot(&home);
    let calls = claude_calls(&home).len();
    let out = home.stdout(&["agents", "move"]);
    assert!(out.contains("already in place: rewiring only"), "{}", out);
    assert_eq!(claude_calls(&home).len(), calls);
    let without_logs = |snapshot: Vec<(String, String)>| -> Vec<(String, String)> {
        snapshot
            .into_iter()
            .filter(|(path, _)| !path.ends_with(".log"))
            .collect()
    };
    assert_eq!(without_logs(snapshot(&home)), without_logs(done.clone()));

    // Interrompu juste après le renommage (ou souche supprimée trop tôt) : l'ancien chemin
    // n'existe plus, des outils le désignent encore. La relance repose la souche et recâble.
    for name in [
        "skills",
        "vendor",
        "plugins",
        "rules",
        "README.md",
        ".DS_Store",
    ] {
        std::fs::remove_file(old.join(name)).unwrap();
    }
    std::fs::remove_dir(&old).unwrap();
    let link = home.p(".claude/skills/theirs");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(old.join("vendor/theirs"), &link).unwrap();
    let out = home.stdout(&["agents", "move"]);
    assert!(out.contains("already in place: rewiring only"), "{}", out);
    assert!(is_link_to(&link, &new.join("vendor/theirs")));
    assert!(is_link_to(&old.join("skills"), &new.join("skills")));
    home.write(".MemoryPilot/agents/.DS_Store", "finder");
    assert_eq!(without_logs(snapshot(&home)), without_logs(done.clone()));

    // Un recâblage resté en route : un lien, un import et la place de marché à l'ancien chemin.
    let link = home.p(".claude/skills/mine");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(old.join("skills/mine"), &link).unwrap();
    let new_import = format!("@{}", new.join("rules/AGENTS.md").display());
    let old_import = format!("@{}", old.join("rules/AGENTS.md").display());
    home.write(
        ".gemini/GEMINI.md",
        &home
            .read(".gemini/GEMINI.md")
            .replace(&new_import, &old_import),
    );
    home.write(
        ".claude/plugins/known_marketplaces.json",
        &home
            .read(".claude/plugins/known_marketplaces.json")
            .replace(&new.display().to_string(), &old.display().to_string()),
    );
    assert_eq!(
        pointing_at_old(&home),
        [
            ".claude/plugins/known_marketplaces.json",
            ".claude/skills/mine",
            ".gemini/GEMINI.md"
        ]
    );
    let out = home.stdout(&["agents", "move"]);
    assert!(out.contains("already in place: rewiring only"), "{}", out);
    assert_eq!(pointing_at_old(&home), Vec::<String>::new(), "{}", out);
    assert_eq!(without_logs(snapshot(&home)), without_logs(done));
}

#[test]
fn ce_qui_reste_a_l_ancien_chemin_est_dit() {
    let home = legacy_install("move-leftover");
    // Un lien fait à la main vers l'ancien dossier, hors du manifeste : pas à nous de le refaire.
    std::os::unix::fs::symlink(
        home.p(OLD).join("skills/mine"),
        home.p(".cursor/skills-mine"),
    )
    .unwrap();
    home.mkdirs(&[".cursor/skills"]);
    std::os::unix::fs::symlink(
        home.p(OLD).join("vendor/theirs"),
        home.p(".cursor/skills/theirs"),
    )
    .unwrap();
    let (code, out, err) = home.run_env(&["agents", "move"], &[]);
    assert_eq!(code, 1, "{}{}", out, err);
    assert!(
        out.contains("still points to ~/.MemoryPilot/agents: link ~/.cursor/skills/theirs"),
        "{}",
        out
    );
    assert!(out.contains("run McpHub agents move again"), "{}", out);
    assert!(
        home.p(NEW).join(".manifest.json").is_file(),
        "moved all the same"
    );
}

#[test]
fn une_passe_de_mise_a_jour_rend_un_document_json() {
    let home = Home::new("auto-update-json");
    home.mkdirs(&[".claude"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    let out = home.stdout(&["agents", "auto-update", "--json"]);
    let answer: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        answer,
        serde_json::json!({"ok": true, "updated": [], "held": [], "waiting": 0})
    );
    let state: Value =
        serde_json::from_str(&home.read(".McpHub/agents-state/state/agents-updates.json")).unwrap();
    assert!(state["last_run"].as_u64().unwrap() > 0);
}

// ─── Réglages imposés : les outils refusés à Claude Code ─────────────────

/// Des réglages écrits à la main, avec leur propre mise en page : quatre espaces, un objet
/// sur une ligne, une règle `deny` déjà là, et d'autres clés avant et après.
const SETTINGS: &str = "{\n    \"model\": \"opus\",\n    \"permissions\": {\n        \"allow\": [\"Bash(ls *)\"],\n        \"deny\": [\n            \"Read(./.env)\",\n            \"mcp__Example_Server\"\n        ],\n        \"defaultMode\": \"auto\"\n    },\n    \"env\": {\"EXAMPLE\": \"1\"}\n}\n";
const SETTINGS_FILE: &str = ".claude/settings.json";
const ENFORCED: &str = ".McpHub/agents/enforced.json";
const SETTINGS_BACKUPS: &str = ".McpHub/agents-state/state/enforced-backups";

fn deny_entries(home: &Home) -> Vec<Value> {
    home.manifest()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "deny_rule")
        .cloned()
        .collect()
}

fn enforced_json(home: &Home, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["agents", "enforced"];
    all.extend(args);
    all.push("--json");
    let (code, out, err) = home.run_env(&all, &[]);
    let value = serde_json::from_str(out.trim())
        .unwrap_or_else(|e| panic!("{:?}: {} in {:?} ({})", args, e, out, err));
    (code, value)
}

fn deny_states(home: &Home) -> Vec<(String, String)> {
    let (_, listed) = enforced_json(home, &["list"]);
    listed["clients"][0]["deny"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| {
            (
                rule["rule"].as_str().unwrap().to_string(),
                rule["state"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn une_regle_imposee_est_posee_adoptee_reposee_et_retiree() {
    let home = Home::new("enforced");
    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "setup", "--tools", "claude"]);
    // Pas de fichier source : rien n'est écrit, rien n'est noté.
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS);
    assert!(!home.p(ENFORCED).exists());
    assert!(deny_entries(&home).is_empty());

    // Une ligne déjà écrite à la main est adoptée : ni doublon, ni écriture, ni copie gardée.
    let out = home.stdout(&["agents", "enforced", "add-deny", "mcp__Example_Server"]);
    assert!(
        out.contains("already in the settings of Claude Code"),
        "{}",
        out
    );
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS);
    assert!(!home.p(SETTINGS_BACKUPS).exists());
    let noted = deny_entries(&home);
    assert_eq!(noted.len(), 1, "{:?}", noted);
    assert_eq!(noted[0]["value"], "mcp__Example_Server");
    assert_eq!(noted[0]["adopted"], true);
    assert_eq!(noted[0]["tool"], "claude");

    // Une nouvelle règle : une ligne de plus, à la mise en page du fichier, et rien d'autre.
    let out = home.stdout(&["agents", "enforced", "add-deny", " WebSearch "]);
    assert!(out.contains("Added \"WebSearch\""), "{}", out);
    let with_rule = SETTINGS.replace(
        "\"mcp__Example_Server\"\n",
        "\"mcp__Example_Server\",\n            \"WebSearch\"\n",
    );
    assert_eq!(home.read(SETTINGS_FILE), with_rule);
    let backups = files_under(&home.p(SETTINGS_BACKUPS));
    assert_eq!(backups.len(), 1, "{:?}", backups);
    assert_eq!(
        home.read(&format!("{}/{}", SETTINGS_BACKUPS, backups[0])),
        SETTINGS,
        "la copie gardée est le fichier d'avant la première modification"
    );
    assert_eq!(
        deny_states(&home),
        [
            ("mcp__Example_Server".to_string(), "adopted".to_string()),
            ("WebSearch".to_string(), "applied".to_string())
        ]
    );
    let source: Value = serde_json::from_str(&home.read(ENFORCED)).unwrap();
    assert_eq!(
        source,
        serde_json::json!({"claude": {"deny": ["mcp__Example_Server", "WebSearch"]}})
    );

    // Une synchronisation sans changement n'écrit rien.
    let watched = [
        home.p(SETTINGS_FILE),
        home.p(".McpHub/agents/.manifest.json"),
    ];
    let before = mtimes(&watched);
    std::thread::sleep(Duration::from_millis(20));
    home.run(&["agents", "sync"]);
    assert_eq!(mtimes(&watched), before);

    // La ligne posée disparaît (réglages réécrits à la main) : la synchronisation la repose.
    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "sync"]);
    assert_eq!(home.read(SETTINGS_FILE), with_rule);
    assert_eq!(
        files_under(&home.p(SETTINGS_BACKUPS)).len(),
        1,
        "une seule copie"
    );

    // Une règle écrite à la main dans le fichier source est posée elle aussi ; une règle
    // sans effet est laissée de côté et signalée.
    home.write(
        ENFORCED,
        r#"{"claude": {"deny": ["mcp__Example_Server", "WebSearch", "mcp__other__tool(a:b)", "Bash(rm *)"]}, "codex": {"kept": true}}"#,
    );
    let (_, synced) = {
        let (code, out, _) = home.run_env(&["agents", "sync", "--json"], &[]);
        (code, serde_json::from_str::<Value>(out.trim()).unwrap())
    };
    assert!(
        synced["done"].to_string().contains("Bash(rm *)"),
        "{}",
        synced
    );
    assert!(
        synced["skipped"].to_string().contains("parentheses"),
        "{}",
        synced
    );
    let with_two = with_rule.replace(
        "\"WebSearch\"\n",
        "\"WebSearch\",\n            \"Bash(rm *)\"\n",
    );
    assert_eq!(home.read(SETTINGS_FILE), with_two);
    assert!(
        deny_states(&home).contains(&("mcp__other__tool(a:b)".to_string(), "error".to_string()))
    );

    // Retraits : la règle posée par McpHub part, la règle adoptée reste dans les réglages.
    home.run(&["agents", "enforced", "remove-deny", "Bash(rm *)"]);
    home.run(&["agents", "enforced", "remove-deny", "mcp__other__tool(a:b)"]);
    let out = home.stdout(&["agents", "enforced", "remove-deny", "WebSearch"]);
    assert!(out.contains("Removed \"WebSearch\"."), "{}", out);
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS, "octet pour octet");
    let (code, removed) = enforced_json(&home, &["remove-deny", "mcp__Example_Server"]);
    assert_eq!(code, 0, "{}", removed);
    assert_eq!(removed["left_in_place"], true, "{}", removed);
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS);
    assert!(deny_entries(&home).is_empty());
    // Une section que McpHub ne lit pas encore reste dans le fichier source.
    let source: Value = serde_json::from_str(&home.read(ENFORCED)).unwrap();
    assert_eq!(source, serde_json::json!({"codex": {"kept": true}}));
}

#[test]
fn un_fichier_de_reglages_absent_n_est_cree_que_pour_une_regle() {
    let home = Home::new("enforced-new");
    home.mkdirs(&[".claude"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    assert!(!home.p(SETTINGS_FILE).exists());

    // Le fichier source arrive avec le dossier (nouvelle machine) : un essai à blanc
    // l'annonce sans rien écrire, puis `setup` crée le fichier de réglages.
    home.write(
        ENFORCED,
        "{\"claude\": {\"deny\": [\"mcp__Example_Server\"]}}\n",
    );
    let out = home.stdout(&["agents", "setup", "--tools", "claude", "--dry-run"]);
    assert!(
        out.contains("would add deny rule \"mcp__Example_Server\" to ~/.claude/settings.json"),
        "{}",
        out
    );
    assert!(!home.p(SETTINGS_FILE).exists());
    home.run(&["agents", "setup", "--tools", "claude"]);
    let created =
        "{\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  }\n}\n";
    assert_eq!(home.read(SETTINGS_FILE), created);
    assert!(
        !home.p(SETTINGS_BACKUPS).exists(),
        "rien à garder d'un fichier créé"
    );
    assert_eq!(deny_entries(&home)[0]["created"], "file");

    // `uninstall` retire ce que McpHub a posé : ici le fichier entier, qu'il avait créé.
    home.run(&["agents", "uninstall"]);
    assert!(!home.p(SETTINGS_FILE).exists());
    assert!(home.p(ENFORCED).is_file(), "le fichier source reste");

    // Rebranché, puis une clé ajoutée à la main : le fichier n'est plus seulement le nôtre.
    home.run(&["agents", "setup", "--tools", "claude"]);
    assert_eq!(home.read(SETTINGS_FILE), created);
    let edited = created.replace(
        "{\n  \"permissions\"",
        "{\n  \"model\": \"opus\",\n  \"permissions\"",
    );
    home.write(SETTINGS_FILE, &edited);
    home.run(&["agents", "uninstall", "--tools", "claude"]);
    assert_eq!(home.read(SETTINGS_FILE), "{\n  \"model\": \"opus\"\n}\n");
}

#[test]
fn desinstaller_retire_les_regles_posees_et_laisse_les_autres() {
    let home = Home::new("enforced-uninstall");
    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.run(&["agents", "enforced", "add-deny", "mcp__Example_Server"]);
    home.run(&["agents", "enforced", "add-deny", "WebSearch"]);
    home.run(&["agents", "enforced", "add-deny", "mcp__another__one_tool"]);
    assert!(home.read(SETTINGS_FILE).contains("mcp__another__one_tool"));

    let out = home.stdout(&["agents", "uninstall", "--dry-run"]);
    assert!(
        out.contains("would remove deny rule \"WebSearch\""),
        "{}",
        out
    );
    assert!(home.read(SETTINGS_FILE).contains("WebSearch"));

    let out = home.stdout(&["agents", "uninstall"]);
    assert!(out.contains("remove deny rule \"WebSearch\""), "{}", out);
    assert!(
        out.contains("deny rule \"mcp__Example_Server\" was there before McpHub, left in place"),
        "{}",
        out
    );
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS, "octet pour octet");
    assert!(deny_entries(&home).is_empty());
}

#[test]
fn des_reglages_illisibles_ne_sont_jamais_ecrits() {
    let home = Home::new("enforced-broken");
    home.mkdirs(&[".claude"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.write(ENFORCED, "{\"claude\": {\"deny\": [\"WebSearch\"]}}\n");
    let sync = |home: &Home| -> Value {
        let (code, out, err) = home.run_env(&["agents", "sync", "--json"], &[]);
        assert_eq!(code, 0, "{}{}", out, err);
        serde_json::from_str(out.trim()).unwrap()
    };
    for (broken, said) in [
        ("{\n  \"model\": \"opus\",\n", "is not valid JSON"),
        ("[]\n", "is not a JSON object"),
        (
            "{\"permissions\": []}\n",
            "\\\"permissions\\\" that is not an object",
        ),
        (
            "{\"permissions\": {\"deny\": \"WebSearch\"}}\n",
            "\\\"permissions.deny\\\" that is not a list",
        ),
        ("", "is not valid JSON"),
    ] {
        home.write(SETTINGS_FILE, broken);
        // Le reste de la synchronisation se fait : un nouveau skill est lié malgré l'erreur.
        let skill = format!("skill-{}", said.len() + broken.len());
        home.add_skill(&skill);
        let synced = sync(&home);
        assert_eq!(synced["ok"], false, "{}", synced);
        assert!(
            synced["errors"].to_string().contains(said),
            "{} / {}",
            said,
            synced
        );
        assert!(synced["done"].to_string().contains(&skill), "{}", synced);
        assert_eq!(home.read(SETTINGS_FILE), broken, "pas une écriture");
        assert_eq!(
            deny_states(&home),
            [("WebSearch".to_string(), "error".to_string())]
        );
    }
    assert!(!home.p(SETTINGS_BACKUPS).exists());
    // Le fichier source illisible : même prudence, et les règles posées restent.
    home.write(SETTINGS_FILE, "{}\n");
    assert_eq!(sync(&home)["ok"], true);
    assert!(home.read(SETTINGS_FILE).contains("WebSearch"));
    let posed = home.read(SETTINGS_FILE);
    home.write(ENFORCED, "{\"claude\": {\"deny\": \"WebSearch\"}}\n");
    let synced = sync(&home);
    assert!(
        synced["errors"]
            .to_string()
            .contains("claude.deny must be a list of strings"),
        "{}",
        synced
    );
    assert_eq!(home.read(SETTINGS_FILE), posed);
    assert_eq!(deny_entries(&home).len(), 1, "toujours notée");
    // Réparé : la synchronisation suivante reprend.
    std::fs::remove_file(home.p(ENFORCED)).unwrap();
    assert_eq!(sync(&home)["ok"], true);
    assert_eq!(home.read(SETTINGS_FILE), "{}\n");
}

#[test]
fn des_reglages_lies_sont_ecrits_dans_le_fichier_reel() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("enforced-link");
    home.write("dotfiles/settings.json", SETTINGS);
    std::fs::set_permissions(
        home.p("dotfiles/settings.json"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    home.mkdirs(&[".claude"]);
    std::os::unix::fs::symlink(home.p("dotfiles/settings.json"), home.p(SETTINGS_FILE)).unwrap();
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.run(&["agents", "enforced", "add-deny", "WebSearch"]);
    assert!(is_link_to(
        &home.p(SETTINGS_FILE),
        &home.p("dotfiles/settings.json")
    ));
    assert!(home
        .read("dotfiles/settings.json")
        .contains("\"WebSearch\""));
    let mode = std::fs::metadata(home.p("dotfiles/settings.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "les droits du fichier sont gardés");
    assert_eq!(files_under(&home.p("dotfiles")), ["settings.json"]);
    home.run(&["agents", "enforced", "remove-deny", "WebSearch"]);
    assert_eq!(home.read("dotfiles/settings.json"), SETTINGS);
    assert!(is_link_to(
        &home.p(SETTINGS_FILE),
        &home.p("dotfiles/settings.json")
    ));
}

#[test]
fn une_regle_sans_effet_vide_ou_en_double_est_refusee() {
    let home = Home::new("enforced-invalid");
    // Avant `setup` : le dossier n'existe pas, rien n'est créé.
    let (code, refused) = enforced_json(&home, &["add-deny", "WebSearch"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_set_up")));
    assert!(!home.p(".McpHub").exists());

    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.run(&["agents", "enforced", "add-deny", "WebSearch"]);
    let posed = home.read(SETTINGS_FILE);
    for (rule, said) in [
        ("mcp__example__tool(param:value)", "parentheses"),
        ("mcp__example(*)", "parentheses"),
        ("   ", "cannot be empty"),
        ("WebSearch", "already in the list"),
    ] {
        let (code, refused) = enforced_json(&home, &["add-deny", rule]);
        assert_eq!(code, 1, "{}", refused);
        assert_eq!(refused["code"], "invalid", "{}", refused);
        assert!(
            refused["error"].as_str().unwrap().contains(said),
            "{}",
            refused
        );
        let (code, _, err) = home.run_env(&["agents", "enforced", "add-deny", rule], &[]);
        assert_eq!(code, 2);
        assert!(err.contains(said), "{}", err);
    }
    let (code, refused) = enforced_json(&home, &["add-deny"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("invalid")));
    let (code, refused) = enforced_json(&home, &["remove-deny", "Unknown"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_found")));
    let (code, refused) = enforced_json(&home, &["rename"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("invalid")));
    assert_eq!(home.read(SETTINGS_FILE), posed);
    assert_eq!(deny_states(&home).len(), 1);
    // Une règle à parenthèses d'un outil intégré est une règle de Claude Code : acceptée.
    let (code, added) = enforced_json(&home, &["add-deny", "Bash(rm *)"]);
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("applied")),
        "{}",
        added
    );
    let out = home.stdout(&["agents", "enforced"]);
    assert!(out.contains("applied  Bash(rm *)"), "{}", out);
}

#[test]
fn a_l_ancien_emplacement_rien_n_est_impose() {
    let home = legacy_install("enforced-legacy");
    home.run(&["agents", "setup"]);
    home.write(SETTINGS_FILE, SETTINGS);
    home.write(
        &format!("{}/enforced.json", OLD),
        "{\"claude\": {\"deny\": [\"WebSearch\"]}}\n",
    );
    let (code, out, err) = home.run_env(&["agents", "sync", "--json"], &[]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.contains("McpHub agents move"), "{}", out);
    assert_eq!(home.read(SETTINGS_FILE), SETTINGS);
    let manifest = home.read(&format!("{}/.manifest.json", OLD));
    assert!(
        !manifest.contains("deny_rule"),
        "MemoryPilot relit ce manifeste"
    );
    let (_, listed) = enforced_json(&home, &["list"]);
    assert_eq!(listed["available"], false, "{}", listed);
    assert_eq!(listed["clients"][0]["deny"][0]["state"], "missing");
}

// ─── Réglages imposés à Codex ────────────────────────────────────────────

/// Un `config.toml` écrit à la main : commentaires, clés entre guillemets, table en ligne,
/// tableau sur plusieurs lignes, un serveur déjà coupé et un plugin activé.
const CODEX_CONFIG: &str = r#"# Réglages de Codex
model = "example-model" # le modèle

[mcp_servers.example]
command = "npx" # lanceur
args = [
  "-y", # sans question
  "example-server",
]
env = { TOKEN_FILE = "~/.example", "quoted key" = 'literal \ value' }

# Un serveur distant
[mcp_servers."second server"]
url = "https://example.com/mcp"
enabled = true # rallumé de temps en temps
disabled_tools = ["delete_item"]

[mcp_servers.already-off]
command = "example"
enabled = false

[plugins."example-plugin@example-market"]
enabled = true

[tui]
theme = "dark"
"#;
const CODEX_FILE: &str = ".codex/config.toml";

fn codex_entries(home: &Home) -> Vec<Value> {
    home.manifest()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "codex_setting")
        .cloned()
        .collect()
}

fn codex_states(home: &Home) -> Vec<(String, String)> {
    let (_, listed) = enforced_json(home, &["list"]);
    assert_eq!(listed["clients"][1]["id"], "codex", "{}", listed);
    listed["clients"][1]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["label"].as_str().unwrap().to_string(),
                row["state"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn sync_json(home: &Home) -> Value {
    let (code, out, err) = home.run_env(&["agents", "sync", "--json"], &[]);
    assert_eq!(code, 0, "{}{}", out, err);
    serde_json::from_str(out.trim()).unwrap()
}

#[test]
fn un_reglage_de_codex_est_pose_adopte_repose_et_defait() {
    let home = Home::new("codex");
    home.write(CODEX_FILE, CODEX_CONFIG);
    home.run(&["agents", "setup", "--tools", "codex"]);
    // Pas de fichier source : rien n'est écrit, rien n'est noté.
    assert_eq!(home.read(CODEX_FILE), CODEX_CONFIG);
    assert!(codex_entries(&home).is_empty());

    // Un serveur déjà coupé à la main est adopté : ni écriture, ni copie gardée.
    let out = home.stdout(&["agents", "enforced", "add-codex", "server", "already-off"]);
    assert!(
        out.contains("already disabled in the config of Codex"),
        "{}",
        out
    );
    assert_eq!(home.read(CODEX_FILE), CODEX_CONFIG);
    assert!(!home.p(SETTINGS_BACKUPS).exists());
    let noted = codex_entries(&home);
    assert_eq!(noted.len(), 1, "{:?}", noted);
    assert_eq!(noted[0]["adopted"], true);
    assert_eq!(noted[0]["tool"], "codex");
    assert_eq!(
        noted[0]["setting"],
        serde_json::json!({"form": "server", "server": "already-off"})
    );

    // Les trois formes : une ligne sous l'en-tête, une valeur changée, un outil de plus.
    let out = home.stdout(&["agents", "enforced", "add-codex", "server", "example"]);
    assert!(
        out.contains("Disabled server \"example\" in Codex."),
        "{}",
        out
    );
    let with_server = CODEX_CONFIG.replace(
        "'literal \\ value' }\n",
        "'literal \\ value' }\nenabled = false\n",
    );
    assert_eq!(home.read(CODEX_FILE), with_server);
    let backups = files_under(&home.p(SETTINGS_BACKUPS));
    assert_eq!(backups.len(), 1, "{:?}", backups);
    assert!(
        backups[0].starts_with("codex-config-") && backups[0].ends_with(".toml"),
        "{:?}",
        backups
    );
    assert_eq!(
        home.read(&format!("{}/{}", SETTINGS_BACKUPS, backups[0])),
        CODEX_CONFIG,
        "la copie gardée est le fichier d'avant la première modification"
    );
    let (code, added) = enforced_json(
        &home,
        &["add-codex", "plugin", "example-plugin@example-market"],
    );
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("applied")),
        "{}",
        added
    );
    let (code, added) = enforced_json(
        &home,
        &["add-codex", "tool", "second server", "create_item"],
    );
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("applied")),
        "{}",
        added
    );
    let (code, added) = enforced_json(
        &home,
        &["add-codex", "tool", "second server", "delete_item"],
    );
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("adopted")),
        "{}",
        added
    );
    let (code, added) = enforced_json(&home, &["add-codex", "tool", "example", "search"]);
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("applied")),
        "{}",
        added
    );
    let posed = with_server
        .replace(
            "enabled = false\n\n# Un serveur distant",
            "enabled = false\ndisabled_tools = [\"search\"]\n\n# Un serveur distant",
        )
        .replace(
            "[plugins.\"example-plugin@example-market\"]\nenabled = true",
            "[plugins.\"example-plugin@example-market\"]\nenabled = false",
        )
        .replace("[\"delete_item\"]", "[\"delete_item\", \"create_item\"]");
    assert_eq!(home.read(CODEX_FILE), posed, "rien d'autre ne change");
    assert_eq!(
        files_under(&home.p(SETTINGS_BACKUPS)).len(),
        1,
        "une seule copie"
    );
    assert_eq!(
        codex_states(&home),
        [
            ("server \"already-off\"", "adopted"),
            ("server \"example\"", "applied"),
            ("tool \"search\" of server \"example\"", "applied"),
            (
                "tool \"create_item\" of server \"second server\"",
                "applied"
            ),
            (
                "tool \"delete_item\" of server \"second server\"",
                "adopted"
            ),
            ("plugin \"example-plugin@example-market\"", "applied"),
        ]
        .map(|(label, state)| (label.to_string(), state.to_string()))
    );
    let source: Value = serde_json::from_str(&home.read(ENFORCED)).unwrap();
    assert_eq!(
        source,
        serde_json::json!({"codex": {
            "disabled_servers": ["already-off", "example"],
            "disabled_tools": {
                "example": ["search"],
                "second server": ["create_item", "delete_item"],
            },
            "disabled_plugins": ["example-plugin@example-market"],
        }})
    );
    // Ce que la pose a trouvé est noté, pour le rendre au retrait.
    let before = |form: &str, name: &str| {
        codex_entries(&home)
            .into_iter()
            .find(|entry| entry["setting"]["form"] == form && entry["setting"][form] == name)
            .map(|entry| entry["before"].clone())
            .unwrap()
    };
    assert_eq!(before("plugin", "example-plugin@example-market"), "enabled");
    assert_eq!(before("tool", "search"), "no_list");
    assert_eq!(before("tool", "create_item"), Value::Null);

    // Rien à faire : la synchronisation n'écrit rien.
    let synced = sync_json(&home);
    assert_eq!(synced["done"], serde_json::json!([]), "{}", synced);

    // Rallumé à la main, ou réécrit par Codex : la synchronisation suivante le recoupe.
    home.write(CODEX_FILE, &with_server);
    let synced = sync_json(&home);
    assert!(
        synced["done"].to_string().contains(
            "disable plugin \\\"example-plugin@example-market\\\" in ~/.codex/config.toml"
        ),
        "{}",
        synced
    );
    assert_eq!(home.read(CODEX_FILE), posed);

    // Le retrait rend ce qu'il y avait : la clé absente, `true`, la liste d'avant.
    let (code, removed) = enforced_json(&home, &["remove-codex", "server", "already-off"]);
    assert_eq!(
        (code, removed["left_in_place"].as_bool()),
        (0, Some(true)),
        "{}",
        removed
    );
    assert_eq!(removed["file"], "~/.codex/config.toml");
    assert_eq!(
        home.read(CODEX_FILE),
        posed,
        "un réglage adopté n'est jamais défait"
    );
    let out = home.stdout(&[
        "agents",
        "enforced",
        "remove-codex",
        "tool",
        "second server",
        "delete_item",
    ]);
    assert!(
        out.contains("still disabled in ~/.codex/config.toml"),
        "{}",
        out
    );
    for args in [
        vec!["server", "example"],
        vec!["tool", "example", "search"],
        vec!["tool", "second server", "create_item"],
    ] {
        let mut all = vec!["remove-codex"];
        all.extend(args);
        let (code, removed) = enforced_json(&home, &all);
        assert_eq!(
            (code, removed["left_in_place"].as_bool()),
            (0, Some(false)),
            "{}",
            removed
        );
    }
    let out = home.stdout(&[
        "agents",
        "enforced",
        "remove-codex",
        "plugin",
        "example-plugin@example-market",
    ]);
    assert!(
        out.contains("Removed plugin \"example-plugin@example-market\" from the list."),
        "{}",
        out
    );
    assert_eq!(home.read(CODEX_FILE), CODEX_CONFIG, "octet pour octet");
    assert!(codex_entries(&home).is_empty());
    assert!(
        !home.p(ENFORCED).exists(),
        "le fichier source vidé est retiré"
    );
}

#[test]
fn un_serveur_que_codex_n_a_pas_n_est_pas_cree() {
    let home = Home::new("codex-absent");
    home.mkdirs(&[".codex"]);
    home.run(&["agents", "setup", "--tools", "codex"]);
    // Pas de `config.toml` : il n'est pas créé.
    let (code, added) = enforced_json(&home, &["add-codex", "server", "example"]);
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("missing")),
        "{}",
        added
    );
    assert!(
        added["detail"]
            .as_str()
            .unwrap()
            .contains("Codex has no MCP server \"example\" in ~/.codex/config.toml"),
        "{}",
        added
    );
    assert_eq!(added["sync"]["ok"], true, "{}", added);
    assert!(!home.p(CODEX_FILE).exists());

    // Un fichier qui ne décrit ni ce serveur ni ce plugin : rien n'y est écrit.
    home.write(CODEX_FILE, CODEX_CONFIG);
    home.run(&["agents", "enforced", "add-codex", "server", "later"]);
    home.run(&["agents", "enforced", "add-codex", "tool", "later", "drop"]);
    let out = home.stdout(&[
        "agents",
        "enforced",
        "add-codex",
        "plugin",
        "later@example-market",
    ]);
    assert!(
        out.contains("not disabled in Codex yet. Codex has no plugin \"later@example-market\""),
        "{}",
        out
    );
    assert_eq!(
        home.read(CODEX_FILE),
        CODEX_CONFIG.replace(
            "'literal \\ value' }\n",
            "'literal \\ value' }\nenabled = false\n",
        ),
        "seul le serveur décrit est coupé"
    );
    assert!(codex_states(&home)[1..]
        .iter()
        .all(|(_, state)| state == "missing"));
    assert_eq!(codex_entries(&home).len(), 1);
    assert_eq!(sync_json(&home)["done"], serde_json::json!([]));

    // Le serveur est ajouté à Codex plus tard : la synchronisation suivante le coupe.
    let with_later = format!(
        "{}\n[mcp_servers.later]\ncommand = \"later\"\n",
        home.read(CODEX_FILE)
    );
    home.write(CODEX_FILE, &with_later);
    let synced = sync_json(&home);
    assert_eq!(synced["ok"], true, "{}", synced);
    assert!(
        home.read(CODEX_FILE).ends_with(
            "[mcp_servers.later]\ncommand = \"later\"\nenabled = false\ndisabled_tools = [\"drop\"]\n"
        ),
        "{}",
        home.read(CODEX_FILE)
    );
    // Retiré de Codex : rien de McpHub n'y reste, l'entrée n'est plus notée.
    home.write(CODEX_FILE, CODEX_CONFIG);
    home.add_skill("after");
    sync_json(&home);
    assert_eq!(codex_entries(&home).len(), 1, "{:?}", codex_entries(&home));
}

#[test]
fn un_config_toml_illisible_n_est_jamais_ecrit() {
    let home = Home::new("codex-broken");
    home.mkdirs(&[".codex"]);
    home.run(&["agents", "setup", "--tools", "codex"]);
    home.write(
        ENFORCED,
        "{\"codex\": {\"disabled_servers\": [\"example\"], \"disabled_tools\": {\"example\": [\"search\"]}}}\n",
    );
    for (broken, said) in [
        ("[mcp_servers.example\ncommand = \"npx\"\n", "is not valid TOML (line 1"),
        (
            "[mcp_servers.example]\ncommand = \"a\"\ncommand = \"b\"\n",
            "is not valid TOML (line 3",
        ),
        ("mcp_servers = 3\n", "\\\"mcp_servers\\\" that is not a table"),
        (
            "[mcp_servers]\nexample = \"npx\"\n",
            "\\\"mcp_servers.example\\\" that is not a table",
        ),
        (
            "[mcp_servers.example]\ncommand = \"npx\"\nenabled = \"no\"\ndisabled_tools = [\"search\"]\n",
            "\\\"mcp_servers.example.enabled\\\" that is neither true nor false",
        ),
        (
            "[mcp_servers.example]\ncommand = \"npx\"\nenabled = false\ndisabled_tools = \"search\"\n",
            "\\\"mcp_servers.example.disabled_tools\\\" that is not a list of strings",
        ),
        (
            "mcp_servers.example.command = \"npx\"\n",
            "without a [header] line of its own",
        ),
    ] {
        home.write(CODEX_FILE, broken);
        // Le reste de la synchronisation se fait : un nouveau skill est lié malgré l'erreur.
        let skill = format!("skill-{}", said.len() + broken.len());
        home.add_skill(&skill);
        let synced = sync_json(&home);
        assert_eq!(synced["ok"], false, "{}", synced);
        assert!(
            synced["errors"].to_string().contains(said),
            "{} / {}",
            said,
            synced
        );
        assert!(synced["done"].to_string().contains(&skill), "{}", synced);
        assert_eq!(home.read(CODEX_FILE), broken, "pas une écriture");
    }
    assert!(!home.p(SETTINGS_BACKUPS).exists());
    home.write(CODEX_FILE, "[mcp_servers.example\n");
    assert!(codex_states(&home)
        .iter()
        .all(|(_, state)| state == "error"));
    let (_, listed) = enforced_json(&home, &["list"]);
    assert!(
        listed["clients"][1]["error"]
            .as_str()
            .unwrap()
            .contains("is not valid TOML"),
        "{}",
        listed
    );

    // Le fichier source illisible : même prudence, et ce qui est posé reste.
    home.write(CODEX_FILE, "[mcp_servers.example]\ncommand = \"npx\"\n");
    assert_eq!(sync_json(&home)["ok"], true);
    let posed = home.read(CODEX_FILE);
    assert_eq!(
        posed,
        "[mcp_servers.example]\ncommand = \"npx\"\nenabled = false\ndisabled_tools = [\"search\"]\n"
    );
    for (source, said) in [
        ("{\"codex\": []}\n", "codex must be an object"),
        (
            "{\"codex\": {\"disabled_servers\": \"example\"}}\n",
            "codex.disabled_servers must be a list of strings",
        ),
        (
            "{\"codex\": {\"disabled_tools\": [\"search\"]}}\n",
            "codex.disabled_tools must be an object",
        ),
    ] {
        home.write(ENFORCED, source);
        let synced = sync_json(&home);
        assert!(synced["errors"].to_string().contains(said), "{}", synced);
        assert_eq!(home.read(CODEX_FILE), posed);
        assert_eq!(codex_entries(&home).len(), 2, "toujours notés");
    }
    // Réparé : la synchronisation suivante reprend, et rend le fichier d'avant.
    std::fs::remove_file(home.p(ENFORCED)).unwrap();
    assert_eq!(sync_json(&home)["ok"], true);
    assert_eq!(
        home.read(CODEX_FILE),
        "[mcp_servers.example]\ncommand = \"npx\"\n"
    );
}

#[test]
fn desinstaller_rend_a_codex_son_fichier_octet_pour_octet() {
    let home = Home::new("codex-uninstall");
    // Fins de ligne CRLF : elles sont gardées, y compris dans ce qui est ajouté.
    let config = CODEX_CONFIG.replace('\n', "\r\n");
    home.write(CODEX_FILE, &config);
    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "setup", "--tools", "claude,codex"]);
    home.run(&["agents", "enforced", "add-deny", "WebSearch"]);
    home.run(&["agents", "enforced", "add-codex", "server", "example"]);
    home.run(&["agents", "enforced", "add-codex", "server", "second server"]);
    home.run(&["agents", "enforced", "add-codex", "server", "already-off"]);
    home.run(&[
        "agents",
        "enforced",
        "add-codex",
        "tool",
        "example",
        "search",
    ]);
    home.run(&[
        "agents",
        "enforced",
        "add-codex",
        "tool",
        "example",
        "fetch",
    ]);
    home.run(&[
        "agents",
        "enforced",
        "add-codex",
        "plugin",
        "example-plugin@example-market",
    ]);
    let posed = home.read(CODEX_FILE);
    assert_eq!(
        posed,
        config
            .replace(
                "'literal \\ value' }\r\n",
                "'literal \\ value' }\r\nenabled = false\r\ndisabled_tools = [\"search\", \"fetch\"]\r\n",
            )
            .replace("enabled = true", "enabled = false")
    );
    assert!(
        !posed.replace("\r\n", "").contains('\n'),
        "pas de fin de ligne mêlée"
    );

    let out = home.stdout(&["agents", "uninstall", "--tools", "codex", "--dry-run"]);
    assert!(
        out.contains("would stop disabling server \"example\" in ~/.codex/config.toml"),
        "{}",
        out
    );
    assert_eq!(home.read(CODEX_FILE), posed);

    // Seul Codex est débranché : la règle de Claude Code reste.
    let out = home.stdout(&["agents", "uninstall", "--tools", "codex"]);
    assert!(
        out.contains("stop disabling tool \"fetch\" of server \"example\""),
        "{}",
        out
    );
    assert!(
        out.contains("server \"already-off\" was disabled there before McpHub, left as it is"),
        "{}",
        out
    );
    assert_eq!(home.read(CODEX_FILE), config, "octet pour octet");
    assert!(codex_entries(&home).is_empty());
    assert!(home.read(SETTINGS_FILE).contains("WebSearch"));
    // Codex n'est plus branché : la liste est gardée, rien n'est reposé.
    let synced = sync_json(&home);
    assert_eq!(synced["ok"], true, "{}", synced);
    assert_eq!(home.read(CODEX_FILE), config);
    let (_, listed) = enforced_json(&home, &["list"]);
    assert_eq!(listed["clients"][1]["wired"], false, "{}", listed);
    assert!(
        listed["clients"][1]["settings"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("Codex is not connected"),
        "{}",
        listed
    );
}

#[test]
fn rien_n_est_impose_a_un_codex_non_branche() {
    let home = Home::new("codex-unwired");
    home.write(CODEX_FILE, CODEX_CONFIG);
    home.write(SETTINGS_FILE, SETTINGS);
    home.run(&["agents", "setup", "--tools", "claude"]);
    let (code, added) = enforced_json(&home, &["add-codex", "server", "example"]);
    assert_eq!(
        (code, added["state"].as_str()),
        (0, Some("missing")),
        "{}",
        added
    );
    assert!(
        added["detail"]
            .as_str()
            .unwrap()
            .contains("Codex is not connected"),
        "{}",
        added
    );
    assert_eq!(home.read(CODEX_FILE), CODEX_CONFIG);
    assert!(codex_entries(&home).is_empty());
    assert_eq!(
        home.read(SETTINGS_FILE),
        SETTINGS,
        "Claude Code n'est pas touché"
    );
    assert!(home.read(ENFORCED).contains("disabled_servers"));
    // Branché ensuite : le réglage gardé dans la liste est posé.
    home.run(&["agents", "setup", "--tools", "claude,codex"]);
    assert!(home
        .read(CODEX_FILE)
        .contains("'literal \\ value' }\nenabled = false\n"));
    assert_eq!(
        codex_states(&home),
        [("server \"example\"".to_string(), "applied".to_string())]
    );
}

#[test]
fn le_fichier_de_codex_suit_codex_home_et_un_lien() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("codex-home");
    home.write("dotfiles/config.toml", CODEX_CONFIG);
    std::fs::set_permissions(
        home.p("dotfiles/config.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    home.mkdirs(&["elsewhere", ".codex"]);
    std::os::unix::fs::symlink(
        home.p("dotfiles/config.toml"),
        home.p("elsewhere/config.toml"),
    )
    .unwrap();
    let codex_home = home.p("elsewhere");
    let vars: [(&str, &Path); 1] = [("CODEX_HOME", &codex_home)];
    let run = |args: &[&str]| {
        let (code, out, err) = home.run_env(args, &vars);
        assert_eq!(code, 0, "{:?}: {}{}", args, out, err);
        out
    };
    run(&["agents", "setup", "--tools", "codex"]);
    run(&["agents", "enforced", "add-codex", "server", "example"]);
    assert!(is_link_to(
        &home.p("elsewhere/config.toml"),
        &home.p("dotfiles/config.toml")
    ));
    assert!(home
        .read("dotfiles/config.toml")
        .contains("'literal \\ value' }\nenabled = false\n"));
    let mode = std::fs::metadata(home.p("dotfiles/config.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "les droits du fichier sont gardés");
    assert_eq!(files_under(&home.p("dotfiles")), ["config.toml"]);
    assert!(
        !home.p(CODEX_FILE).exists(),
        "~/.codex n'est pas le dossier de Codex ici"
    );
    run(&["agents", "enforced", "remove-codex", "server", "example"]);
    assert_eq!(home.read("dotfiles/config.toml"), CODEX_CONFIG);
}

#[test]
fn un_reglage_de_codex_vide_mal_nomme_ou_en_double_est_refuse() {
    let home = Home::new("codex-invalid");
    // Avant `setup` : le dossier n'existe pas, rien n'est créé.
    let (code, refused) = enforced_json(&home, &["add-codex", "server", "example"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_set_up")));
    assert!(!home.p(".McpHub").exists());

    home.write(CODEX_FILE, CODEX_CONFIG);
    home.run(&["agents", "setup", "--tools", "codex"]);
    home.run(&["agents", "enforced", "add-codex", "server", "example"]);
    let posed = home.read(CODEX_FILE);
    for (args, said) in [
        (vec!["server", "example"], "already in the list"),
        (vec!["server", "   "], "cannot be empty"),
        (vec!["server", "a\tb"], "nor hold a tab"),
        (vec!["tool", "example", ""], "A tool name cannot be empty"),
        (vec!["tool", "example"], "Name what Codex must not use"),
        (vec!["server"], "Name what Codex must not use"),
        (
            vec!["feature", "web_search"],
            "Name what Codex must not use",
        ),
        (
            vec!["plugin", "example-plugin"],
            "plugin-name@marketplace-name",
        ),
        (
            vec!["plugin", "@example-market"],
            "plugin-name@marketplace-name",
        ),
    ] {
        let mut all = vec!["add-codex"];
        all.extend(args.iter().copied());
        let (code, refused) = enforced_json(&home, &all);
        assert_eq!(code, 1, "{}", refused);
        assert_eq!(refused["code"], "invalid", "{}", refused);
        assert!(
            refused["error"].as_str().unwrap().contains(said),
            "{}",
            refused
        );
        let mut plain = vec!["agents", "enforced", "add-codex"];
        plain.extend(args.iter().copied());
        let (code, _, err) = home.run_env(&plain, &[]);
        assert_eq!(code, 2);
        assert!(err.contains(said), "{}", err);
    }
    let (code, refused) = enforced_json(&home, &["remove-codex", "server", "unknown"]);
    assert_eq!((code, refused["code"].as_str()), (1, Some("not_found")));
    assert_eq!(home.read(CODEX_FILE), posed);
    assert_eq!(codex_states(&home).len(), 1);
    let out = home.stdout(&["agents", "enforced"]);
    assert!(
        out.contains("Codex, disabled in ~/.codex/config.toml"),
        "{}",
        out
    );
    assert!(out.contains("applied  server \"example\""), "{}", out);
    // Un réglage écrit à la main dans le fichier source sans être acceptable : écarté, dit,
    // et il peut en être retiré.
    home.write(
        ENFORCED,
        "{\"codex\": {\"disabled_servers\": [\"example\"], \"disabled_plugins\": [\"no-market\"]}}\n",
    );
    home.add_skill("fresh");
    let (_, out, _) = home.run_env(&["agents", "sync", "--json"], &[]);
    assert!(out.contains("plugin-name@marketplace-name"), "{}", out);
    assert_eq!(home.read(CODEX_FILE), posed);
    assert_eq!(codex_states(&home)[1].1, "error");
    let (code, _) = enforced_json(&home, &["remove-codex", "plugin", "no-market"]);
    assert_eq!(code, 0);
    assert_eq!(codex_states(&home).len(), 1);
}

#[test]
fn a_l_ancien_emplacement_rien_n_est_impose_a_codex() {
    let home = legacy_install("codex-legacy");
    home.run(&["agents", "setup"]);
    home.write(CODEX_FILE, CODEX_CONFIG);
    home.write(
        &format!("{}/enforced.json", OLD),
        "{\"codex\": {\"disabled_servers\": [\"example\"]}}\n",
    );
    let (code, out, err) = home.run_env(&["agents", "sync", "--json"], &[]);
    assert_eq!(code, 0, "{}{}", out, err);
    assert!(out.contains("McpHub agents move"), "{}", out);
    assert_eq!(home.read(CODEX_FILE), CODEX_CONFIG);
    let manifest = home.read(&format!("{}/.manifest.json", OLD));
    assert!(
        !manifest.contains("codex_setting"),
        "MemoryPilot relit ce manifeste"
    );
    let (_, listed) = enforced_json(&home, &["list"]);
    assert_eq!(listed["available"], false, "{}", listed);
    assert_eq!(listed["clients"][1]["settings"][0]["state"], "missing");
    assert!(
        listed["clients"][1]["settings"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("McpHub agents move"),
        "{}",
        listed
    );
}

/// Un skill d'essai : son nom, la suite de son front matter et son corps.
fn cost_skill(dir: &Path, name: &str, front_matter: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {}\n{}---\n{}", name, front_matter, body),
    )
    .unwrap();
}

#[test]
fn le_cout_au_demarrage_se_lit_en_texte_et_en_json() {
    let home = Home::new("cost");
    let agents = home.p("agents");
    let skills = agents.join("skills");
    cost_skill(
        &skills.join("short"),
        "short",
        "description: Ships a release.\n",
        "Tag it.\n",
    );
    cost_skill(
        &skills.join("exact"),
        "exact",
        &format!("description: {}\n", "e".repeat(1536)),
        "",
    );
    cost_skill(
        &skills.join("longer"),
        "longer",
        &format!("description: {}\n", "l".repeat(1600)),
        "Body.\n",
    );
    cost_skill(&skills.join("bare"), "bare", "", "\n# Notes\nMore.\n");
    cost_skill(
        &skills.join("when"),
        "when",
        "description: Reviews a diff.\nwhen_to_use: When a pull request is open.\n",
        "",
    );
    cost_skill(
        &skills.join("accents"),
        "accents",
        &format!("description: {}\n", "é".repeat(10)),
        "",
    );
    cost_skill(
        &agents.join("plugins/kit/skills/short"),
        "short",
        "description: Audits a page.\n",
        "",
    );
    std::fs::create_dir_all(agents.join("rules")).unwrap();
    std::fs::write(agents.join("rules/AGENTS.md"), "Réponds en français.\n").unwrap();
    // Un skill d'un autre outil, sous le HOME, et un chemin hors du HOME que rien ne lit.
    cost_skill(
        &home.p(".claude/skills/other"),
        "other",
        "description: Installed by another tool.\n",
        "",
    );
    // Un skill que seul Cursor a : compté, mais pas dans la liste de Claude Code.
    cost_skill(
        &home.p(".cursor/skills/cursor-only"),
        "cursor-only",
        "description: Lives in Cursor.\n",
        "",
    );
    let outside = home.0.with_extension("outside");
    cost_skill(
        &outside,
        "outside",
        "description: Not under the home folder.\n",
        "",
    );
    std::fs::write(
        agents.join("catalog.json"),
        serde_json::json!({"items": [
            {"type": "skill", "name": "other", "origin": "external",
                "path": home.p(".claude/skills/other")},
            {"type": "skill", "name": "cursor-only", "origin": "external",
                "path": home.p(".cursor/skills/cursor-only"),
                "targets": {"claude_code": false, "cursor": true}},
            {"type": "skill", "name": "outside", "origin": "external", "path": outside},
            {"type": "skill", "name": "climbing", "origin": "external",
                "path": home.p(".claude/skills/other/../other")},
        ]})
        .to_string(),
    )
    .unwrap();

    let vars: [(&str, &Path); 1] = [("MCPHUB_AGENTS_DIR", &agents)];
    let (code, out, err) = home.run_env(&["agents", "cost", "--json"], &vars);
    assert_eq!(code, 0, "{}{}", out, err);
    let cost: Value = serde_json::from_str(&out).expect(&out);
    assert_eq!(cost["estimated"], true);
    assert!(cost["method"].as_str().unwrap().contains("estimates"));
    assert!(cost["real_cost"].as_str().unwrap().contains("/context"));

    // Les règles : 21 caractères, 23 octets (deux « ç » et « é »), 6 jetons estimés.
    assert_eq!(cost["rules"]["exists"], true);
    assert_eq!(cost["rules"]["chars"], 21);
    assert_eq!(cost["rules"]["bytes"], 23);
    assert_eq!(cost["rules"]["tokens_estimated"], 6);
    assert_eq!(cost["rules"]["codex_limit_bytes"], 32 * 1024);
    assert_eq!(cost["rules"]["over_codex_limit"], false);
    assert_eq!(
        cost["rules"]["loaded"],
        "in full at the start of every conversation"
    );

    // Les skills, du plus cher au démarrage au moins cher.
    let items = cost["skills"]["items"].as_array().unwrap();
    let names: Vec<&str> = items
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "longer",
            "exact",
            "when",
            "other",
            "accents",
            "cursor-only",
            "kit:short",
            "short",
            "bare"
        ]
    );
    let item = |name: &str| items.iter().find(|item| item["name"] == name).unwrap();
    assert_eq!(item("short")["startup_chars"], 5 + 16);
    assert_eq!(item("short")["startup_tokens_estimated"], 6);
    assert_eq!(item("short")["body_chars"], 8);
    assert_eq!(item("exact")["truncated_chars"], 0);
    assert_eq!(item("exact")["claude_code_chars"], 5 + 1536);
    assert_eq!(item("longer")["truncated_chars"], 64);
    assert_eq!(item("longer")["startup_chars"], 6 + 1600);
    assert_eq!(item("longer")["claude_code_chars"], 6 + 1536);
    assert_eq!(item("bare")["description_source"], "first_line");
    assert_eq!(item("bare")["description_chars"], 7);
    assert_eq!(item("when")["when_to_use_chars"], 28);
    assert_eq!(item("when")["description_chars"], 15 + 1 + 28);
    assert_eq!(item("accents")["startup_chars"], 7 + 10);
    assert_eq!(item("accents")["startup_tokens_estimated"], 7, "27 octets");
    assert_eq!(item("other")["origin"], "external");
    assert_eq!(item("other")["listed_in_claude_code"], true);
    assert_eq!(item("cursor-only")["listed_in_claude_code"], false);
    assert_eq!(item("cursor-only")["claude_code_chars"], 0);
    assert_eq!(item("kit:short")["origin"], "plugin:kit");

    // Les totaux sont la somme des lignes ; les jetons, ceux de la somme des octets.
    let sum = |key: &str| -> u64 { items.iter().map(|item| item[key].as_u64().unwrap()).sum() };
    assert_eq!(cost["skills"]["count"], 9);
    assert_eq!(cost["skills"]["startup_chars"], sum("startup_chars"));
    assert_eq!(cost["skills"]["startup_chars"], 3325);
    assert_eq!(
        cost["skills"]["startup_tokens_estimated"], 834,
        "3 335 octets"
    );
    assert_eq!(cost["skills"]["truncated_chars"], 64);
    assert_eq!(cost["skills"]["body_chars"], sum("body_chars"));
    assert_eq!(cost["startup_tokens_estimated"], 840, "3 335 + 23 octets");
    let origins: Vec<(&str, u64)> = cost["skills"]["by_origin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|origin| {
            (
                origin["origin"].as_str().unwrap(),
                origin["count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(origins, [("perso", 6), ("external", 2), ("plugin", 1)]);

    // Les budgets documentés, et rien d'inventé pour les autres outils.
    let budgets = cost["budgets"].as_array().unwrap();
    assert_eq!(budgets[0]["tool"], "claude_code");
    assert_eq!(budgets[0]["percent_of_context"], 1);
    assert_eq!(
        budgets[0]["listing_chars"],
        3325 - 27 - 64,
        "descriptions coupées, sans le skill que seul Cursor a"
    );
    assert_eq!(
        budgets[0]["windows"][0],
        serde_json::json!({"context_tokens": 200_000, "budget_tokens": 2000,
            "used_percent": 40, "over": false})
    );
    assert_eq!(budgets[1]["tool"], "codex");
    assert_eq!(budgets[1]["windows"][0]["budget_tokens"], 4000);
    assert_eq!(budgets[1]["unknown_window_budget_chars"], 8000);
    assert_eq!(budgets[1]["over_unknown_window_budget"], false);
    assert_eq!(
        budgets[2],
        serde_json::json!({"tool": "other", "name": "Other tools", "documented": false,
            "note": "no documented budget"})
    );

    let found: Vec<(&str, String)> = cost["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| {
            (
                finding["kind"].as_str().unwrap(),
                finding["skills"].to_string(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("truncated", r#"["longer"]"#.to_string()),
            ("long_description", r#"["exact"]"#.to_string()),
            ("no_description", r#"["bare"]"#.to_string()),
            ("duplicate_name", r#"["kit:short","short"]"#.to_string()),
        ]
    );

    let (code, text, err) = home.run_env(&["agents", "cost"], &vars);
    assert_eq!(code, 0, "{}{}", text, err);
    for said in [
        "Token figures are estimates, never measurements",
        "run /context in Claude Code",
        "Rules (rules/AGENTS.md), loaded in full at the start of every conversation",
        "21 characters, about 6 tokens (estimated)",
        "Skills: 9, name and description loaded at the start of every conversation",
        "3,325 characters, about 834 tokens (estimated)",
        "Claude Code: about 811 tokens (estimated), budget 1% of the context window",
        "200,000 token window: budget 2,000 tokens, 40% used",
        "Other tools: no documented budget",
        "Findings: 4",
        "longer: Claude Code cuts the last 64 characters of its description",
    ] {
        assert!(text.contains(said), "{:?} absent de :\n{}", said, text);
    }
    let rows: Vec<&str> = text
        .lines()
        .skip_while(|line| !line.contains("NAME"))
        .skip(1)
        .map(|line| line.split_whitespace().last().unwrap())
        .collect();
    assert_eq!(rows, names, "même ordre que le JSON, coût décroissant");
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn le_cout_d_un_dossier_vide_ne_compte_rien() {
    let home = Home::new("cost-empty");
    let agents = home.p("agents");
    let vars: [(&str, &Path); 1] = [("MCPHUB_AGENTS_DIR", &agents)];
    let (code, out, err) = home.run_env(&["agents", "cost", "--json"], &vars);
    assert_eq!(code, 0, "{}{}", out, err);
    let cost: Value = serde_json::from_str(&out).expect(&out);
    assert_eq!(cost["skills"]["count"], 0);
    assert_eq!(cost["rules"]["exists"], false);
    assert_eq!(cost["startup_tokens_estimated"], 0);
    assert_eq!(cost["findings"], serde_json::json!([]));
    let (_, text, _) = home.run_env(&["agents", "cost"], &vars);
    assert!(text.contains("Rules: no rules/AGENTS.md"), "{}", text);
    assert!(text.contains("Findings: none"), "{}", text);
    assert!(!home.p("agents").exists(), "la lecture ne crée rien");
}

#[test]
fn sync_discovers_versioned_cli_without_shell_startup() {
    let home = Home::new("nvm-cli");
    home.mkdirs(&[".claude", ".nvm/versions/node/v27.1.4/bin"]);
    home.run(&["agents", "setup", "--tools", "claude"]);
    home.write(
        ".McpHub/agents/plugins/kit/.claude-plugin/plugin.json",
        r#"{"name":"kit"}"#,
    );
    fake_claude(&home);
    std::fs::rename(
        home.p("bin/claude"),
        home.p(".nvm/versions/node/v27.1.4/bin/claude"),
    )
    .unwrap();
    home.write(".zshrc", "touch \"$HOME/profile-executed\"");
    home.run(&["agents", "sync"]);
    assert!(!home.p("profile-executed").exists());
    assert_eq!(
        claude_calls(&home).last().unwrap(),
        "plugin install kit@McpHub --scope user"
    );
    let health: serde_json::Value =
        serde_json::from_str(&home.read(".McpHub/agents-state/state/agent-health.json")).unwrap();
    assert!(health["last_success"].is_number());
}
