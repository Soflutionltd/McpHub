//! Ce que les skills et les règles coûtent au début de chaque conversation.
//!
//! Chaque outil charge au démarrage le texte entier des règles et, pour chaque skill, son nom
//! et sa description ; le corps d'un skill n'est chargé que lorsqu'il sert. Ce module compte
//! ces textes en caractères et en jetons ESTIMÉS, les compare au budget que la documentation
//! de chaque outil annonce, et signale ce qui gonfle la liste. Il ne fait que lire.
//!
//! Les jetons sont une estimation, jamais une mesure : 4 octets UTF-8 par jeton, la règle du
//! reste de McpHub (`client/tokens.js`, les schémas du tableau de bord). Le glossaire de Claude
//! (https://platform.claude.com/docs/en/about-claude/glossary, lu le 2026-12-02) donne environ
//! 3,5 caractères anglais par jeton pour les anciens modèles et environ 30 % de jetons en plus à
//! partir d'Opus 4.7 : le compte réel est donc plutôt 15 à 50 % au-dessus. Le coût réel, après
//! le budget, se lit dans `/context` de Claude Code.
//!
//! Faits lus dans les documentations le 2026-12-02 :
//!
//! - Claude Code, https://code.claude.com/docs/en/skills : dans la liste, `description` et
//!   `when_to_use` réunis sont coupés à 1 536 caractères ; la liste a un budget de 1 % de la
//!   fenêtre de contexte (`skillListingBudgetFraction`) ; au-delà, les descriptions des skills
//!   les moins invoqués sont retirées, les noms restent ; sans `description`, c'est la
//!   première ligne non vide du corps ; avec `disable-model-invocation: true`, la description
//!   n'est pas dans le contexte. `/context` donne la taille après budget, `/doctor` une
//!   estimation et les plus gros contributeurs.
//! - Codex, https://learn.chatgpt.com/docs/build-skills : la liste initiale (nom, description
//!   et chemin de chaque skill) prend au plus 2 % de la fenêtre de contexte, ou 8 000
//!   caractères quand la fenêtre est inconnue ; Codex raccourcit d'abord les descriptions.
//! - Codex, https://developers.openai.com/codex/guides/agents-md : les instructions
//!   `AGENTS.md` cessent d'être ajoutées à 32 Kio cumulés (`project_doc_max_bytes`).
//! - Agent Skills, https://agentskills.io/specification : une description fait 1 024
//!   caractères au plus.
//!
//! Aucun autre outil ne documente de budget : rien n'est inventé pour eux.

use super::skills::{self, AgentSkill};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// La méthode, dite partout où un chiffre de jetons est montré.
pub const METHOD: &str = "Token figures are estimates, never measurements: 4 UTF-8 bytes per token. Claude's glossary gives about 3.5 English characters per token, and about 30% more tokens from Opus 4.7 on, so the real count is likely 15% to 50% higher.";
/// Où lire le coût réel.
pub const REAL_COST: &str = "For the real cost after the listing budget is applied, run /context in Claude Code; /doctor estimates the listing and names its biggest contributors.";

const CLAUDE_CODE_DOC: &str = "https://code.claude.com/docs/en/skills";
const CODEX_DOC: &str = "https://learn.chatgpt.com/docs/build-skills";
const CODEX_RULES_DOC: &str = "https://developers.openai.com/codex/guides/agents-md";

