// contracts.rs - transformation contracts and their client-side validator
// (AW-08, DEC-0060).
//
// A contract has two halves: the prompt text sent to the model and the
// rules checked against the produced text. Mechanical rules report
// Passed/Violated. Semantic intentions are reported as IntentNotVerified;
// they are never presented as passed checks.

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::i18n;

/// The rule families used by the first contract. Semantic intentions stay
/// in the same schema so later contracts can add rules without a second
/// validation architecture.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleKind {
    NumbersVerbatim,
    ProperNamesVerbatim,
    QuotesVerbatim,
    LengthTarget {
        target_ratio: f64,
        tolerance: f64,
    },
    CoreStatementsPreserved,
    NoNewClaims,
    TonePreserved,
    /// A budget permission or restriction that cannot be proved mechanically.
    BudgetIntent,
    /// An intent-action intention that cannot be proved mechanically.
    ActionIntent,
    /// A mechanical requirement that the replacement be shorter.
    ShorterThanOriginal,
}

/// One rule in a contract. `label` is an English msgid; `id` is stable
/// data for the persisted result record.
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub id: String,
    pub label: String,
    pub kind: RuleKind,
}

/// Prompt text + validator rule set for one AI action.
#[derive(Debug, Clone, PartialEq)]
pub struct Contract {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub rules: Vec<Rule>,
    /// The optional UX budget applied to this contract (AW-09).
    pub budget: Option<ChangeBudget>,
}

/// Protected content shared by the contract templates. These are the
/// mechanical/token checks; semantic rules are added by each action.
fn protected_rules() -> Vec<Rule> {
    vec![
        rule(
            "numbers-verbatim",
            "Numbers preserved",
            RuleKind::NumbersVerbatim,
        ),
        rule(
            "proper-names-verbatim",
            "Proper names preserved",
            RuleKind::ProperNamesVerbatim,
        ),
        rule(
            "quotes-verbatim",
            "Quoted passages preserved",
            RuleKind::QuotesVerbatim,
        ),
    ]
}

/// Semantic protections shared by actions that do not intentionally change
/// the claim set or tone. Actions with a different intent opt out explicitly.
fn common_rules() -> Vec<Rule> {
    vec![
        rule(
            "core-statements",
            "Core statements preserved",
            RuleKind::CoreStatementsPreserved,
        ),
        rule("no-new-claims", "No new claims", RuleKind::NoNewClaims),
        rule("tone-preserved", "Tone preserved", RuleKind::TonePreserved),
    ]
}

/// The semantic change budget is a label for a concrete rule set, never a
/// measured semantic-distance value (DEC-0061).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeBudget {
    Minimal,
    #[default]
    Moderate,
    Radical,
}

fn join_english(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [item] => (*item).to_string(),
        [first, second] => format!("{first} and {second}"),
        [first, second, third] => format!("{first}, {second}, and {third}"),
        _ => items.join(", "),
    }
}

impl ChangeBudget {
    pub const ALL: [Self; 3] = [Self::Minimal, Self::Moderate, Self::Radical];

