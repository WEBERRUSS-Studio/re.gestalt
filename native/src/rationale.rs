// rationale.rs - persisted, read-only explanation records for document writes.
//
// A rationale belongs to a graph revision, not to a raw provider request. It
// records the user's source and decision, the actual rule results, optional
// model explanation, and complete before/after snapshots. No request body or
// provider payload is needed to reconstruct or inspect that record.

use serde::{Deserialize, Serialize};

use crate::contracts::RuleResult;
use crate::document_graph::DocumentGraph;

/// Model text is an explanation, never proof of the model's reasoning.
pub const MODEL_EXPLANATION_CAVEAT: &str = "Model explanation \u{2014} not verified reasoning";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RationaleSource {
    Proposal,
    Plan,
    StashedFragment,
    ConversationAnswer,
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RationaleDecision {
    Accepted,
    PartiallyAccepted,
    PlanApplied,
    Inserted,
    Rollback,
}

/// The durable reason for one actual document revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rationale {
    /// Stable identity of the proposal, plan, stash entry or rollback source.
    pub source_id: String,
    /// The source kind is stable data; the UI translates its label.
    pub source: RationaleSource,
    /// The user's instruction or the explicit action that caused the write.
    pub instruction: String,
    /// The user decision is separate from rule status and model text.
    pub decision: RationaleDecision,
    pub rules: Vec<RuleResult>,
    /// Optional provider text, always presented with the caveat above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_explanation: Option<String>,
    /// Complete source snapshots; these are inspection data, never editable
    /// proposal input.
    pub before: String,
    pub after: String,
}

impl Rationale {
    pub fn new(
        source_id: impl Into<String>,
        source: RationaleSource,
        instruction: impl Into<String>,
        decision: RationaleDecision,
        rules: Vec<RuleResult>,
        before: impl Into<String>,
        after: impl Into<String>,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            source,
            instruction: instruction.into(),
            decision,
            rules,
            model_explanation: None,
            before: before.into(),
            after: after.into(),
        }
    }

    /// Attach an explicitly supplied explanation. Empty text is not an
    /// explanation and remains absent; no text is generated as a fallback.
    pub fn with_model_explanation(mut self, explanation: impl Into<String>) -> Self {
        let explanation = explanation.into();
        self.model_explanation = (!explanation.trim().is_empty()).then_some(explanation);
        self
    }

    /// A persisted node must describe the text it actually contains. This
    /// check also protects rollback from a damaged or externally edited graph.
    pub fn validate_for_content(&self, content: &str) -> Result<(), String> {
        if self.source_id.trim().is_empty() {
            return Err("A rationale source id cannot be empty".to_string());
        }
        if self.instruction.trim().is_empty() {
            return Err("A rationale instruction cannot be empty".to_string());
        }
        if self.before == self.after {
            return Err("A rationale must describe an actual document change".to_string());
        }
        if self.after != content {
            return Err("The rationale after snapshot does not match the node content".to_string());
        }
        Ok(())
    }
}

/// Prefill only the next explicit revision action. New context comes from the
/// user's entry; it is never recovered from a stored request body.
pub fn revision_prefill(instruction: &str, new_context: &str) -> String {
    let context = new_context.trim();
    if context.is_empty() {
        return instruction.to_string();
    }
    if instruction.is_empty() {
        return format!("Additional context:\n{context}");
    }
    format!("{instruction}\n\nAdditional context:\n{context}")
}

/// A rollback is a new revision, never a mutation of the target or its parents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackPlan {
    pub target_id: String,
    pub content: String,
    pub rationale: Rationale,
}

