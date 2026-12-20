// styleguide.rs — reverse-styleguide suggestions from an explicit AI draft /
// manual edit pair (AW-B10).
//
// This module owns only the dedicated before/after contract and its validated
// suggestions. It never reads or writes a style profile. Applying a suggestion
// is a separate editor action after the user has seen the pair and the result.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StyleguideRule {
    Tone {
        instruction: String,
    },
    Taboo {
        word: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        replacement: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiDraftSnapshot {
    pub tab_id: u64,
    pub proposal_id: String,
    pub source: String,
    pub replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualEditSnapshot {
    pub tab_id: u64,
    pub text: String,
}

/// A pair is usable only after both sides have explicit provenance. The
/// revision travels with the pair so late suggestions and Apply actions cannot
/// cross from one pair into another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleguidePair {
    pub before: AiDraftSnapshot,
    pub after: ManualEditSnapshot,
    pub revision: u64,
}

#[derive(Debug, Clone, Default)]
pub struct StyleguideState {
    pub ai_draft: Option<AiDraftSnapshot>,
    pub manual_edit: Option<ManualEditSnapshot>,
    pub revision: u64,
    pub suggestions: Vec<StyleguideRule>,
    pub suggestion_pair: Option<StyleguidePair>,
}

impl StyleguideState {
    /// Clearing suggestions also advances the pair epoch. This is important
    /// after Apply or a UI reset: a late response for the old pair must not
    /// recreate suggestions that the user just dismissed.
    pub fn clear_suggestions(&mut self) {
        self.suggestions.clear();
        self.suggestion_pair = None;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn confirm_ai_draft(&mut self, snapshot: AiDraftSnapshot) {
        self.ai_draft = Some(snapshot);
        // A new before-side provenance invalidates the old after-side
        // confirmation. The user must explicitly confirm the manual edit for
        // this new pair, even if the old after text is still visible.
        self.manual_edit = None;
        self.clear_suggestions();
    }

    pub fn confirm_manual_edit(&mut self, snapshot: ManualEditSnapshot) {
        self.manual_edit = Some(snapshot);
        self.clear_suggestions();
    }

    /// Typing in the dedicated manual-edit view withdraws confirmation until
    /// the user explicitly confirms the new text again.
    pub fn note_manual_edit(&mut self) {
        self.manual_edit = None;
        self.clear_suggestions();
    }

    pub fn pair(&self) -> Result<StyleguidePair, String> {
        let before = self
            .ai_draft
            .clone()
            .ok_or_else(|| "Capture a validated AI draft first".to_string())?;
        let after = self
            .manual_edit
            .clone()
            .ok_or_else(|| "Confirm the manual edit first".to_string())?;
        if before.tab_id != after.tab_id {
            return Err("The before/after pair belongs to different documents".to_string());
        }
        validate_pair(&before.replacement, &after.text)?;
        Ok(StyleguidePair {
            before,
            after,
            revision: self.revision,
        })
    }

    /// Start a new analysis round: old suggestions are cleared immediately and
    /// the returned pair carries the new epoch for late-result rejection.
    pub fn begin_request(&mut self) -> Result<StyleguidePair, String> {
        self.clear_suggestions();
        self.pair()
    }

    pub fn accept_suggestions(&mut self, pair: StyleguidePair, rules: Vec<StyleguideRule>) -> bool {
        if self.pair().ok().as_ref() != Some(&pair) || rules.is_empty() {
            return false;
        }
        self.suggestions = rules;
        self.suggestion_pair = Some(pair);
        true
    }

    pub fn suggestions_current(&self) -> bool {
        !self.suggestions.is_empty()
            && self.suggestion_pair.is_some()
            && self.pair().ok().as_ref() == self.suggestion_pair.as_ref()
    }

    pub fn current_suggestion(&self, rule: &StyleguideRule) -> bool {
        self.suggestions_current() && self.suggestions.contains(rule)
    }

    /// A document edit withdraws both provenance snapshots for that tab. The
    /// manual view may remain visible, but it is no longer a confirmed pair.
    pub fn invalidate_for_document(&mut self, tab_id: u64) -> bool {
        let belongs_to_tab = self
            .ai_draft
            .as_ref()
            .is_some_and(|draft| draft.tab_id == tab_id)
            || self
                .manual_edit
                .as_ref()
                .is_some_and(|edit| edit.tab_id == tab_id);
        if !belongs_to_tab {
            return false;
        }
        self.ai_draft = None;
        self.manual_edit = None;
        self.clear_suggestions();
        true
    }

    /// A tab switch withdraws the pair; the widgets may still show text, but it
    /// is no longer confirmed for the incoming document.
    pub fn invalidate_for_tab_switch(&mut self, current_tab_id: Option<u64>) -> bool {
        let belongs_elsewhere = self
            .ai_draft
            .as_ref()
            .is_some_and(|draft| Some(draft.tab_id) != current_tab_id)
            || self
                .manual_edit
                .as_ref()
                .is_some_and(|edit| Some(edit.tab_id) != current_tab_id);
        if !belongs_elsewhere {
            return false;
        }
        self.ai_draft = None;
        self.manual_edit = None;
        self.clear_suggestions();
        true
    }
}

fn nonempty(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        Err("Styleguide suggestions cannot be empty".to_string())
    } else {
        Ok(value.to_string())
    }
}

fn optional_nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn normalize(rule: StyleguideRule) -> Result<StyleguideRule, String> {
    match rule {
        StyleguideRule::Tone { instruction } => Ok(StyleguideRule::Tone {
            instruction: nonempty(&instruction)?,
        }),
        StyleguideRule::Taboo {
            word,
            reason,
            replacement,
        } => Ok(StyleguideRule::Taboo {
            word: nonempty(&word)?,
            reason: optional_nonempty(reason),
            replacement: optional_nonempty(replacement),
        }),
    }
}

pub fn validate_pair(before: &str, after: &str) -> Result<(), String> {
    if before.trim().is_empty() || after.trim().is_empty() {
        return Err("Reverse styleguide requires non-empty before and after text".to_string());
    }
    if before == after {
        return Err("Reverse styleguide requires an actual before/after difference".to_string());
    }
    Ok(())
}

/// Parse a JSON array or `{"suggestions": [...]}` response. Malformed,
/// empty and out-of-contract suggestions fail closed; no suggestion is
/// inferred from a prose answer.
pub fn parse_suggestions(raw: &str) -> Result<Vec<StyleguideRule>, String> {
    let cleaned = crate::ai::strip_thinking_tags(raw);
    for candidate in crate::ai::json_candidates(&cleaned) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&candidate) else {
            continue;
        };
        let value = value.get("suggestions").cloned().unwrap_or(value);
        let Ok(rules) = serde_json::from_value::<Vec<StyleguideRule>>(value) else {
            continue;
        };
        if rules.is_empty() || rules.len() > 12 {
            return Err(
                "Styleguide response must contain from 1 through 12 suggestions".to_string(),
            );
        }
        let rules = rules
            .into_iter()
            .map(normalize)
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(rules);
    }
    Err("Invalid styleguide response: expected a suggestions array".to_string())
}