    pub fn name(self) -> &'static str {
        match self {
            Self::Minimal => i18n::msgid("Minimal"),
            Self::Moderate => i18n::msgid("Moderate"),
            Self::Radical => i18n::msgid("Radical"),
        }
    }

    /// Concrete instructions derived from the same rule set. This is part of
    /// the contract prompt, not a second prompt architecture.
    pub fn prompt(self) -> &'static str {
        match self {
            Self::Minimal => {
                "Change budget (Minimal): make only corrections and minimal rephrasing. Preserve paragraph order and sentence structure. Keep stylistic changes minimal."
            }
            Self::Moderate => {
                "Change budget (Moderate): allow limited sentence rephrasing while preserving paragraph order and core meaning. Keep stylistic changes moderate."
            }
            Self::Radical => {
                "Change budget (Radical): allow paragraph reordering, sentence restructuring, and broader stylistic changes while preserving core statements and protected content."
            }
        }
    }

    /// Render only the budget clauses backed by the FINAL rule set. Action
    /// contracts can opt out of a rule; their prompt must not retain the
    /// corresponding instruction. With the complete standard rule set this
    /// produces exactly [`ChangeBudget::prompt`].
    fn prompt_for_rules(self, rules: &[Rule]) -> String {
        let has = |id: &str| rules.iter().any(|rule| rule.id == id);
        match self {
            Self::Minimal => {
                let mut preserved = Vec::new();
                if has("paragraph-order") {
                    preserved.push("paragraph order");
                }
                if has("sentence-structure") {
                    preserved.push("sentence structure");
                }
                let mut prompt =
                    "Change budget (Minimal): make only corrections and minimal rephrasing."
                        .to_string();
                if !preserved.is_empty() {
                    prompt.push_str(&format!(" Preserve {}.", join_english(&preserved)));
                }
                prompt.push_str(" Keep stylistic changes minimal.");
                prompt
            }
            Self::Moderate => {
                let mut preserved = Vec::new();
                if has("paragraph-order") {
                    preserved.push("paragraph order");
                }
                if has("core-statements") {
                    preserved.push("core meaning");
                }
                let mut prompt = "Change budget (Moderate):".to_string();
                if has("sentence-restructuring-limited") {
                    prompt.push_str(" allow limited sentence rephrasing");
                    if !preserved.is_empty() {
                        prompt.push_str(&format!(" while preserving {}", join_english(&preserved)));
                    }
                    prompt.push('.');
                } else if !preserved.is_empty() {
                    prompt.push_str(&format!(" preserve {}.", join_english(&preserved)));
                }
                if has("style-scope-moderate") {
                    prompt.push_str(" Keep stylistic changes moderate.");
                }
                prompt
            }
            Self::Radical => {
                let mut allowed = Vec::new();
                if has("paragraph-reordering") {
                    allowed.push("paragraph reordering");
                }
                if has("sentence-restructuring") {
                    allowed.push("sentence restructuring");
                }
                if has("style-scope-radical") {
                    allowed.push("broader stylistic changes");
                }
                let mut preserved = Vec::new();
                if has("core-statements") {
                    preserved.push("core statements");
                }
                if has("numbers-verbatim") || has("proper-names-verbatim") || has("quotes-verbatim")
                {
                    preserved.push("protected content");
                }
                let mut prompt = "Change budget (Radical):".to_string();
                if !allowed.is_empty() {
                    prompt.push_str(&format!(" allow {}", join_english(&allowed)));
                }
                if !preserved.is_empty() {
                    prompt.push_str(if allowed.is_empty() {
                        " preserve "
                    } else {
                        " while preserving "
                    });
                    prompt.push_str(&join_english(&preserved));
                }
                if !allowed.is_empty() || !preserved.is_empty() {
                    prompt.push('.');
                }
                prompt
            }
        }
    }

    fn specific_rules(self) -> Vec<Rule> {
        match self {
            Self::Minimal => vec![
                rule(
                    "paragraph-order",
                    "Paragraph order preserved",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "sentence-structure",
                    "Sentence structure preserved",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "style-scope-minimal",
                    "Minimal stylistic changes",
                    RuleKind::BudgetIntent,
                ),
            ],
            Self::Moderate => vec![
                rule(
                    "paragraph-order",
                    "Paragraph order preserved",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "sentence-restructuring-limited",
                    "Limited sentence restructuring",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "style-scope-moderate",
                    "Moderate stylistic changes",
                    RuleKind::BudgetIntent,
                ),
            ],
            Self::Radical => vec![
                rule(
                    "paragraph-reordering",
                    "Paragraph reordering allowed",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "sentence-restructuring",
                    "Sentence restructuring allowed",
                    RuleKind::BudgetIntent,
                ),
                rule(
                    "style-scope-radical",
                    "Broad stylistic changes",
                    RuleKind::BudgetIntent,
                ),
            ],
        }
    }

    /// The complete rule set represented by the UX label. Action contracts
    /// retain their own common rules; `with_budget` adds only the
    /// level-specific rules so an action such as adding a counterargument is
    /// not contradicted by a blanket no-new-claims rule.
    pub fn rules(self) -> Vec<Rule> {
        let mut rules = common_rules();
        rules.extend(self.specific_rules());
        rules
    }
}

impl Contract {
    fn with_rule(mut self, rule: Rule) -> Self {
        self.rules.push(rule);
        self
    }

    /// Whether the requested transformation is intentionally broader than
    /// Minimal's general "corrections and minimal rephrasing" scope. The
    /// action is the more specific instruction; the remaining budget rules
    /// still apply to everything else.
    fn action_precedes_minimal_scope(&self) -> bool {
        matches!(
            self.id.as_str(),
            "strengthen-reasoning"
                | "question-claim"
                | "shorten-without-loss"
                | "sentence-structure-only"
                | "add-counterargument"
        )
    }

    /// Render the budget suffix for this action. Minimal's generic scope is
    /// replaced only where the action explicitly requires a broader change;
    /// this keeps the prompt and the action's own rules compatible.
    fn budget_prompt(&self, budget: ChangeBudget) -> String {
        let prompt = budget.prompt_for_rules(&self.rules);
        if budget == ChangeBudget::Minimal && self.action_precedes_minimal_scope() {
            prompt.replacen(
                "make only corrections and minimal rephrasing",
                "make the requested action with minimal otherwise unnecessary changes",
                1,
            )
        } else {
            prompt
        }
    }

    /// Whether an action intentionally overrides a budget rule. The action's
    /// own transformation wins over a conflicting preservation rule.
    fn budget_rule_allowed(&self, rule: &Rule) -> bool {
        !matches!(
            (self.id.as_str(), rule.id.as_str()),
            ("sentence-structure-only", "sentence-structure")
                | ("question-claim", "core-statements")
                | ("add-counterargument", "no-new-claims")
        )
    }

    /// Apply a budget to the contract's existing prompt and validator rules.
    /// Existing action rules are retained; switching budgets replaces only
    /// the previous budget's specific rules and prompt suffix. Prompt text
    /// is rendered from the final rules, so an action override cannot leave
    /// a contradictory budget instruction behind.
    pub fn with_budget(&self, budget: ChangeBudget) -> Contract {
        let mut contract = self.clone();
        if let Some(previous) = self.budget {
            let previous_prompt = contract.budget_prompt(previous);
            let previous_rules = previous.specific_rules();
            contract.rules.retain(|rule| {
                !previous_rules
                    .iter()
                    .any(|previous_rule| previous_rule.id == rule.id)
            });
            if !previous_prompt.is_empty() {
                let suffix = format!("\n\n{previous_prompt}");
                if let Some(base) = contract.prompt.strip_suffix(&suffix) {
                    contract.prompt = base.to_string();
                } else if contract.prompt == previous_prompt {
                    contract.prompt.clear();
                }
            }
        }
        for rule in budget.specific_rules() {
            if contract.budget_rule_allowed(&rule)
                && !contract.rules.iter().any(|existing| existing.id == rule.id)
            {
                contract.rules.push(rule);
            }
        }
        let prompt = contract.budget_prompt(budget);
        contract.budget = Some(budget);
        if contract.prompt.trim().is_empty() {
            contract.prompt = prompt;
        } else if !prompt.is_empty() {
            contract.prompt = format!("{}\n\n{}", contract.prompt.trim_end(), prompt);
        }
        contract
    }
}

