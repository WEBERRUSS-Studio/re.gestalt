// diff_review.rs — granular, explicit review of one replacement.
//
// The editor already computes line hunks and word spans for display. This
// module adds the missing decision layer: character-level changes with exact
// source ranges and a per-change decision. It never touches a TextBuffer.
// Pending and rejected changes keep the original text; only Accepted changes
// use the replacement when the user chooses to apply the review.

use serde::{Deserialize, Serialize};

/// The user's decision for one granular change. Pending is not approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeDecision {
    Pending,
    Accepted,
    Rejected,
}

/// One contiguous changed run in the original and replacement strings.
/// All offsets are Unicode scalar character offsets, not UTF-8 bytes and not
/// GTK widget offsets. The strings reconstruct those ranges exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewChange {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
    pub old: String,
    pub new: String,
    pub decision: ChangeDecision,
}

impl ReviewChange {
    fn pending(old_start: usize, new_start: usize) -> Self {
        Self {
            old_start,
            old_end: old_start,
            new_start,
            new_end: new_start,
            old: String::new(),
            new: String::new(),
            decision: ChangeDecision::Pending,
        }
    }
}

/// A complete old/new pair plus its independent review decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReview {
    pub old: String,
    pub new: String,
    pub changes: Vec<ReviewChange>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovedReplacement {
    pub text: String,
    pub partial: bool,
    pub contract_report: Option<crate::contracts::ContractReport>,
}

fn flush_change(current: &mut Option<ReviewChange>, changes: &mut Vec<ReviewChange>) {
    if let Some(change) = current.take() {
        changes.push(change);
    }
}

/// Build contiguous character changes. Adjacent delete/insert operations are
/// one replacement run; an equal run closes it. This keeps decisions useful
/// without exposing every individual character as a separate row.
fn build_changes(old: &str, new: &str) -> Vec<ReviewChange> {
    use similar::{ChangeTag, TextDiff};

    let diff = TextDiff::from_chars(old, new);
    let mut changes = Vec::new();
    let mut current: Option<ReviewChange> = None;
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;

    for change in diff.iter_all_changes() {
        let value = change.value();
        let len = value.chars().count();
        match change.tag() {
            ChangeTag::Equal => {
                flush_change(&mut current, &mut changes);
                old_pos += len;
                new_pos += len;
            }
            ChangeTag::Delete => {
                if current.is_none() {
                    current = Some(ReviewChange::pending(old_pos, new_pos));
                }
                old_pos += len;
                let current = current.as_mut().expect("change started above");
                current.old.push_str(value);
                current.old_end = old_pos;
            }
            ChangeTag::Insert => {
                if current.is_none() {
                    current = Some(ReviewChange::pending(old_pos, new_pos));
                }
                new_pos += len;
                let current = current.as_mut().expect("change started above");
                current.new.push_str(value);
                current.new_end = new_pos;
            }
        }
    }
    flush_change(&mut current, &mut changes);
    changes
}

fn char_slice(chars: &[char], start: usize, end: usize) -> Result<String, String> {
    if start > end || end > chars.len() {
        return Err("A diff range is outside its source text".to_string());
    }
    Ok(chars[start..end].iter().collect())
}

impl DiffReview {
    pub fn new(old: &str, new: &str) -> Self {
        Self {
            old: old.to_string(),
            new: new.to_string(),
            changes: build_changes(old, new),
        }
    }

    /// Change one decision without rebuilding the diff. Indices are stable for
    /// the lifetime of this immutable review; the editor drops the review when
    /// the proposal is resolved.
    pub fn set_decision(&mut self, index: usize, decision: ChangeDecision) -> bool {
        let Some(change) = self.changes.get_mut(index) else {
            return false;
        };
        change.decision = decision;
        true
    }

    /// `(accepted, rejected, pending)` counts for the review header.
    pub fn counts(&self) -> (usize, usize, usize) {
        self.changes.iter().fold(
            (0, 0, 0),
            |(accepted, rejected, pending), change| match change.decision {
                ChangeDecision::Accepted => (accepted + 1, rejected, pending),
                ChangeDecision::Rejected => (accepted, rejected + 1, pending),
                ChangeDecision::Pending => (accepted, rejected, pending + 1),
            },
        )
    }

    /// Produce the replacement for the selected source using only accepted
    /// changes. Pending and rejected changes deliberately retain `old` text.
    /// The validation also protects callers from hand-edited or damaged review
    /// data: every range must still reconstruct its stored strings.
    pub fn approved_replacement(&self) -> Result<String, String> {
        let old_chars: Vec<char> = self.old.chars().collect();
        let new_chars: Vec<char> = self.new.chars().collect();
        let mut output = String::new();
        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;

        for change in &self.changes {
            if change.old_start < old_cursor || change.new_start < new_cursor {
                return Err("Diff changes overlap or are out of order".to_string());
            }
            let old_text = char_slice(&old_chars, change.old_start, change.old_end)?;
            let new_text = char_slice(&new_chars, change.new_start, change.new_end)?;
            if old_text != change.old || new_text != change.new {
                return Err("A diff range no longer matches its text".to_string());
            }
            output.push_str(&char_slice(&old_chars, old_cursor, change.old_start)?);
            match change.decision {
                ChangeDecision::Accepted => output.push_str(&new_text),
                ChangeDecision::Rejected | ChangeDecision::Pending => output.push_str(&old_text),
            }
            old_cursor = change.old_end;
            new_cursor = change.new_end;
        }
        output.push_str(&char_slice(&old_chars, old_cursor, old_chars.len())?);
        Ok(output)
    }

