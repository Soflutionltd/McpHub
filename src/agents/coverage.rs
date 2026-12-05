//! Ce que chaque outil lit vraiment de ce que McpHub écrit chez lui.
//!
//! McpHub sait ce qu'il a écrit (le manifeste), jamais ce que l'outil a chargé. L'état rendu
//! ici dit donc seulement si l'emplacement écrit est celui que la documentation officielle de
//! l'outil dit lire, par type de contenu (règles, skills, plugins). Chaque état « lecture non
//! garantie » ou « non pris en charge » porte sa source, relue le 2026-12-02.
//!
//! `sync.rs` croise ces lectures avec le manifeste (`tools_state`).

/// L'état d'un type de contenu chez un outil branché.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Écrit à un emplacement que la documentation de l'outil dit lire.
    Documented,
    /// Écrit, mais la documentation ne garantit pas que l'outil le lise.
    Unconfirmed,
    /// McpHub ne livre pas ce contenu à cet outil.
    Unsupported,
    /// Il y a quelque chose à livrer et McpHub ne l'a pas écrit (nom pris, fichier modifié à
    /// la main, erreur).
    NotWritten,
    /// Rien à livrer pour l'instant.
    Empty,
}

impl State {
    pub fn id(self) -> &'static str {
        match self {
            State::Documented => "documented",
            State::Unconfirmed => "unconfirmed",
            State::Unsupported => "unsupported",
            State::NotWritten => "not_written",
            State::Empty => "empty",
        }
    }

    /// Le libellé de la ligne de commande. Jamais « vérifié » : rien n'est observé chez l'outil.
    pub fn label(self) -> &'static str {
        match self {
            State::Documented => "written where the tool documents reading it",
            State::Unconfirmed => "written, not guaranteed to be read",
            State::Unsupported => "not supported",
            State::NotWritten => "not written",
            State::Empty => "nothing to deliver yet",
        }
    }

    /// Une réserve : l'utilisateur a quelque chose à savoir ou à faire.
    pub fn is_caveat(self) -> bool {
        matches!(
            self,
            State::Unconfirmed | State::Unsupported | State::NotWritten
        )
    }

    /// Une réserve qui demande un geste : le contenu a été voulu et n'arrive peut-être pas.
    pub fn needs_attention(self) -> bool {
        matches!(self, State::Unconfirmed | State::NotWritten)
    }
}

/// Un type de contenu chez un outil : son état, où il est écrit, la raison d'une réserve et
/// ce que l'utilisateur peut faire, avec la page de documentation qui le fonde.
#[derive(Debug, Clone, PartialEq)]
pub struct Content {
    /// `rules`, `skills`, `plugins` ou `enforced`.
    pub kind: &'static str,
    pub state: State,
    pub location: Option<String>,
    pub detail: Option<String>,
    pub action: Option<String>,
    pub source: Option<&'static str>,
}

impl Content {
    /// Une réserve à montrer d'emblée : le contenu voulu n'arrive peut-être pas (un plugin non
    /// pris en charge ailleurs que chez Claude Code et Cursor reste, lui, un détail).
    pub fn needs_attention(&self) -> bool {
        self.state.needs_attention()
    }
}

/// Ce que la documentation d'un outil dit d'un emplacement.
pub struct Reading {
    pub state: State,
    pub detail: Option<String>,
    pub action: Option<&'static str>,
    pub source: &'static str,
}

fn documented(source: &'static str) -> Reading {
    Reading {
        state: State::Documented,
        detail: None,
        action: None,
        source,
    }
}

fn noted(source: &'static str, detail: &str) -> Reading {
    Reading {
        detail: Some(detail.to_string()),
        ..documented(source)
    }
}

fn unconfirmed(source: &'static str, detail: &str, action: &'static str) -> Reading {
    Reading {
        state: State::Unconfirmed,
        detail: Some(detail.to_string()),
        action: Some(action),
        source,
    }
}

/// Une session ouverte garde les règles chargées à son démarrage. Vérifié pour Claude Code
/// (« loaded at launch », code.claude.com/docs/en/memory) et Codex (« builds an instruction
/// chain when it starts (once per run) », developers.openai.com/codex/guides/agents-md). Les
/// deux disent en revanche détecter seuls un skill ajouté ou modifié
/// (code.claude.com/docs/en/skills « Live change detection », developers.openai.com/codex/skills
/// « Codex detects skill changes automatically ») : le redémarrage n'est donc affirmé que
/// pour les règles.
pub const SESSION_NOTE: &str = "A session that is already open keeps the rules it loaded when it started: restart it to pick up a change. Claude Code and Codex say they notice new or edited skills on their own; in the other tools, restart to be sure.";