/// The outcome of one rule. `IntentNotVerified` is deliberately not a
/// pass: a semantic intention cannot be proved by a string check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleStatus {
    Passed,
    Violated,
    IntentNotVerified,
}

/// The persisted outcome of one rule. `detail` is a gettext msgid and
/// `detail_args` carries the data behind a violation, so the result surface
/// can translate it without losing the evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleResult {
    pub rule_id: String,
    pub label: String,
    pub status: RuleStatus,
    pub detail: String,
    #[serde(default)]
    pub detail_args: Vec<(String, String)>,
}

/// The contract report rides the edit proposal and therefore the existing
/// per-document thread record (the future Rationale Ledger's input).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractReport {
    pub contract_id: String,
    pub contract_name: String,
    pub rules: Vec<RuleResult>,
    /// The budget label's stable value; absent in reports from AW-08 and
    /// earlier thread files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<ChangeBudget>,
}

impl ContractReport {
    /// A verified violation is surfaced in the result UI. Heuristic
    /// intentions are not violations and are not silently promoted to
    /// either pass or fail.
    pub fn has_violations(&self) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.status == RuleStatus::Violated)
    }

    pub fn violations(&self) -> Vec<&RuleResult> {
        self.rules
            .iter()
            .filter(|rule| rule.status == RuleStatus::Violated)
            .collect()
    }
}

fn rule(id: &str, label: &'static str, kind: RuleKind) -> Rule {
    Rule {
        id: id.to_string(),
        label: i18n::msgid(label).to_string(),
        kind,
    }
}

fn result(
    rule: &Rule,
    status: RuleStatus,
    detail: &'static str,
    args: Vec<(&str, String)>,
) -> RuleResult {
    RuleResult {
        rule_id: rule.id.clone(),
        label: rule.label.clone(),
        status,
        detail: i18n::msgid(detail).to_string(),
        detail_args: args
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    }
}

/// The compression slider uses remaining length, not a semantic-distance
/// claim. The integer percent is part of the stable contract id; prompt and
/// validator are generated from the same value so they cannot drift apart.
pub const COMPRESSION_MIN_PERCENT: u8 = 50;
pub const COMPRESSION_MAX_ACTIVE_PERCENT: u8 = 99;

pub fn compression_contract(remaining_percent: u8) -> Result<Contract, String> {
    if !(COMPRESSION_MIN_PERCENT..=COMPRESSION_MAX_ACTIVE_PERCENT).contains(&remaining_percent) {
        return Err("Compression remaining percent must be from 50 through 99".to_string());
    }
    let target_ratio = f64::from(remaining_percent) / 100.0;
    let percent = remaining_percent.to_string();
    let mut rules = protected_rules();
    rules.push(rule(
        "length-target",
        "Length target met",
        RuleKind::LengthTarget {
            target_ratio,
            tolerance: 0.05,
        },
    ));
    rules.extend(common_rules());
    Ok(Contract {
        id: format!("compress-{remaining_percent}"),
        name: i18n::t_fmt("Compress to {percent}%", &[("percent", percent.as_str())]),
        prompt: format!(
            "Shorten the selected text to approximately {remaining_percent} percent of its original length. Remove redundancy and filler while preserving all core statements, numbers, proper names, quoted passages and the original tone. Do not add new claims."
        ),
        rules,
        // Compression is a length contract, not the semantic ChangeBudget.
        budget: None,
    })
}

/// Read the stable integer specification back from a contract id. This is used
/// by validation/tests; recipes deliberately do not accept parameterized
/// compression because their durable contract registry is static.
pub fn compression_remaining_percent(contract: &Contract) -> Option<u8> {
    let percent = contract.id.strip_prefix("compress-")?.parse::<u8>().ok()?;
    (COMPRESSION_MIN_PERCENT..=COMPRESSION_MAX_ACTIVE_PERCENT)
        .contains(&percent)
        .then_some(percent)
}

/// The handoff section 2 F shorten example: shorten by approximately 25%
/// while preserving protected content and semantic intentions. The length
/// tolerance is an implementation choice for the word "approximately";
/// it is a length check, never a claim about semantic distance.
pub fn shorten_contract() -> Contract {
    let mut rules = protected_rules();
    rules.push(rule(
        "length-target",
        "Length target met",
        RuleKind::LengthTarget {
            target_ratio: 0.75,
            tolerance: 0.05,
        },
    ));
    rules.extend(common_rules());
    Contract {
        id: "shorten-25".to_string(),
        name: i18n::msgid("Shorten (~25%)").to_string(),
        prompt: "Shorten the selected text by approximately 25 percent. Preserve all core statements. Keep numbers, proper names and quoted passages verbatim. Do not add new claims. Keep the original tone.".to_string(),
        rules,
        budget: None,
    }
}