    /// Reconstruct the exact approved subset and validate that subset, rather
    /// than reusing the full model proposal's report. `partial` is true when
    /// at least one change was rejected or left pending.
    pub fn approved_with_contract_report(
        &self,
        contract: Option<&crate::contracts::Contract>,
    ) -> Result<ApprovedReplacement, String> {
        let text = self.approved_replacement()?;
        let (_, rejected, pending) = self.counts();
        let partial = rejected > 0 || pending > 0;
        let contract_report =
            contract.map(|contract| crate::contracts::validate(contract, &self.old, &text));
        Ok(ApprovedReplacement {
            text,
            partial,
            contract_report,
        })
    }

    /// Apply this review to one character range of a complete document. The
    /// selected source must match the review exactly; otherwise the caller gets
    /// an error instead of a splice into shifted or edited text.
    pub fn apply_approved_to_document(
        &self,
        document: &str,
        start: usize,
        end: usize,
    ) -> Result<String, String> {
        let document_chars: Vec<char> = document.chars().collect();
        if start > end || end > document_chars.len() {
            return Err("The proposal range is outside the document".to_string());
        }
        let selected: String = document_chars[start..end].iter().collect();
        if selected != self.old {
            return Err("The source changed — review the proposal again".to_string());
        }
        let replacement = self.approved_replacement()?;
        let mut output = String::with_capacity(document.len() + replacement.len());
        output.extend(document_chars[..start].iter());
        output.push_str(&replacement);
        output.extend(document_chars[end..].iter());
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_ranges_reconstruct_unicode_text() {
        let review = DiffReview::new("α cat café", "α dog café!");
        assert!(!review.changes.is_empty());
        let old_chars: Vec<char> = review.old.chars().collect();
        let new_chars: Vec<char> = review.new.chars().collect();
        for change in &review.changes {
            assert_eq!(
                old_chars[change.old_start..change.old_end]
                    .iter()
                    .collect::<String>(),
                change.old
            );
            assert_eq!(
                new_chars[change.new_start..change.new_end]
                    .iter()
                    .collect::<String>(),
                change.new
            );
        }
    }

    #[test]
    fn only_accepted_changes_use_the_replacement() {
        let mut review = DiffReview::new("a b c", "a x c y");
        assert_eq!(review.changes.len(), 2);
        assert!(review.set_decision(0, ChangeDecision::Accepted));
        assert!(review.set_decision(1, ChangeDecision::Rejected));
        assert_eq!(review.approved_replacement().unwrap(), "a x c");
        assert_eq!(review.counts(), (1, 1, 0));

        assert!(review.set_decision(1, ChangeDecision::Pending));
        assert_eq!(review.approved_replacement().unwrap(), "a x c");
        assert_eq!(review.counts(), (1, 0, 1));
    }

    #[test]
    fn accepting_every_change_reproduces_the_full_replacement() {
        let mut review = DiffReview::new("one two three", "1 2 3");
        for index in 0..review.changes.len() {
            assert!(review.set_decision(index, ChangeDecision::Accepted));
        }
        assert_eq!(review.approved_replacement().unwrap(), review.new);
    }

    #[test]
    fn rejecting_every_change_preserves_the_source() {
        let mut review = DiffReview::new("one two three", "1 2 3");
        for index in 0..review.changes.len() {
            assert!(review.set_decision(index, ChangeDecision::Rejected));
        }
        assert_eq!(review.approved_replacement().unwrap(), review.old);
    }

    #[test]
    fn document_application_uses_character_offsets_and_checks_source() {
        let mut review = DiffReview::new("one two", "1 2");
        for index in 0..review.changes.len() {
            review.set_decision(index, ChangeDecision::Accepted);
        }
        assert_eq!(
            review
                .apply_approved_to_document("α one two ω", 2, 9)
                .unwrap(),
            "α 1 2 ω"
        );
        assert!(
            review
                .apply_approved_to_document("α one two ω", 0, 9)
                .is_err()
        );
        assert!(
            review
                .apply_approved_to_document("α one two ω", 2, 99)
                .is_err()
        );
    }

    #[test]
    fn approved_subset_revalidates_the_contract_report() {
        let mut review = DiffReview::new("a b c", "a x c y");
        review.set_decision(0, ChangeDecision::Accepted);
        review.set_decision(1, ChangeDecision::Rejected);
        let contract = crate::contracts::contract_at(1).unwrap();
        let approved = review
            .approved_with_contract_report(Some(&contract))
            .unwrap();
        assert!(approved.partial);
        assert_eq!(approved.text, "a x c");
        let report = approved.contract_report.unwrap();
        assert!(
            report
                .rules
                .iter()
                .any(|rule| rule.rule_id == "length-target")
        );
        assert!(
            report
                .rules
                .iter()
                .all(|rule| rule.rule_id != "protected-protected-0")
        );
    }

    #[test]
    fn invalid_decision_index_is_a_no_op() {
        let mut review = DiffReview::new("old", "new");
        assert!(!review.set_decision(99, ChangeDecision::Accepted));
        assert_eq!(review.counts(), (0, 0, 1));
    }
}
