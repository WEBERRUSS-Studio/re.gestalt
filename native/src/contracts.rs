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

    /// The complete rule set represented by the UX label.
    pub fn rules(self) -> Vec<Rule> {
        let mut rules = Self::common_rules();
        rules.extend(self.specific_rules());
        rules
    }
}

impl Contract {
    /// Apply a budget to the contract's existing prompt and validator rules.
    /// Existing action rules are retained; switching budgets replaces only
    /// the previous budget's specific rules and prompt suffix.
    pub fn with_budget(&self, budget: ChangeBudget) -> Contract {
        let mut contract = self.clone();
        if let Some(previous) = self.budget {
            let previous_rules = previous.specific_rules();
            contract.rules.retain(|rule| {
                !previous_rules
                    .iter()
                    .any(|previous_rule| previous_rule.id == rule.id)
            });
            let previous_prompt = previous.prompt();
            let suffix = format!("\n\n{previous_prompt}");
            if let Some(base) = contract.prompt.strip_suffix(&suffix) {
                contract.prompt = base.to_string();
            } else if contract.prompt == previous_prompt {
                contract.prompt.clear();
            }
        }
        contract.budget = Some(budget);
        for rule in budget.rules() {
            if !contract.rules.iter().any(|existing| existing.id == rule.id) {
                contract.rules.push(rule);
            }
        }
        if contract.prompt.trim().is_empty() {
            contract.prompt = budget.prompt().to_string();
        } else {
            contract.prompt = format!("{}\n\n{}", contract.prompt.trim_end(), budget.prompt());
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// The handoff section 2 F shorten example: shorten by approximately 25%
/// while preserving protected content and semantic intentions. The length
/// tolerance is an implementation choice for the word "approximately";
/// it is a length check, never a claim about semantic distance.
pub fn shorten_contract() -> Contract {
    Contract {
        id: "shorten-25".to_string(),
        name: i18n::msgid("Shorten (~25%)").to_string(),
        prompt: "Shorten the selected text by approximately 25 percent. Preserve all core statements. Keep numbers, proper names and quoted passages verbatim. Do not add new claims. Keep the original tone.".to_string(),
        rules: vec![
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
            rule(
                "length-target",
                "Length target met",
                RuleKind::LengthTarget {
                    target_ratio: 0.75,
                    tolerance: 0.05,
                },
            ),
            rule(
                "core-statements",
                "Core statements preserved",
                RuleKind::CoreStatementsPreserved,
            ),
            rule(
                "no-new-claims",
                "No new claims",
                RuleKind::NoNewClaims,
            ),
            rule(
                "tone-preserved",
                "Tone preserved",
                RuleKind::TonePreserved,
            ),
        ],
        budget: None,
    }
}

/// The contract choices shown by the editor. Index 0 in the UI is the
/// explicit None choice; this function starts at index 1.
pub fn contract_at(index: usize) -> Option<Contract> {
    index
        .checked_sub(1)
        .and_then(|choice| contract_choices().get(choice).cloned())
}

pub fn contract_choices() -> Vec<Contract> {
    vec![shorten_contract()]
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
    fn contract_choices_have_a_stable_none_offset() {
        assert!(contract_at(0).is_none());
        assert_eq!(contract_at(1).unwrap().id, "shorten-25");
        assert!(contract_at(99).is_none());
        assert_eq!(contract_choices().len(), 1);
    }
}