/// Une application qui ne lit aucun dossier de skills (l'application Claude) n'est pas un
/// outil branché : rien n'est écrit chez elle. McpHub sert ses skills à son agent, qui doit
/// les demander ; ils ne se déclenchent pas seuls comme ceux d'un outil branché.
pub const ON_DEMAND_NOTE: &str = "An app that reads no skills folder, like the Claude desktop app, is not a connected tool: McpHub writes nothing there. Its agent reads your skills through McpHub instead (mcphub_call, server \"mcphub\", tools skills_list and skill_read), and McpHub tells it so when a conversation starts. There, a skill is used only when the agent asks for it: it does not load by itself as it does in a connected tool.";

/// Le fichier d'instructions de Codex au-delà duquel la lecture s'arrête, par défaut.
/// Source : developers.openai.com/codex/guides/agents-md, « stops adding files once the
/// combined size reaches the limit defined by `project_doc_max_bytes` (32 KiB by default) ».
pub const CODEX_MAX_BYTES: u64 = 32 * 1024;

pub const CODEX_RULES_SOURCE: &str = "https://developers.openai.com/codex/guides/agents-md";

/// Sous Windows, McpHub livre un dossier (un skill, un plugin de Cursor) par une jonction et
/// non par un lien symbolique, et les règles de Cline et de Roo Code par une copie générée :
/// voir `link.rs`. L'état d'un outil le dit, avec ce qu'une jonction exige.
pub const JUNCTIONS: bool = cfg!(windows);

/// Ce qu'une jonction change à la lecture d'un dossier lié. Les pages citées ici parlent de
/// liens symboliques ; aucune ne parle de jonction.
const JUNCTION_NOTE: &str = "On Windows each link is a folder junction, not a symbolic link: it needs a local NTFS disk (no network share), and the documentation McpHub relies on does not mention junctions.";

fn with_junctions(mut reading: Reading, junctions: bool) -> Reading {
    if junctions {
        reading.detail = Some(match reading.detail {
            Some(detail) => format!("{} {}", detail, JUNCTION_NOTE),
            None => JUNCTION_NOTE.to_string(),
        });
    }
    reading
}

/// Les règles : l'emplacement où `desired` les écrit est-il lu par l'outil ?
/// `with_claude` : Claude Code est branché lui aussi.
pub fn rules(tool: &str, with_claude: bool) -> Reading {
    rules_on(tool, with_claude, JUNCTIONS)
}