/// Claude Code coupe `description` et `when_to_use` réunis à cette longueur dans la liste.
pub const CLAUDE_CODE_DESCRIPTION_CAP: usize = 1536;
/// Part de la fenêtre de contexte réservée à la liste des skills, en pour cent.
const CLAUDE_CODE_BUDGET_PERCENT: usize = 1;
const CODEX_BUDGET_PERCENT: usize = 2;
/// Budget de la liste de Codex quand il ne connaît pas la fenêtre du modèle, en caractères.
const CODEX_UNKNOWN_WINDOW_CHARS: usize = 8000;
/// Plafond cumulé des instructions `AGENTS.md` de Codex, en octets.
const CODEX_RULES_MAX_BYTES: usize = 32 * 1024;
/// Une description au-dessus de la limite de la spécification Agent Skills est dite très
/// longue : un outil qui suit la spécification peut la refuser ou la couper, et elle approche
/// la coupe de Claude Code.
pub const LONG_DESCRIPTION_CHARS: usize = 1024;
/// Fenêtres de contexte comparées : 200 000 et 1 000 000 de jetons sont les deux fenêtres des
/// modèles de Claude Code (https://code.claude.com/docs/en/model-config), 400 000 celle des
/// modèles GPT-5 de Codex (https://developers.openai.com/api/docs/models/gpt-5-codex).
const CONTEXT_WINDOWS: [usize; 3] = [200_000, 400_000, 1_000_000];
/// Deux descriptions sont dites quasi identiques quand elles partagent cette part de leurs
/// mots (indice de Jaccard sur les mots de trois lettres ou plus), en pour cent.
const SIMILAR_PERCENT: usize = 80;
/// En dessous, deux descriptions courtes se ressemblent par hasard.
const SIMILAR_MIN_WORDS: usize = 6;
/// Paires de descriptions quasi identiques nommées une à une ; le reste est compté en une ligne,
/// pour qu'un dossier de skills tous semblables ne rende pas des mégaoctets.
const SIMILAR_SHOWN: usize = 20;
const BYTES_PER_TOKEN: usize = 4;

/// Jetons estimés d'un texte de `bytes` octets UTF-8.
pub fn estimated_tokens(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// Caractères et octets d'un texte : les caractères pour les limites des outils, les octets
/// pour l'estimation des jetons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Size {
    pub chars: usize,
    pub bytes: usize,
}

impl Size {
    fn of(text: &str) -> Size {
        Size {
            chars: text.chars().count(),
            bytes: text.len(),
        }
    }

    fn plus(self, other: Size) -> Size {
        Size {
            chars: self.chars + other.chars,
            bytes: self.bytes + other.bytes,
        }
    }

    pub fn tokens(self) -> usize {
        estimated_tokens(self.bytes)
    }
}

/// D'où vient la description comptée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptionSource {
    Frontmatter,
    /// Pas de `description` : la première ligne non vide du corps, comme Claude Code.
    FirstLine,
    None,
}

impl DescriptionSource {
    fn id(self) -> &'static str {
        match self {
            DescriptionSource::Frontmatter => "frontmatter",
            DescriptionSource::FirstLine => "first_line",
            DescriptionSource::None => "none",
        }
    }
}

/// Le coût d'un skill.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillCost {
    pub name: String,
    /// `perso`, `vendor`, `external` ou `plugin:<plugin>`.
    pub origin: String,
    pub description_source: DescriptionSource,
    /// `description` et `when_to_use` réunis, comme la liste les montre.
    pub description: String,
    pub name_chars: usize,
    pub when_to_use_chars: usize,
    /// Caractères de la description au-delà de la coupe de Claude Code ; zéro pour un skill
    /// qu'il ne liste pas.
    pub truncated_chars: usize,
    /// Nom et description entiers : ce qu'un outil sans coupe charge au démarrage.
    pub startup: Size,
    /// Faux avec `disable-model-invocation: true` : Claude Code ne met alors ni le nom ni la
    /// description dans le contexte.
    pub listed_in_claude_code: bool,
    /// Nom et description coupée : ce que Claude Code charge avant d'appliquer son budget.
    pub claude_code: Size,
    /// Le corps, chargé seulement quand le skill sert.
    pub body: Size,
}