/// Build an intent contract with the shared protected-content rules.
/// `semantic_rules` contains only the action's own intentions, so actions
/// such as questioning a claim or adding a counterargument can opt out of
/// the usual no-new-claims protection explicitly.
fn intent_contract(
    id: &'static str,
    name: String,
    prompt: &'static str,
    semantic_rules: Vec<Rule>,
) -> Contract {
    let mut rules = protected_rules();
    rules.extend(semantic_rules);
    Contract {
        id: id.to_string(),
        name,
        prompt: prompt.to_string(),
        rules,
        budget: None,
    }
}

/// The usual intent contract: protected content + core/no-new-claims/tone
/// protections + one action-specific semantic intention.
fn standard_intent_contract(
    id: &'static str,
    name: String,
    prompt: &'static str,
    action_rule: Rule,
) -> Contract {
    let mut rules = common_rules();
    rules.push(action_rule);
    intent_contract(id, name, prompt, rules)
}

/// The eight Local Intent Menu actions from handoff §2 H. The order is the
/// handoff order; ids are stable data for persisted contract reports.
pub fn intent_contracts() -> Vec<Contract> {
    vec![
        standard_intent_contract(
            "make-precise",
            i18n::msgid("Make precise").to_string(),
            "Make the selected text more precise and unambiguous. Preserve core statements, numbers, proper names, quoted passages, and tone. Do not add new claims.",
            rule(
                "precision-improved",
                "Precision improved",
                RuleKind::ActionIntent,
            ),
        ),
        intent_contract(
            "soften",
            i18n::msgid("Soften").to_string(),
            "Soften harsh or confrontational wording while preserving core statements, numbers, proper names, quoted passages, and the original meaning. Do not add new claims.",
            vec![
                rule(
                    "core-statements",
                    "Core statements preserved",
                    RuleKind::CoreStatementsPreserved,
                ),
                rule("no-new-claims", "No new claims", RuleKind::NoNewClaims),
                rule("softened-tone", "Tone softened", RuleKind::ActionIntent),
            ],
        ),
        standard_intent_contract(
            "make-concrete",
            i18n::msgid("Make concrete").to_string(),
            "Make the selected text more concrete by clarifying existing details. Preserve core statements, numbers, proper names, quoted passages, and tone. Do not add new claims.",
            rule(
                "concreteness-improved",
                "Concreteness improved",
                RuleKind::ActionIntent,
            ),
        ),
        standard_intent_contract(
            "strengthen-reasoning",
            i18n::msgid("Strengthen reasoning").to_string(),
            "Strengthen the reasoning in the selected text by making the existing argument clearer and better supported. Preserve core statements, protected content, and tone. Do not add new factual claims.",
            rule(
                "reasoning-strengthened",
                "Reasoning strengthened",
                RuleKind::ActionIntent,
            ),
        ),
        intent_contract(
            "question-claim",
            i18n::msgid("Question claim").to_string(),
            "Question the central claim in the selected text. Preserve numbers, proper names, and quoted passages verbatim. Return a revised selection that questions the claim while retaining the original claim as context.",
            vec![rule(
                "claim-questioned",
                "Claim questioned",
                RuleKind::ActionIntent,
            )],
        ),
        standard_intent_contract(
            "shorten-without-loss",
            i18n::msgid("Shorten without losing information").to_string(),
            "Shorten the selected text without losing core information. Preserve core statements, numbers, proper names, quoted passages, and tone. Do not add new claims.",
            rule(
                "information-preserved",
                "Information preserved",
                RuleKind::ActionIntent,
            ),
        )
        .with_rule(rule(
            "length-reduced",
            "Length reduced",
            RuleKind::ShorterThanOriginal,
        )),
        standard_intent_contract(
            "sentence-structure-only",
            i18n::msgid("Change sentence structure only").to_string(),
            "Change only the sentence structure of the selected text. Preserve wording where possible, core statements, numbers, proper names, quoted passages, and tone. Do not add new claims.",
            rule(
                "sentence-structure-only",
                "Only sentence structure changed",
                RuleKind::ActionIntent,
            ),
        ),
        intent_contract(
            "add-counterargument",
            i18n::msgid("Add counterargument").to_string(),
            "Add a clearly labeled counterargument to the selected text while preserving the original claims, numbers, proper names, quoted passages, and tone. Do not present the counterargument as an established fact.",
            vec![
                rule(
                    "core-statements",
                    "Core statements preserved",
                    RuleKind::CoreStatementsPreserved,
                ),
                rule("tone-preserved", "Tone preserved", RuleKind::TonePreserved),
                rule(
                    "counterargument-added",
                    "Counterargument added",
                    RuleKind::ActionIntent,
                ),
            ],
        ),
    ]
}

/// The contract choices shown by the editor. Index 0 in the UI is the
/// explicit None choice; index 1 is shorten; the remaining choices are the
/// eight local intent actions.
pub fn contract_at(index: usize) -> Option<Contract> {
    index
        .checked_sub(1)
        .and_then(|choice| contract_choices().get(choice).cloned())
}

pub fn contract_choices() -> Vec<Contract> {
    let mut choices = vec![shorten_contract()];
    choices.extend(intent_contracts());
    choices
}

/// The selection menu's `(picker index, contract)` pairs. Keeping the offset
/// here makes the UI mapping testable without constructing GTK widgets.
pub fn intent_menu_choices() -> Vec<(usize, Contract)> {
    contract_choices()
        .into_iter()
        .enumerate()
        .skip(1)
        .map(|(index, contract)| (index + 1, contract))
        .collect()
}