/// `copied` : les règles de Cline et de Roo Code sont une copie générée, pas un lien.
fn rules_on(tool: &str, with_claude: bool, copied: bool) -> Reading {
    const COPY: &str = "Written as a generated copy in this tool's global rules folder, because McpHub cannot link a file on Windows. The copy follows your rules file at each sync: edit that file, not the copy.";
    match tool {
        "cline" if copied => noted("https://docs.cline.bot/customization/cline-rules", COPY),
        "roo" if copied => noted(
            "https://docs.roocode.com/features/custom-instructions",
            COPY,
        ),
        // « CLAUDE.md files can import additional files using @path/to/import syntax. Both
        // relative and absolute paths are allowed. » La même page décrit une boîte
        // d'approbation des imports externes, par projet.
        "claude" => noted(
            "https://code.claude.com/docs/en/memory",
            "Imported by a line in CLAUDE.md. If Claude Code asks to approve external imports in a project, accept: declining turns the import off there.",
        ),
        // Les règles personnelles de l'éditeur vivent dans ses réglages (« User Rules are
        // global preferences defined in Customize → Rules »), sans fichier. `~/.cursor/rules`
        // n'est documenté que pour un agent auto-hébergé (« A self-hosted worker also loads
        // the .mdc rule files in its own ~/.cursor/rules/. To set rules for every project in
        // the editor, use User Rules. »).
        "cursor" => unconfirmed(
            "https://cursor.com/docs/rules",
            "Cursor documents ~/.cursor/rules for self-hosted workers only. In the editor, personal rules live in its own settings, not in a file.",
            "Paste your rules in Cursor: Customize → Rules → User Rules.",
        ),
        "codex" => documented(CODEX_RULES_SOURCE),
        // GEMINI.md du dossier `~/.gemini` : contexte global. Le processeur d'imports traite
        // tout mot qui commence par `@` hors d'un passage de code comme un import
        // (`findImports` dans memoryImportProcessor.ts) et le remplace par un commentaire
        // d'échec quand il ne mène nulle part.
        "gemini" => noted(
            "https://geminicli.com/docs/cli/gemini-md",
            "Gemini CLI treats a word that starts with @ outside code as a file import: keep such words between backticks in your rules.",
        ),
        // `~/.copilot/copilot-instructions.md` : Copilot CLI (docs.github.com, « User-level
        // instructions that apply across repositories ») et le moteur « Copilot » de VS Code.
        // Le chat « Local » de VS Code lit, lui, « Instructions in the VS Code user profile,
        // created through the Agent Customizations editor ».
        "copilot" => unconfirmed(
            "https://code.visualstudio.com/docs/agents/reference/custom-instructions-reference",
            "~/.copilot/copilot-instructions.md is read by Copilot CLI and by the Copilot harness. The Local chat of VS Code reads user instructions from the VS Code profile instead.",
            "For the Local chat, add your rules as user instructions in VS Code (Agent Customizations editor).",
        ),
        // « You can also create rules that apply to every project by placing an AGENTS.md
        // file in your user config directory: ~/.config/devin/AGENTS.md ». La même page :
        // « If you use Claude Code, Devin CLI also reads ~/.claude/CLAUDE.md as a global
        // rule », sans dire si la ligne d'import que McpHub y pose est suivie. L'ancien agent
        // Cascade garde son propre global_rules.md, que McpHub n'écrit pas.
        "windsurf" => noted(
            "https://docs.devin.ai/cli/extensibility/rules",
            if with_claude {
                "Read by Devin (CLI and Desktop). Devin also reads ~/.claude/CLAUDE.md, where McpHub imports the same rules for Claude Code: its documentation does not say whether it follows that import, so the rules may reach Devin twice. The legacy Cascade agent keeps its own global_rules.md, which McpHub does not write."
            } else {
                "Read by Devin (CLI and Desktop). The legacy Cascade agent keeps its own global_rules.md, which McpHub does not write."
            },
        ),
        // « Use the instructions array to add files, glob patterns, or HTTP(S) URLs ».
        "opencode" => documented("https://opencode.ai/docs/rules"),
        // Dossier des règles globales : `~/Documents/Cline/Rules`. La page ne dit pas si un
        // lien symbolique posé dans ce dossier est suivi.
        "cline" => noted(
            "https://docs.cline.bot/customization/cline-rules",
            "Linked into Cline's global rules folder. Its documentation names the folder, not whether a symbolic link in it is followed: the file should show in Cline's Rules panel.",
        ),
        // `~/.roo/rules/`, « Symbolic Links: Fully supported for both files and directories ».
        "roo" => documented("https://docs.roocode.com/features/custom-instructions"),
        _ => documented(""),
    }
}

/// Les skills. `through_claude` : l'outil ne reçoit aucun lien dans `~/.agents/skills` et lit
/// ceux de `~/.claude/skills` (Cursor quand Claude Code est branché).
pub fn skills(tool: &str, through_claude: bool) -> Reading {
    with_junctions(skills_linked(tool, through_claude), JUNCTIONS)
}

fn skills_linked(tool: &str, through_claude: bool) -> Reading {
    // La documentation de ces outils nomme le dossier sans dire qu'un dossier lié y est suivi.
    const LINKS: &str = "Each skill is a link to its folder. This tool's documentation names the location, not whether it follows symbolic links.";
    match tool {
        // « a <skill-name> entry in the [...] personal [...] location can be a symlink to a
        // directory elsewhere on disk ».
        "claude" => documented("https://code.claude.com/docs/en/skills"),
        // « For compatibility, [Cursor] also loads skills from Claude and Codex directories:
        // .claude/skills/, .codex/skills/, ~/.claude/skills/ ».
        "cursor" if through_claude => noted(
            "https://cursor.com/docs/skills",
            "Cursor reads the links of ~/.claude/skills (its Claude Code compatibility), so McpHub does not link them a second time in ~/.agents/skills.",
        ),
        "cursor" => noted("https://cursor.com/docs/skills", LINKS),
        // « Codex supports symlinked skill folders ».
        "codex" => documented("https://developers.openai.com/codex/skills"),
        "gemini" => noted("https://geminicli.com/docs/cli/skills", LINKS),
        // « For personal skills, shared across projects, create a ~/.copilot/skills or
        // ~/.agents/skills directory » ; les sessions Local de VS Code lisent aussi
        // `~/.agents/skills`.
        "copilot" => noted(
            "https://code.visualstudio.com/docs/agents/reference/agent-skills-reference",
            LINKS,
        ),
        "windsurf" => noted(
            "https://docs.devin.ai/cli/extensibility/skills/overview",
            LINKS,
        ),
        "opencode" => noted("https://opencode.ai/docs/skills", LINKS),
        // « Globally, it also reads ~/.agents/AGENTS.md and skills in ~/.agents/skills/. »
        "cline" => noted("https://docs.cline.bot/getting-started/config", LINKS),
        // « Skills support symbolic links for sharing skill libraries across projects ».
        "roo" => documented("https://docs.roocode.com/features/skills"),
        _ => documented(""),
    }
}