/// Validate the complete stale-safety contract before returning a rollback
/// plan. Only the current head with matching node/buffer after snapshots can
/// be rolled back, and only when its rationale contains both snapshots.
pub fn plan_rollback(
    graph: &DocumentGraph,
    target_id: &str,
    current_buffer: &str,
    instruction: &str,
) -> Result<RollbackPlan, String> {
    if instruction.trim().is_empty() {
        return Err("A rollback instruction is required".to_string());
    }
    let head = graph
        .latest_revision()
        .ok_or_else(|| "The document has no current revision head".to_string())?;
    let target = graph
        .node(target_id)
        .ok_or_else(|| "The selected revision does not exist".to_string())?;
    if head.id != target.id {
        return Err("Rollback target is not the current revision head".to_string());
    }
    let rationale = target
        .rationale
        .as_ref()
        .ok_or_else(|| "This revision has no rationale for rollback".to_string())?;
    rationale
        .validate_for_content(&target.content)
        .map_err(|error| format!("The target rationale is invalid: {error}"))?;
    if current_buffer != rationale.after {
        return Err("The document changed after this revision".to_string());
    }
    if rationale.before == rationale.after {
        return Err("This revision has no document change to roll back".to_string());
    }
    Ok(RollbackPlan {
        target_id: target.id.clone(),
        content: rationale.before.clone(),
        rationale: Rationale::new(
            target.id.clone(),
            RationaleSource::Rollback,
            instruction,
            RationaleDecision::Rollback,
            rationale.rules.clone(),
            rationale.after.clone(),
            rationale.before.clone(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{RuleResult, RuleStatus};
    use crate::document_graph::{DocumentNode, DocumentNodeKind};

    fn rule() -> RuleResult {
        RuleResult {
            rule_id: "numbers-verbatim".to_string(),
            label: "Numbers preserved".to_string(),
            status: RuleStatus::Violated,
            detail: "Numbers changed".to_string(),
            detail_args: vec![("expected".to_string(), "1".to_string())],
        }
    }

    fn node(id: &str, content: &str, rationale: Option<Rationale>) -> DocumentNode {
        DocumentNode {
            id: id.to_string(),
            title: id.to_string(),
            content: content.to_string(),
            kind: DocumentNodeKind::Revision,
            parents: Vec::new(),
            created_at: 1,
            rationale,
        }
    }

    fn graph_with_revision() -> (DocumentGraph, Rationale) {
        let rationale = Rationale::new(
            "proposal-1",
            RationaleSource::Proposal,
            "Make it shorter",
            RationaleDecision::Accepted,
            vec![rule()],
            "before",
            "after",
        )
        .with_model_explanation("The provider explained the edit");
        let mut graph = DocumentGraph::new("doc:notes.md");
        graph.add_node(node("root", "before", None)).unwrap();
        let mut revision = node("revision-1", "after", Some(rationale.clone()));
        revision.parents = vec!["root".to_string()];
        graph.add_node(revision).unwrap();
        (graph, rationale)
    }

    #[test]
    fn rationale_round_trip_keeps_source_decision_rules_and_snapshots_separate() {
        let (_, rationale) = graph_with_revision();
        let encoded = serde_json::to_string(&rationale).unwrap();
        let decoded: Rationale = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, rationale);
        assert_eq!(decoded.source_id, "proposal-1");
        assert_eq!(decoded.source, RationaleSource::Proposal);
        assert_eq!(decoded.decision, RationaleDecision::Accepted);
        assert_eq!(decoded.rules[0].status, RuleStatus::Violated);
        assert_eq!(decoded.before, "before");
        assert_eq!(decoded.after, "after");
        assert_eq!(
            decoded.model_explanation.as_deref(),
            Some("The provider explained the edit")
        );
        assert!(MODEL_EXPLANATION_CAVEAT.contains("not verified reasoning"));
    }

    #[test]
    fn old_nodes_without_rationale_remain_deserializable() {
        let json = r#"{
            "id":"old",
            "title":"Old",
            "content":"text",
            "kind":"Revision",
            "parents":[],
            "created_at":1
        }"#;
        let node: DocumentNode = serde_json::from_str(json).unwrap();
        assert!(node.rationale.is_none());
    }

    #[test]
    fn empty_model_text_is_not_invented_as_an_explanation() {
        let rationale = Rationale::new(
            "source",
            RationaleSource::Plan,
            "Revise",
            RationaleDecision::PlanApplied,
            Vec::new(),
            "before",
            "after",
        )
        .with_model_explanation("  ");
        assert!(rationale.model_explanation.is_none());
        assert!(
            !serde_json::to_string(&rationale)
                .unwrap()
                .contains("model_explanation")
        );
    }

    #[test]
    fn revision_prefill_uses_only_explicit_new_context() {
        assert_eq!(revision_prefill("Make it shorter", "  "), "Make it shorter");
        assert_eq!(
            revision_prefill("Make it shorter", "Keep the title"),
            "Make it shorter\n\nAdditional context:\nKeep the title"
        );
        assert_eq!(
            revision_prefill("", "Keep the title"),
            "Additional context:\nKeep the title"
        );
    }

    #[test]
    fn rollback_rejects_stale_head_content_buffer_and_noop() {
        let (mut graph, _) = graph_with_revision();
        assert!(plan_rollback(&graph, "missing", "after", "Restore").is_err());
        assert!(plan_rollback(&graph, "revision-1", "changed", "Restore").is_err());
        assert!(plan_rollback(&graph, "revision-1", "after", " ").is_err());
        graph.nodes[1].content = "damaged".to_string();
        assert!(plan_rollback(&graph, "revision-1", "damaged", "Restore").is_err());
        graph.nodes[1].content = "after".to_string();
        graph.add_node(node("later", "later", None)).unwrap();
        assert!(plan_rollback(&graph, "revision-1", "after", "Restore").is_err());

        let (mut noop, _) = graph_with_revision();
        noop.nodes[1].rationale.as_mut().unwrap().before = "after".to_string();
        assert!(plan_rollback(&noop, "revision-1", "after", "Restore").is_err());
    }

    #[test]
    fn rollback_appends_a_new_revision_without_rewriting_lineage() {
        let (mut graph, original) = graph_with_revision();
        let plan = plan_rollback(&graph, "revision-1", "after", "Restore previous text").unwrap();
        assert_eq!(plan.target_id, "revision-1");
        assert_eq!(plan.content, "before");
        assert_eq!(plan.rationale.source, RationaleSource::Rollback);
        assert_eq!(plan.rationale.decision, RationaleDecision::Rollback);
        assert_eq!(plan.rationale.source_id, "revision-1");
        assert_eq!(plan.rationale.before, "after");
        assert_eq!(plan.rationale.after, "before");
        assert_eq!(plan.rationale.rules, original.rules);
        let RollbackPlan {
            target_id,
            content,
            rationale,
        } = plan;
        let rollback = graph
            .append_rollback(
                &target_id,
                "rollback-1",
                "Rollback revision",
                &content,
                rationale,
            )
            .unwrap();
        assert_eq!(rollback.parents, vec!["revision-1".to_string()]);
        assert_eq!(graph.node("revision-1").unwrap().content, "after");
        assert_eq!(graph.nodes.len(), 3);
        assert_eq!(graph.latest_revision().unwrap().id, "rollback-1");
    }

    #[test]
    fn rollback_transaction_rejects_unverified_rule_claims() {
        let (mut graph, _) = graph_with_revision();
        let plan = plan_rollback(&graph, "revision-1", "after", "Restore").unwrap();
        let mut rationale = plan.rationale.clone();
        rationale.rules.clear();
        let error = graph
            .append_rollback(
                &plan.target_id,
                "rollback-1",
                "Rollback revision",
                &plan.content,
                rationale,
            )
            .unwrap_err();
        assert!(error.contains("copied from the target"));
        assert_eq!(graph.nodes.len(), 2);
        assert!(graph.node("rollback-1").is_none());
    }

    #[test]
    fn noop_rationale_is_not_a_document_revision() {
        let rationale = Rationale::new(
            "source",
            RationaleSource::Proposal,
            "Revise",
            RationaleDecision::Accepted,
            Vec::new(),
            "same",
            "same",
        );
        let error = rationale.validate_for_content("same").unwrap_err();
        assert!(error.contains("actual document change"));
    }

    #[test]
    fn rationale_retry_cannot_replace_an_existing_revision() {
        let (mut graph, _) = graph_with_revision();
        let replacement = Rationale::new(
            "proposal-2",
            RationaleSource::Proposal,
            "Replace the revision",
            RationaleDecision::Accepted,
            Vec::new(),
            "after",
            "different",
        );
        let error = graph
            .add_identified_with_rationale(
                "revision-1",
                &["root".to_string()],
                "Replacement",
                "different",
                DocumentNodeKind::Revision,
                Some(replacement),
            )
            .unwrap_err();
        assert!(error.contains("does not match"));
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.node("revision-1").unwrap().content, "after");
    }
}