/// Index into the three budget choices. An invalid index falls back to the
/// default, matching the other editor preset pickers.
pub fn change_budget_at(index: usize) -> ChangeBudget {
    ChangeBudget::ALL
        .get(index)
        .copied()
        .unwrap_or(ChangeBudget::Moderate)
}

fn number_tokens(text: &str) -> Vec<String> {
    static NUMBER_RE: OnceLock<Regex> = OnceLock::new();
    let re = NUMBER_RE
        .get_or_init(|| Regex::new(r"[+-]?(?:\d+(?:[.,]\d+)?|\.\d+)").expect("number regex"));
    re.find_iter(text).map(|m| m.as_str().to_string()).collect()
}

fn quoted_tokens(text: &str) -> Vec<String> {
    static QUOTE_RE: OnceLock<Regex> = OnceLock::new();
    let re = QUOTE_RE.get_or_init(|| {
        Regex::new(
            r#""(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\x{201c}(?:\\.|[^\x{201d}\\])*\x{201d}|\x{2018}(?:\\.|[^\x{2019}\\])*\x{2019}|\x{201e}(?:\\.|[^\x{201c}\\])*\x{201c}|\x{00ab}(?:\\.|[^\x{00bb}\\])*\x{00bb}"#,
        )
        .expect("quote regex")
    });
    re.find_iter(text).map(|m| m.as_str().to_string()).collect()
}

fn format_tokens(tokens: &[String]) -> String {
    if tokens.is_empty() {
        "none".to_string()
    } else {
        tokens.join(", ")
    }
}

fn semantic_result(rule: &Rule, detail: &'static str) -> RuleResult {
    result(rule, RuleStatus::IntentNotVerified, detail, Vec::new())
}

fn evaluate_rule(rule: &Rule, original: &str, replacement: &str) -> RuleResult {
    match &rule.kind {
        RuleKind::NumbersVerbatim => {
            let before = number_tokens(original);
            let after = number_tokens(replacement);
            if before == after {
                result(
                    rule,
                    RuleStatus::Passed,
                    "Number tokens are unchanged.",
                    Vec::new(),
                )
            } else {
                result(
                    rule,
                    RuleStatus::Violated,
                    "Number tokens changed \u{2014} before: [{before}]; after: [{after}].",
                    vec![
                        ("before", format_tokens(&before)),
                        ("after", format_tokens(&after)),
                    ],
                )
            }
        }
        RuleKind::QuotesVerbatim => {
            let before = quoted_tokens(original);
            let after = quoted_tokens(replacement);
            if before == after {
                result(
                    rule,
                    RuleStatus::Passed,
                    "Quoted passages are unchanged.",
                    Vec::new(),
                )
            } else {
                result(
                    rule,
                    RuleStatus::Violated,
                    "Quoted passages changed \u{2014} before: [{before}]; after: [{after}].",
                    vec![
                        ("before", format_tokens(&before)),
                        ("after", format_tokens(&after)),
                    ],
                )
            }
        }
        RuleKind::LengthTarget {
            target_ratio,
            tolerance,
        } => {
            let before = original.chars().count();
            let after = replacement.chars().count();
            if before == 0 {
                if after == 0 {
                    result(
                        rule,
                        RuleStatus::Passed,
                        "Length target met (empty text).",
                        Vec::new(),
                    )
                } else {
                    result(
                        rule,
                        RuleStatus::Violated,
                        "Length target cannot be met from empty text.",
                        Vec::new(),
                    )
                }
            } else {
                let ratio = after as f64 / before as f64;
                let lower = (target_ratio - tolerance).max(0.0);
                let upper = target_ratio + tolerance;
                let args = || {
                    vec![
                        ("ratio", format!("{:.1}", ratio * 100.0)),
                        ("target", format!("{:.1}", target_ratio * 100.0)),
                        ("tolerance", format!("{:.1}", tolerance * 100.0)),
                    ]
                };
                if ratio >= lower && ratio <= upper {
                    result(
                        rule,
                        RuleStatus::Passed,
                        "Length ratio {ratio}% is within the target {target}% \u{00b1} {tolerance} percentage points.",
                        args(),
                    )
                } else {
                    result(
                        rule,
                        RuleStatus::Violated,
                        "Length ratio {ratio}% is outside the target {target}% \u{00b1} {tolerance} percentage points.",
                        args(),
                    )
                }
            }
        }
        RuleKind::ProperNamesVerbatim => semantic_result(
            rule,
            "Proper-name review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::CoreStatementsPreserved => semantic_result(
            rule,
            "Core-statement review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::NoNewClaims => semantic_result(
            rule,
            "New-claim review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::TonePreserved => semantic_result(
            rule,
            "Tone review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::BudgetIntent => semantic_result(
            rule,
            "Budget rule review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::ActionIntent => semantic_result(
            rule,
            "Action rule review required \u{2014} this is an intention, not a verified check.",
        ),
        RuleKind::ShorterThanOriginal => {
            let before = original.chars().count();
            let after = replacement.chars().count();
            let args = vec![("before", before.to_string()), ("after", after.to_string())];
            if after < before {
                result(
                    rule,
                    RuleStatus::Passed,
                    "Length decreased from {before} to {after} characters.",
                    args,
                )
            } else {
                result(
                    rule,
                    RuleStatus::Violated,
                    "Length did not decrease (before: {before}; after: {after}).",
                    args,
                )
            }
        }
    }
}