/// The request is deliberately independent of active writing controls. The
/// pair is data, not a transformation instruction and not a document write.
pub fn messages(before: &str, after: &str) -> Result<Vec<(String, String)>, String> {
    validate_pair(before, after)?;
    let system = "You analyze the difference between an AI draft (before) and a manual edit (after). Return only one JSON object with a suggestions array. Each suggestion must be either {\"kind\":\"tone\",\"instruction\":\"...\"} or {\"kind\":\"taboo\",\"word\":\"...\",\"reason\":\"...\",\"replacement\":\"...\"}. Suggest at most 12 concrete reusable style rules. Do not edit either text and do not claim verified access to the model's internal reasoning.";
    let user = format!(
        "AI draft (before):\n---\n{before}\n---\nManual edit (after):\n---\n{after}\n---\nReturn the JSON object only."
    );
    Ok(vec![
        ("system".to_string(), system.to_string()),
        ("user".to_string(), user),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(tab_id: u64, replacement: &str) -> AiDraftSnapshot {
        AiDraftSnapshot {
            tab_id,
            proposal_id: "proposal-1".to_string(),
            source: "original".to_string(),
            replacement: replacement.to_string(),
        }
    }

    fn manual(tab_id: u64, text: &str) -> ManualEditSnapshot {
        ManualEditSnapshot {
            tab_id,
            text: text.to_string(),
        }
    }

    #[test]
    fn pair_requires_explicit_provenance_and_invalidates_on_edit() {
        let mut state = StyleguideState::default();
        assert!(state.pair().is_err());
        state.confirm_ai_draft(draft(4, "AI draft"));
        assert!(state.pair().is_err());
        state.confirm_manual_edit(manual(4, "Manual edit"));
        let pair = state.begin_request().unwrap();
        assert!(state.accept_suggestions(
            pair.clone(),
            vec![StyleguideRule::Tone {
                instruction: "Be concise.".to_string(),
            }],
        ));
        assert!(state.suggestions_current());

        state.note_manual_edit();
        assert!(!state.suggestions_current());
        assert!(state.pair().is_err());
        assert!(!state.accept_suggestions(
            pair,
            vec![StyleguideRule::Tone {
                instruction: "Be concise.".to_string(),
            }]
        ));
    }

    #[test]
    fn new_request_and_document_edits_reject_late_rules_and_apply() {
        let mut state = StyleguideState::default();
        state.confirm_ai_draft(draft(4, "AI draft"));
        state.confirm_manual_edit(manual(4, "Manual edit"));
        let first = state.begin_request().unwrap();
        let rule = StyleguideRule::Tone {
            instruction: "Be concise.".to_string(),
        };
        assert!(state.accept_suggestions(first.clone(), vec![rule.clone()]));
        assert!(state.current_suggestion(&rule));
        let second = state.begin_request().unwrap();
        assert!(!state.accept_suggestions(first, vec![rule.clone()]));
        assert!(!state.suggestions_current());
        assert!(state.accept_suggestions(second, vec![rule.clone()]));
        assert!(state.invalidate_for_document(4));
        assert!(!state.current_suggestion(&rule));
        assert!(state.pair().is_err());
    }

    #[test]
    fn recapturing_the_draft_requires_a_new_manual_confirmation() {
        let mut state = StyleguideState::default();
        state.confirm_ai_draft(draft(4, "first AI draft"));
        state.confirm_manual_edit(manual(4, "first manual edit"));
        let first = state.begin_request().unwrap();
        let rule = StyleguideRule::Tone {
            instruction: "Be concise.".to_string(),
        };
        assert!(state.accept_suggestions(first.clone(), vec![rule.clone()]));

        state.confirm_ai_draft(draft(4, "second AI draft"));
        assert!(state.manual_edit.is_none());
        assert!(state.pair().is_err());
        assert!(!state.accept_suggestions(first, vec![rule.clone()]));

        state.confirm_manual_edit(manual(4, "second manual edit"));
        let second = state.begin_request().unwrap();
        assert!(state.accept_suggestions(second, vec![rule.clone()]));
        let dismissed_pair = state.pair().unwrap();
        state.clear_suggestions();
        assert!(!state.suggestions_current());
        assert!(!state.accept_suggestions(dismissed_pair, vec![rule]));
    }

    #[test]
    fn arbitrary_or_cross_document_pairs_fail_closed() {
        let mut state = StyleguideState::default();
        state.confirm_ai_draft(draft(4, ""));
        state.confirm_manual_edit(manual(4, "Manual edit"));
        assert!(state.pair().is_err());

        let mut state = StyleguideState::default();
        state.confirm_ai_draft(draft(4, "AI draft"));
        state.confirm_manual_edit(manual(9, "Manual edit"));
        assert!(state.pair().is_err());
        assert!(state.invalidate_for_tab_switch(Some(4)));
        assert!(state.pair().is_err());
    }

    #[test]
    fn pair_requires_two_nonempty_distinct_versions() {
        assert!(validate_pair("draft", "manual").is_ok());
        assert!(validate_pair("", "manual").is_err());
        assert!(validate_pair("draft", "  ").is_err());
        assert!(validate_pair("same", "same").is_err());
    }

    #[test]
    fn parses_and_normalizes_tone_and_taboo_suggestions() {
        let rules = parse_suggestions(
            r#"{"suggestions":[{"kind":"tone","instruction":" Use concrete examples. "},{"kind":"taboo","word":" must ","reason":" categorical ","replacement":" should "}]}"#,
        )
        .unwrap();
        assert_eq!(
            rules,
            vec![
                StyleguideRule::Tone {
                    instruction: "Use concrete examples.".to_string()
                },
                StyleguideRule::Taboo {
                    word: "must".to_string(),
                    reason: Some("categorical".to_string()),
                    replacement: Some("should".to_string()),
                },
            ]
        );
        let array = parse_suggestions(r#"[{"kind":"tone","instruction":"Be concise."}]"#).unwrap();
        assert_eq!(array.len(), 1);
    }

    #[test]
    fn malformed_or_empty_suggestions_fail_closed() {
        assert!(parse_suggestions("not json").is_err());
        assert!(parse_suggestions(r#"{"suggestions":[]}"#).is_err());
        assert!(parse_suggestions(r#"[{"kind":"tone","instruction":" "}]"#).is_err());
        assert!(parse_suggestions(r#"[{"kind":"taboo","word":""}]"#).is_err());
    }

    #[test]
    fn messages_carry_the_explicit_pair_without_style_controls() {
        let request_messages = messages("AI draft", "Manual edit").unwrap();
        assert_eq!(request_messages.len(), 2);
        assert!(request_messages[0].1.contains("suggestions"));
        assert!(request_messages[1].1.contains("AI draft (before)"));
        assert!(request_messages[1].1.contains("Manual edit (after)"));
        assert!(!request_messages[0].1.contains("Writing controls"));
        assert!(messages("same", "same").is_err());
    }
}