/// Le coût d'un skill d'après le texte de son `SKILL.md`.
pub fn skill_cost(name: &str, origin: &str, text: &str) -> SkillCost {
    let body = skills::body(text);
    let when_to_use = skills::frontmatter_field(text, "when_to_use");
    let (described, description_source) = match skills::frontmatter_field(text, "description") {
        Some(description) => (Some(description), DescriptionSource::Frontmatter),
        None => match body.lines().map(str::trim).find(|line| !line.is_empty()) {
            Some(line) => (Some(line.to_string()), DescriptionSource::FirstLine),
            None => (None, DescriptionSource::None),
        },
    };
    // La documentation dit `when_to_use` « ajouté » à la description, sans dire avec quel
    // séparateur : une espace est comptée.
    let description = [described.as_deref(), when_to_use.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let name_size = Size::of(name);
    let description_size = Size::of(&description);
    let kept: String = description
        .chars()
        .take(CLAUDE_CODE_DESCRIPTION_CAP)
        .collect();
    let listed_in_claude_code =
        skills::frontmatter_field(text, "disable-model-invocation").as_deref() != Some("true");
    SkillCost {
        name: name.to_string(),
        origin: origin.to_string(),
        description_source,
        name_chars: name_size.chars,
        when_to_use_chars: when_to_use.map_or(0, |text| text.chars().count()),
        truncated_chars: if listed_in_claude_code {
            description_size
                .chars
                .saturating_sub(CLAUDE_CODE_DESCRIPTION_CAP)
        } else {
            0
        },
        startup: name_size.plus(description_size),
        listed_in_claude_code,
        claude_code: if listed_in_claude_code {
            name_size.plus(Size::of(&kept))
        } else {
            Size::default()
        },
        body: Size::of(body),
        description,
    }
}

/// Skills que le catalogue dit `external` (installés par un autre outil, hors du dossier des
/// agents) : lus seulement sous le dossier personnel, liens résolus, sans `..`. Avec chacun, si
/// le catalogue le dit dans `~/.claude/skills` : sinon Claude Code ne le charge pas.
fn external_skills(agents: &Path, home: Option<&Path>) -> Vec<(AgentSkill, bool)> {
    let Some(home) = home.and_then(|home| home.canonicalize().ok()) else {
        return Vec::new();
    };
    let catalog: Value = std::fs::read_to_string(agents.join("catalog.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let items = catalog["items"].as_array().cloned().unwrap_or_default();
    items
        .iter()
        .filter(|item| item["type"] == "skill" && item["origin"] == "external")
        .filter_map(|item| {
            let name = item["name"].as_str()?;
            let path = Path::new(item["path"].as_str()?);
            if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
                return None;
            }
            let dir: PathBuf = path.canonicalize().ok()?;
            dir.starts_with(&home).then(|| {
                (
                    AgentSkill {
                        name: name.to_string(),
                        description: String::new(),
                        origin: "external".to_string(),
                        dir,
                    },
                    item["targets"]["claude_code"] != false,
                )
            })
        })
        .collect()
}

/// Le coût de chaque skill que les outils chargent : ceux du dossier des agents (perso,
/// vendor, plugins) puis ceux des autres outils, du plus cher au démarrage au moins cher.
pub fn skill_costs(agents: &Path, home: Option<&Path>) -> Vec<SkillCost> {
    let mut all: Vec<(AgentSkill, bool)> = skills::list(agents)
        .into_iter()
        .map(|skill| (skill, true))
        .collect();
    all.extend(external_skills(agents, home));
    let mut costs: Vec<SkillCost> = all
        .iter()
        .filter_map(|(skill, in_claude_code)| {
            let text = std::fs::read_to_string(skill.dir.join("SKILL.md")).ok()?;
            let mut cost = skill_cost(&skill.name, &skill.origin, &text);
            if !in_claude_code {
                cost.listed_in_claude_code = false;
                cost.truncated_chars = 0;
                cost.claude_code = Size::default();
            }
            Some(cost)
        })
        .collect();
    costs.sort_by(|a, b| {
        b.startup
            .bytes
            .cmp(&a.startup.bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    costs
}

/// Nom d'un skill sans son plugin : `kit:audit` et `audit` répondent à la même demande.
fn bare_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Les mots d'une description, pour comparer deux descriptions sans dépendance.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

/// Part des mots communs à deux descriptions, en pour cent (indice de Jaccard).
fn similarity_percent(a: &BTreeSet<String>, b: &BTreeSet<String>) -> usize {
    let common = a.intersection(b).count();
    let all = a.len() + b.len() - common;
    if all == 0 {
        return 0;
    }
    common * 100 / all
}

/// Ce qui gonfle la liste ou la brouille : descriptions coupées, très longues ou absentes,
/// skills de même nom, descriptions quasi identiques.
pub fn findings(costs: &[SkillCost]) -> Vec<Value> {
    let mut out = Vec::new();
    for cost in costs {
        if cost.truncated_chars > 0 {
            out.push(json!({
                "kind": "truncated",
                "skills": [cost.name],
                "chars": cost.truncated_chars,
                "message": format!(
                    "{}: Claude Code cuts the last {} characters of its description (description and when_to_use together stop at {}). Put the key use case first, or shorten it.",
                    cost.name,
                    grouped(cost.truncated_chars),
                    grouped(CLAUDE_CODE_DESCRIPTION_CAP)
                ),
            }));
        } else if cost.description.chars().count() > LONG_DESCRIPTION_CHARS {
            out.push(json!({
                "kind": "long_description",
                "skills": [cost.name],
                "chars": cost.description.chars().count(),
                "message": format!(
                    "{}: its description is {} characters, above the {} of the Agent Skills specification. Every conversation pays for it.",
                    cost.name,
                    grouped(cost.description.chars().count()),
                    grouped(LONG_DESCRIPTION_CHARS)
                ),
            }));
        }
        if cost.description_source != DescriptionSource::Frontmatter {
            out.push(json!({
                "kind": "no_description",
                "skills": [cost.name],
                "message": format!(
                    "{}: no description in its front matter. {}",
                    cost.name,
                    if cost.description_source == DescriptionSource::FirstLine {
                        "Claude Code falls back to the first line of the skill, which rarely says when to use it."
                    } else {
                        "An agent cannot tell when to use it."
                    }
                ),
            }));
        }
    }
    let mut names: Vec<&str> = costs.iter().map(|cost| bare_name(&cost.name)).collect();
    names.sort();
    names.dedup();
    for name in names {
        let same: Vec<&str> = costs
            .iter()
            .filter(|cost| bare_name(&cost.name) == name)
            .map(|cost| cost.name.as_str())
            .collect();
        if same.len() > 1 {
            out.push(json!({
                "kind": "duplicate_name",
                "skills": same,
                "message": format!(
                    "{} skills share the name {}: {}. Each one is listed and paid for.",
                    same.len(),
                    name,
                    same.join(", ")
                ),
            }));
        }
    }
    let sets: Vec<BTreeSet<String>> = costs.iter().map(|cost| words(&cost.description)).collect();
    let mut similar = 0;
    for (first, a) in sets.iter().enumerate() {
        for (second, b) in sets.iter().enumerate().skip(first + 1) {
            if a.len() < SIMILAR_MIN_WORDS || b.len() < SIMILAR_MIN_WORDS {
                continue;
            }
            let percent = similarity_percent(a, b);
            if percent < SIMILAR_PERCENT {
                continue;
            }
            similar += 1;
            if similar <= SIMILAR_SHOWN {
                out.push(json!({
                    "kind": "similar_descriptions",
                    "skills": [costs[first].name, costs[second].name],
                    "similarity_percent": percent,
                    "message": format!(
                        "{} and {} have nearly the same description ({}% of their words in common): an agent cannot choose between them.",
                        costs[first].name, costs[second].name, percent
                    ),
                }));
            }
        }
    }
    if similar > SIMILAR_SHOWN {
        out.push(json!({
            "kind": "similar_descriptions",
            "skills": [],
            "count": similar - SIMILAR_SHOWN,
            "message": format!(
                "{} more pairs of skills have nearly the same description.",
                grouped(similar - SIMILAR_SHOWN)
            ),
        }));
    }
    out
}

/// Un entier avec ses séparateurs de milliers, à l'anglaise.
pub(super) fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// La liste d'un outil face au budget que sa documentation annonce, pour chaque fenêtre.
fn budget(
    tool: &str,
    name: &str,
    percent: usize,
    listing: Size,
    source: &str,
    note: &str,
) -> Value {
    let windows: Vec<Value> = CONTEXT_WINDOWS
        .iter()
        .map(|window| {
            let allowed = window * percent / 100;
            json!({
                "context_tokens": window,
                "budget_tokens": allowed,
                "used_percent": listing.tokens() * 100 / allowed,
                "over": listing.tokens() > allowed,
            })
        })
        .collect();
    json!({
        "tool": tool,
        "name": name,
        "documented": true,
        "percent_of_context": percent,
        "listing_chars": listing.chars,
        "listing_tokens_estimated": listing.tokens(),
        "windows": windows,
        "source": source,
        "note": note,
    })
}

fn total(costs: &[SkillCost], size: fn(&SkillCost) -> Size) -> Size {
    costs
        .iter()
        .fold(Size::default(), |sum, cost| sum.plus(size(cost)))
}

/// Tout le compte, tel que l'API et `agents cost --json` le rendent.
pub fn value(agents: &Path, home: Option<&Path>) -> Value {
    let costs = skill_costs(agents, home);
    let startup = total(&costs, |cost| cost.startup);
    let claude_code = total(&costs, |cost| cost.claude_code);
    let body = total(&costs, |cost| cost.body);
    let by_origin: Vec<Value> = ["perso", "vendor", "external", "plugin"]
        .into_iter()
        .filter_map(|origin| {
            let of: Vec<SkillCost> = costs
                .iter()
                .filter(|cost| cost.origin.split(':').next() == Some(origin))
                .cloned()
                .collect();
            let size = total(&of, |cost| cost.startup);
            (!of.is_empty()).then(|| {
                json!({
                    "origin": origin,
                    "count": of.len(),
                    "startup_chars": size.chars,
                    "startup_tokens_estimated": size.tokens(),
                })
            })
        })
        .collect();
    let rules_path = agents.join("rules").join("AGENTS.md");
    let rules_text = std::fs::read_to_string(&rules_path).ok();
    let rules = rules_text.as_deref().map(Size::of).unwrap_or_default();
    let claude_code_budget = budget(
        "claude_code",
        "Claude Code",
        CLAUDE_CODE_BUDGET_PERCENT,
        claude_code,
        CLAUDE_CODE_DOC,
        "Descriptions cut at 1,536 characters, skills with disable-model-invocation left out. Over the budget, Claude Code drops the descriptions of the skills you invoke least and keeps every name. It applies the budget in characters: this comparison is in estimated tokens.",
    );
    let mut codex_budget = budget(
        "codex",
        "Codex",
        CODEX_BUDGET_PERCENT,
        startup,
        CODEX_DOC,
        "Codex also lists the file path of each skill, which is not counted here. Over the budget, it shortens descriptions first, then may leave skills out.",
    );
    codex_budget["unknown_window_budget_chars"] = json!(CODEX_UNKNOWN_WINDOW_CHARS);
    codex_budget["over_unknown_window_budget"] = json!(startup.chars > CODEX_UNKNOWN_WINDOW_CHARS);
    json!({
        "estimated": true,
        "method": METHOD,
        "real_cost": REAL_COST,
        "startup_tokens_estimated": estimated_tokens(startup.bytes + rules.bytes),
        "rules": {
            "file": "rules/AGENTS.md",
            "exists": rules_text.is_some(),
            "loaded": "in full at the start of every conversation",
            "chars": rules.chars,
            "bytes": rules.bytes,
            "tokens_estimated": rules.tokens(),
            "codex_limit_bytes": CODEX_RULES_MAX_BYTES,
            "codex_used_percent": rules.bytes * 100 / CODEX_RULES_MAX_BYTES,
            "over_codex_limit": rules.bytes > CODEX_RULES_MAX_BYTES,
            "codex_source": CODEX_RULES_DOC,
        },
        "skills": {
            "count": costs.len(),
            "loaded": "name and description at the start of every conversation, body only when the skill is used",
            "startup_chars": startup.chars,
            "startup_tokens_estimated": startup.tokens(),
            "truncated_chars": costs.iter().map(|cost| cost.truncated_chars).sum::<usize>(),
            "body_chars": body.chars,
            "body_tokens_estimated": body.tokens(),
            "description_cap_chars": CLAUDE_CODE_DESCRIPTION_CAP,
            "long_description_chars": LONG_DESCRIPTION_CHARS,
            "by_origin": by_origin,
            "items": costs.iter().map(|cost| json!({
                "name": cost.name,
                "origin": cost.origin,
                "startup_chars": cost.startup.chars,
                "startup_tokens_estimated": cost.startup.tokens(),
                "name_chars": cost.name_chars,
                "description_chars": cost.startup.chars - cost.name_chars,
                "when_to_use_chars": cost.when_to_use_chars,
                "description_source": cost.description_source.id(),
                "truncated_chars": cost.truncated_chars,
                "listed_in_claude_code": cost.listed_in_claude_code,
                "claude_code_chars": cost.claude_code.chars,
                "claude_code_tokens_estimated": cost.claude_code.tokens(),
                "body_chars": cost.body.chars,
                "body_tokens_estimated": cost.body.tokens(),
            })).collect::<Vec<_>>(),
        },
        "budgets": [claude_code_budget, codex_budget, {
            "tool": "other",
            "name": "Other tools",
            "documented": false,
            "note": "no documented budget",
        }],
        "findings": findings(&costs),
    })
}

fn text_report(agents: &Path, cost: &Value) -> String {
    let number = |value: &Value| grouped(value.as_u64().unwrap_or(0) as usize);
    let mut out = vec![
        format!(
            "Estimated cost of {} at the start of every conversation",
            super::layout::shown(agents)
        ),
        String::new(),
        METHOD.to_string(),
        REAL_COST.to_string(),
        String::new(),
    ];
    let rules = &cost["rules"];
    if rules["exists"] == true {
        out.push(
            "Rules (rules/AGENTS.md), loaded in full at the start of every conversation".into(),
        );
        out.push(format!(
            "  {} characters, about {} tokens (estimated)",
            number(&rules["chars"]),
            number(&rules["tokens_estimated"])
        ));
        out.push(format!(
            "  Codex: {} of {} bytes, {}% of its limit for AGENTS.md instructions{}",
            number(&rules["bytes"]),
            number(&rules["codex_limit_bytes"]),
            rules["codex_used_percent"],
            if rules["over_codex_limit"] == true {
                " (over: Codex stops reading at the limit)"
            } else {
                ""
            }
        ));
    } else {
        out.push("Rules: no rules/AGENTS.md".into());
    }
    out.push(String::new());
    let skills = &cost["skills"];
    out.push(format!(
        "Skills: {}, name and description loaded at the start of every conversation",
        number(&skills["count"])
    ));
    out.push(format!(
        "  {} characters, about {} tokens (estimated)",
        number(&skills["startup_chars"]),
        number(&skills["startup_tokens_estimated"])
    ));
    out.push(format!(
        "  Bodies, loaded only when a skill is used: {} characters, about {} tokens (estimated)",
        number(&skills["body_chars"]),
        number(&skills["body_tokens_estimated"])
    ));
    out.push(String::new());
    out.push("Skill listing against the documented budgets (estimated tokens)".into());
    for tool in cost["budgets"].as_array().into_iter().flatten() {
        if tool["documented"] != true {
            out.push(format!(
                "  {}: {}",
                tool["name"].as_str().unwrap_or_default(),
                tool["note"].as_str().unwrap_or_default()
            ));
            continue;
        }
        out.push(format!(
            "  {}: about {} tokens (estimated), budget {}% of the context window",
            tool["name"].as_str().unwrap_or_default(),
            number(&tool["listing_tokens_estimated"]),
            tool["percent_of_context"]
        ));
        for window in tool["windows"].as_array().into_iter().flatten() {
            out.push(format!(
                "    {} token window: budget {} tokens, {}% used{}",
                number(&window["context_tokens"]),
                number(&window["budget_tokens"]),
                window["used_percent"],
                if window["over"] == true { ", OVER" } else { "" }
            ));
        }
        if let Some(chars) = tool["unknown_window_budget_chars"].as_u64() {
            out.push(format!(
                "    unknown window: budget {} characters{}",
                grouped(chars as usize),
                if tool["over_unknown_window_budget"] == true {
                    ", OVER"
                } else {
                    ""
                }
            ));
        }
        out.push(format!("    {}", tool["note"].as_str().unwrap_or_default()));
    }
    out.push(String::new());
    let found = cost["findings"].as_array().cloned().unwrap_or_default();
    if found.is_empty() {
        out.push("Findings: none".into());
    } else {
        out.push(format!("Findings: {}", found.len()));
        for finding in &found {
            out.push(format!(
                "  - {}",
                finding["message"].as_str().unwrap_or_default()
            ));
        }
    }
    let items = skills["items"].as_array().cloned().unwrap_or_default();
    if !items.is_empty() {
        out.push(String::new());
        out.push("Skills, most expensive at startup first (tokens are estimates)".into());
        out.push(format!(
            "  {:>10}  {:>7}  {:>7}  {:>12}  {:<16}  NAME",
            "TOKENS", "CHARS", "CUT", "BODY TOKENS", "ORIGIN"
        ));
        for item in &items {
            out.push(format!(
                "  {:>10}  {:>7}  {:>7}  {:>12}  {:<16}  {}",
                number(&item["startup_tokens_estimated"]),
                number(&item["startup_chars"]),
                number(&item["truncated_chars"]),
                number(&item["body_tokens_estimated"]),
                item["origin"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default()
            ));
        }
    }
    out.join("\n")
}

/// `McpHub agents cost [--json]` : le compte en texte, ou en un document JSON.
pub fn cost_cli(as_json: bool) -> i32 {
    let Some(agents) = super::agents_dir() else {
        eprintln!("Cannot find home directory");
        return 1;
    };
    let cost = value(&agents, dirs::home_dir().as_deref());
    if as_json {
        println!("{}", cost);
    } else {
        println!("{}", text_report(&agents, &cost));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(description: &str) -> String {
        format!(
            "---\nname: demo\ndescription: {}\n---\n# Demo\n\nSteps.\n",
            description
        )
    }

    #[test]
    fn une_description_courte_est_comptee_avec_le_nom() {
        let cost = skill_cost("demo", "perso", &skill("Deploys the site."));
        assert_eq!(cost.description_source, DescriptionSource::Frontmatter);
        assert_eq!(cost.name_chars, 4);
        assert_eq!(
            cost.startup,
            Size {
                chars: 21,
                bytes: 21
            }
        );
        assert_eq!(
            cost.startup.tokens(),
            6,
            "21 octets, arrondis au jeton supérieur"
        );
        assert_eq!(cost.truncated_chars, 0);
        assert_eq!(cost.claude_code, cost.startup);
        assert_eq!(cost.body, Size::of("# Demo\n\nSteps.\n"));
    }

    #[test]
    fn la_coupe_de_claude_code_commence_au_caractere_1537() {
        let exact = skill_cost("demo", "perso", &skill(&"a".repeat(1536)));
        assert_eq!(exact.truncated_chars, 0);
        assert_eq!(exact.claude_code.chars, 4 + 1536);
        assert_eq!(exact.claude_code, exact.startup);

        let longer = skill_cost("demo", "perso", &skill(&"a".repeat(1600)));
        assert_eq!(longer.truncated_chars, 64);
        assert_eq!(longer.startup.chars, 4 + 1600);
        assert_eq!(
            longer.claude_code.chars,
            4 + 1536,
            "coupée pour Claude Code"
        );
        assert_eq!(longer.claude_code.tokens(), 385);
    }

    #[test]
    fn when_to_use_s_ajoute_a_la_description_et_compte_dans_la_coupe() {
        let text = format!(
            "---\nname: demo\ndescription: {}\nwhen_to_use: {}\n---\nBody\n",
            "d".repeat(1500),
            "w".repeat(100)
        );
        let cost = skill_cost("demo", "perso", &text);
        assert_eq!(cost.when_to_use_chars, 100);
        assert_eq!(cost.startup.chars, 4 + 1500 + 1 + 100);
        assert_eq!(cost.truncated_chars, 1601 - 1536);
    }

    #[test]
    fn sans_description_la_premiere_ligne_du_corps_ou_rien() {
        let cost = skill_cost(
            "demo",
            "perso",
            "---\nname: demo\n---\n\n# Release steps\nMore.\n",
        );
        assert_eq!(cost.description_source, DescriptionSource::FirstLine);
        assert_eq!(cost.description, "# Release steps");
        let empty = skill_cost("demo", "perso", "---\nname: demo\n---\n");
        assert_eq!(empty.description_source, DescriptionSource::None);
        assert_eq!(empty.startup, Size { chars: 4, bytes: 4 });
        let kinds: Vec<Value> = findings(&[cost, empty])
            .into_iter()
            .map(|finding| finding["kind"].clone())
            .collect();
        assert_eq!(
            kinds[..2],
            [json!("no_description"), json!("no_description")]
        );
    }

    #[test]
    fn l_unicode_compte_en_caracteres_pour_la_coupe_et_en_octets_pour_les_jetons() {
        let cost = skill_cost("démo", "perso", &skill(&"é".repeat(1537)));
        assert_eq!(cost.name_chars, 4);
        assert_eq!(
            cost.startup,
            Size {
                chars: 4 + 1537,
                bytes: 5 + 3074
            }
        );
        assert_eq!(
            cost.truncated_chars, 1,
            "1 537 caractères, pas 3 074 octets"
        );
        assert_eq!(
            cost.claude_code,
            Size {
                chars: 4 + 1536,
                bytes: 5 + 3072
            }
        );
        assert_eq!(cost.startup.tokens(), 770);
    }

    #[test]
    fn un_skill_que_claude_ne_peut_pas_invoquer_n_est_pas_dans_sa_liste() {
        let text = "---\nname: demo\ndescription: Ships it.\ndisable-model-invocation: true\n---\n";
        let cost = skill_cost("demo", "perso", text);
        assert!(!cost.listed_in_claude_code);
        assert_eq!(cost.claude_code, Size::default());
        let long = text.replace("Ships it.", &"a".repeat(1600));
        assert_eq!(skill_cost("demo", "perso", &long).truncated_chars, 0);
        assert_eq!(cost.startup.chars, 4 + 9, "compté pour les autres outils");
    }

    #[test]
    fn les_signalements_nomment_les_skills_en_cause() {
        let same = "Audits a landing page for speed, accessibility and search ranking problems.";
        let costs = vec![
            skill_cost("cut", "perso", &skill(&"a".repeat(1537))),
            skill_cost("long", "perso", &skill(&"b".repeat(1025))),
            skill_cost("limit", "perso", &skill(&"c".repeat(1024))),
            skill_cost("audit", "perso", &skill(same)),
            skill_cost(
                "kit:audit",
                "plugin:kit",
                &skill(&format!("{} Fast.", same)),
            ),
            skill_cost("short-a", "vendor", &skill("Sends mail.")),
            skill_cost("short-b", "vendor", &skill("Sends mail.")),
        ];
        let found = findings(&costs);
        let of = |kind: &str| -> Vec<Value> {
            found
                .iter()
                .filter(|finding| finding["kind"] == kind)
                .map(|finding| finding["skills"].clone())
                .collect()
        };
        assert_eq!(of("truncated"), [json!(["cut"])]);
        assert_eq!(
            of("long_description"),
            [json!(["long"])],
            "1 024 passe, 1 025 non"
        );
        assert_eq!(of("duplicate_name"), [json!(["audit", "kit:audit"])]);
        assert_eq!(
            of("similar_descriptions"),
            [json!(["audit", "kit:audit"])],
            "deux descriptions de deux mots ne sont pas comparées"
        );
        assert!(of("no_description").is_empty());
        assert!(found.iter().all(|finding| finding["message"].is_string()));
    }

    #[test]
    fn les_descriptions_semblables_sont_nommees_jusqu_a_un_plafond() {
        let same = "Audits a landing page for speed, accessibility and search ranking problems.";
        let costs: Vec<SkillCost> = (0..8)
            .map(|n| skill_cost(&format!("s{}", n), "perso", &skill(same)))
            .collect();
        let found = findings(&costs);
        assert_eq!(found.len(), SIMILAR_SHOWN + 1, "28 paires");
        assert_eq!(found[SIMILAR_SHOWN]["count"], 8);
        assert_eq!(
            found[SIMILAR_SHOWN]["message"],
            "8 more pairs of skills have nearly the same description."
        );
    }

    #[test]
    fn les_milliers_sont_separes() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1536), "1,536");
        assert_eq!(grouped(1_000_000), "1,000,000");
    }
}