/// L'outil du manifeste derrière un client MCP, d'après le `clientInfo.name` qu'il envoie à
/// l'initialisation, ou rien : l'application Claude (`claude-ai`) et tout client inconnu ne
/// sont pas des outils que McpHub branche. Relevés : `claude-code` (Claude Code) et `cursor`
/// dans les appels reçus par McpHub ; `cursor-vscode` (Cursor) et `claude-ai` dans l'index
/// communautaire mcp-client-capabilities, relu le 2026-12-02. Les autres outils sont reconnus
/// au mot qui les distingue, sans relevé : un client non reconnu reçoit seulement l'annonce
/// des skills en trop.
pub fn tool_of_client(client: &str) -> Option<&'static str> {
    let name = client.trim().to_ascii_lowercase();
    [
        ("claude-code", "claude"),
        ("cursor", "cursor"),
        ("codex", "codex"),
        ("gemini", "gemini"),
        ("visual studio code", "copilot"),
        ("vscode", "copilot"),
        ("copilot", "copilot"),
        ("windsurf", "windsurf"),
        ("devin", "windsurf"),
        ("opencode", "opencode"),
        ("cline", "cline"),
        ("roo", "roo"),
    ]
    .into_iter()
    .find(|(word, _)| name.contains(word))
    .map(|(_, tool)| tool)
}

/// Les plugins, tels que `desired` les livre : installés dans Claude Code, liés ou importés
/// dans Cursor, rien ailleurs (seulement leurs skills, voir `desired`).
pub fn plugins(tool: &str, with_claude: bool) -> Reading {
    // Seul le plugin lié dans `~/.cursor/plugins/local` passe par un lien de dossier.
    let linked = tool == "cursor" && !with_claude;
    with_junctions(plugins_delivered(tool, with_claude), linked && JUNCTIONS)
}

fn plugins_delivered(tool: &str, with_claude: bool) -> Reading {
    match tool {
        "claude" => noted(
            "https://code.claude.com/docs/en/plugins",
            "Installed with claude plugin install, from the local marketplace McpHub generates.",
        ),
        // Le réglage « Include Third-Party Plugins, Skills, and Other Configs » (actif par
        // défaut) est décrit pour les hooks de Claude Code ; la page des plugins de Cursor ne
        // décrit pas l'import des plugins de Claude Code.
        "cursor" if with_claude => unconfirmed(
            "https://cursor.com/docs/plugins",
            "McpHub relies on Cursor importing the plugins installed in Claude Code (setting Include Third-Party Plugins, Skills, and Other Configs, on by default). Cursor's plugin documentation does not describe that import.",
            "Check the plugin under Customize in Cursor, and keep the third-party imports setting on.",
        ),
        // « Symlinks in ~/.cursor/plugins/local load only when the target resolves to a
        // directory inside that folder. [Cursor] skips a symlink that points to a plugin
        // repository elsewhere on disk. » Les liens de McpHub pointent dans le dossier des
        // agents, donc hors de ce dossier.
        "cursor" => unconfirmed(
            "https://cursor.com/docs/plugins",
            "McpHub links each plugin into ~/.cursor/plugins/local, and the link points to your agents folder. Cursor's documentation says it skips a link whose target is outside ~/.cursor/plugins/local.",
            "Copy the plugin's cursor folder into ~/.cursor/plugins/local yourself, or connect Claude Code as well.",
        ),
        _ => Reading {
            state: State::Unsupported,
            detail: Some(
                "McpHub delivers plugins to Claude Code and Cursor only. Here, the skills of each plugin are linked as skills; the rest of the plugin is not delivered."
                    .to_string(),
            ),
            action: None,
            source: "",
        },
    }
}