/// Validate the produced text against the contract. This is a pure
/// function: no model call, no document write, no display dependency.
pub fn validate(contract: &Contract, original: &str, replacement: &str) -> ContractReport {
    ContractReport {
        contract_id: contract.id.clone(),
        contract_name: contract.name.clone(),
        budget: contract.budget,
        rules: contract
            .rules
            .iter()
            .map(|rule| evaluate_rule(rule, original, replacement))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule_result<'a>(report: &'a ContractReport, id: &str) -> &'a RuleResult {
        report.rules.iter().find(|rule| rule.rule_id == id).unwrap()
    }

    #[test]
    fn the_shorten_contract_matches_the_handoff_example() {
        let contract = shorten_contract();
        assert_eq!(contract.id, "shorten-25");
        assert!(contract.prompt.contains("approximately 25 percent"));
        assert!(
            contract
                .prompt
                .contains("numbers, proper names and quoted passages")
        );
        assert_eq!(contract.rules.len(), 7);
        assert!(contract.rules.iter().any(|rule| rule.kind
            == RuleKind::LengthTarget {
                target_ratio: 0.75,
                tolerance: 0.05
            }));
    }

    #[test]
    fn compression_uses_one_integer_specification_for_prompt_and_rules() {
        let contract = compression_contract(75).unwrap();
        assert_eq!(contract.id, "compress-75");
        assert_eq!(compression_remaining_percent(&contract), Some(75));
        assert!(contract.prompt.contains("75 percent"));
        assert!(contract.rules.iter().any(|rule| rule.kind
            == RuleKind::LengthTarget {
                target_ratio: 0.75,
                tolerance: 0.05
            }));
        assert!(contract.budget.is_none());
        assert!(compression_contract(49).is_err());
        assert!(compression_contract(100).is_err());
    }

    #[test]
    fn numbers_are_compared_verbatim_in_order() {
        let contract = shorten_contract();
        let report = validate(
            &contract,
            "Revenue was 12.5 in 2024 and 7 in 2025.",
            "12.5 in 2024 and 7 in 2025: revenue.",
        );
        assert_eq!(
            rule_result(&report, "numbers-verbatim").status,
            RuleStatus::Passed
        );

        let reordered = validate(&contract, "12 and 7", "7 and 12");
        assert_eq!(
            rule_result(&reordered, "numbers-verbatim").status,
            RuleStatus::Violated
        );

        let changed = validate(
            &contract,
            "Revenue was 12 in 2024.",
            "Revenue was 13 in 2024.",
        );
        let numbers = rule_result(&changed, "numbers-verbatim");
        assert_eq!(numbers.status, RuleStatus::Violated);
        assert!(
            numbers
                .detail_args
                .iter()
                .any(|(_, value)| value.contains("12"))
        );
        assert!(
            numbers
                .detail_args
                .iter()
                .any(|(_, value)| value.contains("13"))
        );
    }

    #[test]
    fn quotes_are_compared_verbatim_including_unicode_quotes() {
        let contract = shorten_contract();
        let report = validate(
            &contract,
            "She said \u{201c}keep this\u{201d} and 'this too'.",
            "She said \u{201c}keep this\u{201d} and 'this too'.",
        );
        assert_eq!(
            rule_result(&report, "quotes-verbatim").status,
            RuleStatus::Passed
        );

        let changed = validate(
            &contract,
            "She said \u{201c}keep this\u{201d}.",
            "She said \u{201c}changed\u{201d}.",
        );
        assert_eq!(
            rule_result(&changed, "quotes-verbatim").status,
            RuleStatus::Violated
        );

        let reordered = validate(
            &contract,
            "\u{201c}one\u{201d} and \u{2018}two\u{2019}",
            "\u{2018}two\u{2019} and \u{201c}one\u{201d}",
        );
        assert_eq!(
            rule_result(&reordered, "quotes-verbatim").status,
            RuleStatus::Violated
        );

        let german = validate(
            &contract,
            "Sie sagte \u{201e}behalten\u{201c}.",
            "Sie sagte \u{201e}ge\u{00e4}ndert\u{201c}.",
        );
        assert_eq!(
            rule_result(&german, "quotes-verbatim").status,
            RuleStatus::Violated
        );
    }

    #[test]
    fn the_length_rule_uses_character_counts_and_a_tolerance() {
        let contract = shorten_contract();
        let original = "x".repeat(100);
        let report = validate(&contract, &original, &"x".repeat(75));
        assert_eq!(
            rule_result(&report, "length-target").status,
            RuleStatus::Passed
        );

        let too_long = validate(&contract, &original, &"x".repeat(90));
        assert_eq!(
            rule_result(&too_long, "length-target").status,
            RuleStatus::Violated
        );
        assert!(too_long.has_violations());
        assert_eq!(too_long.violations().len(), 1);

        let empty = validate(&contract, "", "");
        assert_eq!(
            rule_result(&empty, "length-target").status,
            RuleStatus::Passed
        );
        let from_empty = validate(&contract, "", "text");
        assert_eq!(
            rule_result(&from_empty, "length-target").status,
            RuleStatus::Violated
        );
    }

    #[test]
    fn semantic_intentions_are_never_reported_as_passed() {
        let contract = shorten_contract();
        let report = validate(&contract, &"x".repeat(100), &"x".repeat(75));
        assert_eq!(report.contract_name, "Shorten (~25%)");
        assert_eq!(
            rule_result(&report, "tone-preserved").label,
            "Tone preserved"
        );
        for id in [
            "proper-names-verbatim",
            "core-statements",
            "no-new-claims",
            "tone-preserved",
        ] {
            let result = rule_result(&report, id);
            assert_eq!(result.status, RuleStatus::IntentNotVerified);
            assert!(result.detail.contains("intention"));
        }
        assert!(!report.has_violations());
    }

    #[test]
    fn the_report_round_trips_through_the_thread_payload_shape() {
        let report = validate(
            &shorten_contract(),
            "Value 1 and \u{201c}quote\u{201d}.",
            "Value 2 and \u{201c}quote\u{201d}.",
        );
        let encoded = serde_json::to_string(&report).unwrap();
        let decoded: ContractReport = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, report);
        assert!(decoded.has_violations());
        assert!(
            decoded
                .rules
                .iter()
                .any(|rule| !rule.detail_args.is_empty())
        );
    }

    #[test]
    fn budget_levels_map_to_concrete_rule_sets() {
        let minimal = shorten_contract().with_budget(ChangeBudget::Minimal);
        let moderate = shorten_contract().with_budget(ChangeBudget::Moderate);
        let radical = shorten_contract().with_budget(ChangeBudget::Radical);

        for contract in [&minimal, &moderate, &radical] {
            assert_eq!(contract.rules.len(), 10);
            for id in ["core-statements", "no-new-claims", "tone-preserved"] {
                assert_eq!(
                    contract.rules.iter().filter(|rule| rule.id == id).count(),
                    1
                );
            }
            assert!(!contract.prompt.contains("semantic distance"));
        }
        for id in [
            "paragraph-order",
            "sentence-structure",
            "style-scope-minimal",
        ] {
            assert!(minimal.rules.iter().any(|rule| rule.id == id));
        }
        for id in [
            "paragraph-order",
            "sentence-restructuring-limited",
            "style-scope-moderate",
        ] {
            assert!(moderate.rules.iter().any(|rule| rule.id == id));
        }
        for id in [
            "paragraph-reordering",
            "sentence-restructuring",
            "style-scope-radical",
        ] {
            assert!(radical.rules.iter().any(|rule| rule.id == id));
        }
        assert!(minimal.prompt.contains("Change budget (Minimal)"));
        assert!(moderate.prompt.contains("Change budget (Moderate)"));
        assert!(radical.prompt.contains("Change budget (Radical)"));
        assert!(!ChangeBudget::Minimal.prompt().contains('%'));
        assert!(!ChangeBudget::Moderate.prompt().contains('%'));
        assert!(!ChangeBudget::Radical.prompt().contains('%'));
        assert_eq!(change_budget_at(0), ChangeBudget::Minimal);
        assert_eq!(change_budget_at(1), ChangeBudget::Moderate);
        assert_eq!(change_budget_at(2), ChangeBudget::Radical);
        assert_eq!(change_budget_at(99), ChangeBudget::Moderate);
    }

    #[test]
    fn switching_budget_replaces_only_the_budget_rules() {
        let minimal = shorten_contract().with_budget(ChangeBudget::Minimal);
        let radical = minimal.with_budget(ChangeBudget::Radical);
        assert!(
            !radical
                .rules
                .iter()
                .any(|rule| rule.id == "sentence-structure")
        );
        assert!(
            radical
                .rules
                .iter()
                .any(|rule| rule.id == "paragraph-reordering")
        );
        assert!(!radical.prompt.contains("Change budget (Minimal)"));
        assert!(radical.prompt.contains("Change budget (Radical)"));
        assert_eq!(radical.rules.len(), 10);
    }

    #[test]
    fn budget_report_round_trips_and_old_reports_default_to_none() {
        let contract = shorten_contract().with_budget(ChangeBudget::Minimal);
        let report = validate(&contract, "Value 1", "Value");
        assert_eq!(report.budget, Some(ChangeBudget::Minimal));
        assert!(report.rules.iter().any(|rule| {
            rule.rule_id == "sentence-structure" && rule.status == RuleStatus::IntentNotVerified
        }));
        let encoded = serde_json::to_string(&report).unwrap();
        let decoded: ContractReport = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, report);

        let mut old_value = serde_json::to_value(&report).unwrap();
        old_value.as_object_mut().unwrap().remove("budget");
        let old: ContractReport = serde_json::from_value(old_value).unwrap();
        assert_eq!(old.budget, None);
    }

    #[test]
    fn every_intent_action_resolves_to_a_contract() {
        let expected = [
            (
                "make-precise",
                "Make precise",
                "precision-improved",
                "more precise",
            ),
            ("soften", "Soften", "softened-tone", "Soften harsh"),
            (
                "make-concrete",
                "Make concrete",
                "concreteness-improved",
                "more concrete",
            ),
            (
                "strengthen-reasoning",
                "Strengthen reasoning",
                "reasoning-strengthened",
                "Strengthen the reasoning",
            ),
            (
                "question-claim",
                "Question claim",
                "claim-questioned",
                "Question the central claim",
            ),
            (
                "shorten-without-loss",
                "Shorten without losing information",
                "information-preserved",
                "without losing core information",
            ),
            (
                "sentence-structure-only",
                "Change sentence structure only",
                "sentence-structure-only",
                "Change only the sentence structure",
            ),
            (
                "add-counterargument",
                "Add counterargument",
                "counterargument-added",
                "Add a clearly labeled counterargument",
            ),
        ];
        let actions = intent_contracts();
        let menu_choices = intent_menu_choices();
        assert_eq!(actions.len(), expected.len());
        assert_eq!(menu_choices.len(), expected.len());
        for (index, (contract, expected)) in actions.iter().zip(expected).enumerate() {
            let (expected_id, expected_name, action_rule_id, prompt_fragment) = expected;
            assert_eq!(contract.id, expected_id);
            assert_eq!(contract.name, expected_name);
            assert!(contract.prompt.contains(prompt_fragment));
            for protected_id in [
                "numbers-verbatim",
                "proper-names-verbatim",
                "quotes-verbatim",
            ] {
                assert!(contract.rules.iter().any(|rule| rule.id == protected_id));
            }
            let action_rule = contract
                .rules
                .iter()
                .find(|rule| rule.id == action_rule_id)
                .unwrap();
            assert_eq!(action_rule.kind, RuleKind::ActionIntent);
            let report = validate(contract, "Value 1", "Value");
            let result = report
                .rules
                .iter()
                .find(|result| result.rule_id == action_rule.id)
                .unwrap();
            assert_eq!(result.status, RuleStatus::IntentNotVerified);
            assert_eq!(contract_at(index + 2).unwrap().id, contract.id);
            assert_eq!(menu_choices[index].0, index + 2);
            assert_eq!(menu_choices[index].1.id, contract.id);
        }
        assert!(
            !actions[1]
                .rules
                .iter()
                .any(|rule| rule.id == "tone-preserved")
        );
        assert!(
            !actions[7]
                .rules
                .iter()
                .any(|rule| rule.id == "no-new-claims")
        );
        let budgeted_counterargument = actions[7].clone().with_budget(ChangeBudget::Minimal);
        assert!(
            !budgeted_counterargument
                .rules
                .iter()
                .any(|rule| rule.id == "no-new-claims")
        );
        assert!(
            budgeted_counterargument
                .rules
                .iter()
                .any(|rule| rule.id == "paragraph-order")
        );
    }

    #[test]
    fn complete_budget_rule_sets_keep_the_standard_prompt() {
        for budget in ChangeBudget::ALL {
            let contract = shorten_contract().with_budget(budget);
            assert!(contract.prompt.ends_with(budget.prompt()));
        }
    }

    #[test]
    fn action_budgets_keep_prompt_and_rules_compatible() {
        for action in intent_contracts() {
            for budget in ChangeBudget::ALL {
                let contract = action.with_budget(budget);
                let budget_prompt = contract.budget_prompt(budget);
                assert!(contract.prompt.ends_with(&budget_prompt));
                if budget == ChangeBudget::Minimal {
                    if action.action_precedes_minimal_scope() {
                        assert!(!budget_prompt.contains("only corrections"));
                        assert!(budget_prompt.contains("requested action"));
                    } else {
                        assert!(budget_prompt.contains("only corrections"));
                    }
                }
                for protected_id in [
                    "numbers-verbatim",
                    "proper-names-verbatim",
                    "quotes-verbatim",
                ] {
                    assert!(contract.rules.iter().any(|rule| rule.id == protected_id));
                }
                if action.id == "sentence-structure-only" && budget == ChangeBudget::Minimal {
                    assert!(
                        !contract
                            .rules
                            .iter()
                            .any(|rule| rule.id == "sentence-structure")
                    );
                    assert!(!budget_prompt.contains("sentence structure"));
                }
                if action.id == "question-claim" {
                    assert!(!budget_prompt.contains("core meaning"));
                    assert!(!budget_prompt.contains("core statements"));
                }
            }
        }
    }

    #[test]
    fn action_budget_switching_does_not_leave_a_stale_scope_clause() {
        for action in intent_contracts() {
            let contract = action
                .with_budget(ChangeBudget::Minimal)
                .with_budget(ChangeBudget::Radical)
                .with_budget(ChangeBudget::Minimal);
            let budget_prompt = contract.budget_prompt(ChangeBudget::Minimal);
            assert!(contract.prompt.ends_with(&budget_prompt));
            assert!(!contract.prompt.contains("Change budget (Radical):"));
            if action.action_precedes_minimal_scope() {
                assert!(!budget_prompt.contains("only corrections"));
            }
        }
    }

    #[test]
    fn shorten_without_loss_requires_a_mechanical_reduction() {
        let contract = intent_contracts()
            .into_iter()
            .find(|contract| contract.id == "shorten-without-loss")
            .unwrap();
        for (replacement, expected) in [
            ("one two", RuleStatus::Passed),
            ("one two three", RuleStatus::Violated),
            ("one two three four", RuleStatus::Violated),
        ] {
            let report = validate(&contract, "one two three", replacement);
            assert_eq!(rule_result(&report, "length-reduced").status, expected);
        }
    }

    #[test]
    fn contract_choices_have_a_stable_none_offset() {
        assert!(contract_at(0).is_none());
        assert_eq!(contract_at(1).unwrap().id, "shorten-25");
        assert_eq!(contract_at(2).unwrap().id, "make-precise");
        assert!(contract_at(99).is_none());
        assert_eq!(contract_choices().len(), 9);
    }
}