/// Les sous-agents (`subagents/*.md`), générés dans `~/.claude/agents/` et `~/.cursor/agents/`.
/// Relu le 2026-12-05 : Claude Code surveille `~/.claude/agents/` en direct
/// (code.claude.com/docs/en/sub-agents), Cursor lit `~/.cursor/agents/` (cursor.com/docs/subagents)
/// avec priorité sur `~/.claude/agents/` en cas de même nom.
pub fn subagents(tool: &str) -> Reading {
    match tool {
        "claude" => noted(
            "https://code.claude.com/docs/en/sub-agents",
            "Generated in ~/.claude/agents/ with Claude-compatible frontmatter (Cursor-only models omitted, readonly mapped to disallowedTools). Claude Code detects changes within seconds.",
        ),
        "cursor" => noted(
            "https://cursor.com/docs/subagents",
            "Generated in ~/.cursor/agents/, which takes precedence over ~/.claude/agents/ in Cursor.",
        ),
        _ => Reading {
            state: State::Unsupported,
            detail: Some(
                "McpHub delivers subagents to Claude Code and Cursor only.".to_string(),
            ),
            action: None,
            source: "",
        },
    }
}

/// « Project skills » (`profiles.rs`) : ne lister que le nom des skills qui ne servent pas
/// dans un projet. Natif et documenté chez Claude Code (`skillOverrides`, valeur
/// `"name-only"`, « Override skill visibility from settings »). Relu le 2026-12-02 : Codex
/// sait seulement couper un skill entier, pour tout l'utilisateur (`[[skills.config]]` avec
/// `enabled = false` dans `~/.codex/config.toml`, developers.openai.com/codex/skills), et
/// Cursor borne un skill à des fichiers par le champ `paths` de son propre `SKILL.md`
/// (cursor.com/docs/skills), sans réglage par projet. Aucun des deux ne garde le nom sans la
/// description : McpHub n'y écrit rien.
pub fn project_skills(tool: &str) -> Reading {
    match tool {
        "claude" => noted(
            "https://code.claude.com/docs/en/skills",
            "Native and documented: McpHub writes skillOverrides entries with the value \"name-only\" in the project's .claude/settings.local.json. The skill stays listed by name and can still be used. Plugin skills are not affected by skillOverrides.",
        ),
        _ => Reading {
            state: State::Unsupported,
            detail: Some(
                "No documented setting keeps a skill listed by name without its description, per project. McpHub writes nothing here: every skill stays fully listed."
                    .to_string(),
            ),
            action: None,
            source: "",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOOLS: [&str; 9] = [
        "claude", "cursor", "codex", "gemini", "copilot", "windsurf", "opencode", "cline", "roo",
    ];

    #[test]
    fn un_client_mcp_est_rattache_a_son_outil_ou_a_aucun() {
        for (client, tool) in [
            ("claude-code", Some("claude")),
            ("cursor-vscode", Some("cursor")),
            ("Cursor", Some("cursor")),
            ("Visual Studio Code", Some("copilot")),
            ("codex-mcp-client", Some("codex")),
            ("Roo Code", Some("roo")),
            ("claude-ai", None),
            ("mcphub-client", None),
            ("", None),
        ] {
            assert_eq!(tool_of_client(client), tool, "{}", client);
        }
        // Chaque outil rattaché est un outil que McpHub sait brancher.
        for client in ["gemini-cli", "windsurf", "devin", "opencode", "cline"] {
            assert!(
                TOOLS.contains(&tool_of_client(client).unwrap()),
                "{}",
                client
            );
        }
    }

    #[test]
    fn chaque_reserve_porte_sa_raison_et_sa_source() {
        for tool in TOOLS {
            for with_claude in [false, true] {
                for reading in [
                    rules(tool, with_claude),
                    skills(tool, with_claude),
                    plugins(tool, with_claude),
                ] {
                    if reading.state == State::Unconfirmed {
                        assert!(reading.source.starts_with("https://"), "{}", tool);
                        assert!(reading.detail.is_some() && reading.action.is_some());
                    }
                    if reading.state == State::Documented {
                        assert!(reading.source.starts_with("https://"), "{}", tool);
                    }
                    if reading.state.is_caveat() {
                        assert!(reading.detail.is_some(), "{}", tool);
                    }
                }
            }
        }
    }

    #[test]
    fn sous_windows_l_etat_dit_la_jonction_et_ce_qu_elle_exige() {
        for tool in TOOLS {
            let plain = skills_linked(tool, false);
            let linked = with_junctions(skills_linked(tool, false), true);
            // L'emplacement reste celui que l'outil documente : seul le détail change.
            assert_eq!(linked.state, plain.state, "{}", tool);
            assert_eq!(linked.source, plain.source, "{}", tool);
            let detail = linked.detail.unwrap();
            assert!(detail.ends_with(JUNCTION_NOTE), "{}", tool);
            assert!(detail.contains("local NTFS disk") && detail.contains("network share"));
            if let Some(before) = plain.detail {
                assert!(detail.starts_with(&before), "{}", tool);
            }
            let unchanged = with_junctions(skills_linked(tool, false), false);
            assert_eq!(unchanged.detail, skills_linked(tool, false).detail);
        }
        assert_eq!(JUNCTIONS, cfg!(windows));
        assert_eq!(skills("claude", false).detail.is_some(), JUNCTIONS);
        assert_eq!(
            plugins("cursor", false)
                .detail
                .unwrap()
                .ends_with(JUNCTION_NOTE),
            JUNCTIONS
        );
        // Un plugin importé de Claude Code, ou non livré, ne passe par aucun lien.
        assert!(!plugins("cursor", true).detail.unwrap().contains("junction"));
        assert!(!plugins("codex", false).detail.unwrap().contains("junction"));
    }

    #[test]
    fn sous_windows_les_regles_de_cline_et_de_roo_sont_une_copie() {
        for tool in ["cline", "roo"] {
            let copied = rules_on(tool, false, true);
            assert_eq!(copied.state, State::Documented, "{}", tool);
            assert!(copied.source.starts_with("https://"), "{}", tool);
            let detail = copied.detail.unwrap();
            assert!(detail.contains("generated copy") && detail.contains("at each sync"));
            assert!(!detail.contains("Linked"), "{}", tool);
        }
        assert!(rules_on("cline", false, false)
            .detail
            .unwrap()
            .starts_with("Linked into"));
        // Les autres outils reçoivent leurs règles sans lien : rien ne change pour eux.
        for tool in ["claude", "codex", "gemini", "opencode"] {
            assert_eq!(
                rules_on(tool, false, true).detail,
                rules_on(tool, false, false).detail,
                "{}",
                tool
            );
        }
    }

    #[test]
    fn aucun_libelle_ne_pretend_avoir_verifie() {
        for state in [
            State::Documented,
            State::Unconfirmed,
            State::Unsupported,
            State::NotWritten,
            State::Empty,
        ] {
            let label = state.label().to_lowercase();
            assert!(!label.contains("verified") && !label.contains("loaded"));
        }
    }

    #[test]
    fn les_regles_de_cursor_et_de_copilot_ne_sont_pas_garanties() {
        assert_eq!(rules("cursor", false).state, State::Unconfirmed);
        assert_eq!(rules("copilot", false).state, State::Unconfirmed);
        for tool in [
            "claude", "codex", "gemini", "windsurf", "opencode", "cline", "roo",
        ] {
            assert_eq!(rules(tool, false).state, State::Documented, "{}", tool);
        }
        // Devin lit aussi le CLAUDE.md de Claude Code : le doublon possible est dit.
        let alone = rules("windsurf", false).detail.unwrap();
        let both = rules("windsurf", true).detail.unwrap();
        assert!(!alone.contains("twice") && both.contains("twice"));
    }

    #[test]
    fn les_skills_par_projet_ne_sont_pris_en_charge_que_par_claude_code() {
        let claude = project_skills("claude");
        assert_eq!(claude.state, State::Documented);
        assert!(claude.source.starts_with("https://code.claude.com/"));
        assert!(claude.detail.unwrap().contains("name-only"));
        for tool in TOOLS.iter().filter(|tool| **tool != "claude") {
            let reading = project_skills(tool);
            assert_eq!(reading.state, State::Unsupported, "{}", tool);
            assert!(reading.detail.unwrap().contains("writes nothing"));
        }
    }

    #[test]
    fn les_plugins_de_cursor_ne_sont_jamais_garantis() {
        assert_eq!(plugins("claude", true).state, State::Documented);
        assert_eq!(plugins("cursor", true).state, State::Unconfirmed);
        assert_eq!(plugins("cursor", false).state, State::Unconfirmed);
        assert_eq!(plugins("codex", true).state, State::Unsupported);
    }
}
