// prompt_build.rs — the modular system-prompt assembly (DEC-0058).
//
// One composition point for all three AI shapes (the assistant
// clipboard flow, the edit/plan contracts, the chat turns): the user's
// writing controls — thinking depth/style, presentation, textart, tone,
// taboo words, freeze passages — are managed separately and composed
// into the request in the fixed order of the handoff §3.1:
//
//   1. the depth hint          (only when thinking is enabled; derived
//                               from the DEPTH_MAP level — AW-04)
//   2. the thinking preset     (only when thinking is enabled and != None)
//   3. the presentation preset (when != None)
//   4. textart / tone / taboo-word / freeze instructions
//
// Injection target: the shape's base system prompt (message index 0).
// The hard fallback (`fallback_suffix`) appends `\n[System instruction:
// …]` to the last user message for a shape WITHOUT a system slot — all
// three current shapes HAVE one, so the fallback is a tested safety net
// (DEC-0058), not the live path.
//
// NO-OP FENCE: with nothing selected (the default), `compose_system`
// returns the base prompt byte-identical and `instructions` is empty —
// the request is exactly what it was before this module existed. Every
// later wave (the preset tables, the profile store, the contracts)
// fills slots of `PromptSelections`; none of them may weaken the fence.

use crate::thinking::ThinkingDepth;

/// A taboo word/phrase entry: the word, why it is avoided, and what to
/// use instead (the handoff §2 A "Mission" example). All parts optional
/// except the word itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabooWord {
    /// The word or phrase to avoid.
    pub word: String,
    /// The reason/implication (e.g. "reads top-down").
    pub reason: Option<String>,
    /// The preferred replacement.
    pub replacement: Option<String>,
}

/// The user's writing controls for one request. Every slot is optional;
/// the default (nothing selected) composes to a no-op (DEC-0058). The
/// preset slots carry the preset's PROMPT TEXT (the tables live with the
/// preset waves — AW-04/06 — the assembler stays text-based). The
/// sampling slot is request-body data, not prompt text (AW-05) — it
/// rides here so one selections object describes the whole round.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptSelections {
    /// The thinking toggle (handoff §3.1: gates the depth hint and the
    /// thinking preset — when false, both are skipped regardless of the
    /// slots).
    pub thinking_enabled: bool,
    /// Slot 1 — the DEPTH_MAP level; the depth hint is derived from it
    /// (`ThinkingDepth::hint`), so there is no second source of truth
    /// (AW-04). Meaningful when `thinking_enabled`.
    pub thinking_depth: ThinkingDepth,
    /// Slot 2 — the active THINKING_PRESET prompt (only injected when
    /// thinking is on).
    pub thinking_preset: Option<String>,
    /// Slot 3 — the active PRESENTATION_PRESET prompt.
    pub presentation_preset: Option<String>,
    /// Slot 4 — the active transformation contract's prompt and, later,
    /// its validator rule set (AW-08, DEC-0060).
    pub contract: Option<crate::contracts::Contract>,
    /// Slot 4a — the textart (document type) instruction.
    pub textart: Option<String>,
    /// Slot 4b — the tone instruction.
    pub tone: Option<String>,
    /// Slot 4b-rhetoric — five bipolar dimensions translated into concrete
    /// generation rules (AW-B08). `None` and neutral values are no-ops.
    pub rhetorical: Option<crate::rhetoric::RhetoricalControls>,
    /// Slot 4c — the taboo words (negative constraints).
    pub taboo: Vec<TabooWord>,
    /// Slot 4d — the freeze/anchor passages (kept verbatim). AW-B02 fills
    /// this from validated editor tags; the default remains a no-op.
    pub freeze: Vec<String>,
    /// The sampling preset's parameters (AW-05, DEC-0059): `None` =
    /// `Default` = no overrides — the request body carries exactly the
    /// keys it carried before the feature.
    pub sampling: Option<crate::sampling::SamplingParams>,
    /// Transport-only correlation for the AW-11 inspector. The editor
    /// supplies its stable tab id; the assistant leaves this `None`.
    /// `instructions` deliberately ignores it, so it cannot alter the
    /// composed prompt or any other request field.
    pub request_tab_id: Option<u64>,
}

/// The ordered instruction lines of the selections (handoff §3.1 order).
/// Empty when nothing is selected — the no-op fence's foundation.
pub fn instructions(sel: &PromptSelections) -> Vec<String> {
    let mut out = Vec::new();

    // 1 + 2: the thinking slots — gated by the toggle. The depth hint
    // derives from the DEPTH_MAP level (AW-04); the empty hint
    // (Unlimited) drops through the blank filter.
    if sel.thinking_enabled {
        let hint = sel.thinking_depth.hint();
        if !hint.trim().is_empty() {
            out.push(format!("Reasoning depth: {hint}"));
        }
        if let Some(preset) = sel
            .thinking_preset
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(format!("Thinking style: {preset}"));
        }
    }

    // 3: the presentation slot.
    if let Some(preset) = sel
        .presentation_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(format!("Presentation: {preset}"));
    }

    // 4: textart / tone / taboo / contract / freeze.
    if let Some(textart) = sel
        .textart
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(format!("Document type: {textart}"));
    }
    if let Some(tone) = sel.tone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push(format!("Tone: {tone}"));
    }
    if let Some(controls) = &sel.rhetorical {
        for rule in controls.instructions() {
            out.push(format!("Rhetorical rule: {rule}"));
        }
    }
    for word in &sel.taboo {
        let w = word.word.trim();
        if w.is_empty() {
            continue;
        }
        let mut line = format!("Avoid the word or phrase \"{w}\"");
        if let Some(reason) = word
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            line.push_str(&format!(" — {reason}"));
        }
        if let Some(rep) = word
            .replacement
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            line.push_str(&format!("; use \"{rep}\" instead"));
        }
        out.push(line);
    }
    if let Some(contract) = &sel.contract {
        let prompt = contract.prompt.trim();
        if !prompt.is_empty() {
            out.push(format!("Contract: {prompt}"));
        }
    }
    for passage in &sel.freeze {
        if passage.is_empty() {
            continue;
        }
        // Freeze spans are source text, not a display label. Do not trim
        // leading/trailing whitespace: every marked character is contractual.
        out.push(format!("Keep this passage verbatim: \"{passage}\""));
    }

    out
}

/// Composes the shape's system prompt: the base prompt followed by the
/// ordered instruction block. With nothing selected the base is returned
/// BYTE-IDENTICAL (the no-op fence, DEC-0058 §3).
pub fn compose_system(base: &str, sel: &PromptSelections) -> String {
    let ins = instructions(sel);
    if ins.is_empty() {
        return base.to_string();
    }
    let mut out = base.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("[Writing controls]\n");
    for line in &ins {
        out.push_str("- ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The hard-fallback form (handoff §3.1): `\n[System instruction: …]`
/// for a shape WITHOUT a system slot to inject into. `None` when nothing
/// is selected. All three current shapes have a system message, so this
/// is the tested safety net of DEC-0058 §2, not the live path.
pub fn fallback_suffix(sel: &PromptSelections) -> Option<String> {
    let ins = instructions(sel);
    if ins.is_empty() {
        return None;
    }
    Some(format!("\n[System instruction: {}]", ins.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thinking::ThinkingDepth;

    fn full_sel() -> PromptSelections {
        PromptSelections {
            thinking_enabled: true,
            thinking_depth: ThinkingDepth::Normal,
            thinking_preset: Some("Step by step.".to_string()),
            presentation_preset: Some("Bullet points.".to_string()),
            contract: Some(crate::contracts::shorten_contract()),
            textart: Some("GitHub documentation".to_string()),
            tone: Some("Diplomatic".to_string()),
            rhetorical: None,
            taboo: vec![TabooWord {
                word: "mission".to_string(),
                reason: Some("reads top-down".to_string()),
                replacement: Some("approach".to_string()),
            }],
            freeze: vec!["The exact quote".to_string()],
            sampling: Some(crate::sampling::SAMPLING_PRESETS[1].unwrap()),
            request_tab_id: None,
        }
    }

    #[test]
    fn empty_selections_compose_to_a_noop() {
        // THE no-op fence (DEC-0058 §3): byte-identical base.
        let base = "You are a text transformation AI.";
        assert_eq!(compose_system(base, &PromptSelections::default()), base);
        assert!(instructions(&PromptSelections::default()).is_empty());
        assert_eq!(fallback_suffix(&PromptSelections::default()), None);
    }

    #[test]
    fn empty_base_with_instructions_stays_clean() {
        // No base prompt: the block stands alone (no leading newlines).
        let sel = PromptSelections {
            tone: Some("Concise".to_string()),
            ..Default::default()
        };
        let out = compose_system("", &sel);
        assert!(out.starts_with("[Writing controls]\n"));
        assert!(out.contains("- Tone: Concise\n"));
    }

    #[test]
    fn instructions_follow_the_handoff_order() {
        // §3.1: depth hint → thinking preset → presentation → textart /
        // tone / taboo / freeze.
        let ins = instructions(&full_sel());
        assert_eq!(ins.len(), 8);
        assert!(ins[0].starts_with("Reasoning depth: "));
        assert!(ins[1].starts_with("Thinking style: "));
        assert!(ins[2].starts_with("Presentation: "));
        assert!(ins[3].starts_with("Document type: "));
        assert!(ins[4].starts_with("Tone: "));
        assert!(ins[5].contains("Avoid the word or phrase \"mission\""));
        assert!(ins[5].contains("reads top-down"));
        assert!(ins[5].contains("use \"approach\" instead"));
        assert!(ins[6].starts_with("Contract: Shorten the selected text"));
        assert!(ins[7].starts_with("Keep this passage verbatim: "));
    }

    #[test]
    fn budgeted_contract_uses_the_existing_prompt_slot() {
        let sel = PromptSelections {
            contract: Some(
                crate::contracts::shorten_contract()
                    .with_budget(crate::contracts::ChangeBudget::Minimal),
            ),
            ..Default::default()
        };
        let ins = instructions(&sel);
        assert_eq!(ins.len(), 1);
        assert!(ins[0].starts_with("Contract: Shorten the selected text"));
        assert!(ins[0].contains("Change budget (Minimal)"));
        assert!(!ins[0].contains("semantic distance"));
    }

    #[test]
    fn thinking_slots_are_gated_by_the_toggle() {
        // §3.1: the depth hint and the thinking preset inject ONLY when
        // thinking is enabled — with the toggle off both stay out even
        // though the slots are filled.
        let sel = PromptSelections {
            thinking_enabled: false,
            ..full_sel()
        };
        let ins = instructions(&sel);
        assert_eq!(ins.len(), 6);
        assert!(!ins.iter().any(|l| l.starts_with("Reasoning depth:")));
        assert!(!ins.iter().any(|l| l.starts_with("Thinking style:")));
        assert!(ins[0].starts_with("Presentation: "));
    }

    #[test]
    fn blank_slots_are_skipped() {
        // An empty/whitespace slot carries no instruction (the "None"
        // presets serialize as empty text — they must not inject
        // "Presentation: "). The Unlimited depth's empty hint drops the
        // same way.
        let sel = PromptSelections {
            thinking_enabled: true,
            thinking_depth: ThinkingDepth::Unlimited,
            thinking_preset: Some(String::new()),
            presentation_preset: Some(String::new()),
            tone: Some("Concise".to_string()),
            taboo: vec![TabooWord::default()],
            freeze: vec![String::new()],
            ..Default::default()
        };
        let ins = instructions(&sel);
        assert_eq!(ins, vec!["Tone: Concise".to_string()]);
    }

    #[test]
    fn freeze_passages_keep_whitespace_and_unicode_verbatim() {
        let passage = "  \u{df}\n";
        let sel = PromptSelections {
            freeze: vec![passage.to_string()],
            ..Default::default()
        };
        assert_eq!(
            instructions(&sel),
            vec![format!("Keep this passage verbatim: \"{passage}\"")]
        );
    }

    #[test]
    fn unlimited_depth_injects_no_hint_but_keeps_the_budget() {
        // §3.2: Unlimited's hint is empty — the composition drops it
        // (the budget lives in the payload, not the prompt).
        let sel = PromptSelections {
            thinking_enabled: true,
            thinking_depth: ThinkingDepth::Unlimited,
            ..Default::default()
        };
        assert!(instructions(&sel).is_empty());
    }

    #[test]
    fn taboo_without_reason_or_replacement_is_bare() {
        let sel = PromptSelections {
            taboo: vec![TabooWord {
                word: "  leverage  ".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ins = instructions(&sel);
        assert_eq!(
            ins,
            vec!["Avoid the word or phrase \"leverage\"".to_string()]
        );
    }

    #[test]
    fn compose_system_appends_the_block_after_the_base() {
        let base = "Base prompt.";
        let sel = PromptSelections {
            tone: Some("Concise".to_string()),
            ..Default::default()
        };
        let out = compose_system(base, &sel);
        assert_eq!(out, "Base prompt.\n\n[Writing controls]\n- Tone: Concise\n");
    }

    #[test]
    fn fallback_suffix_carries_the_handoff_form() {
        let sel = PromptSelections {
            tone: Some("Concise".to_string()),
            ..Default::default()
        };
        assert_eq!(
            fallback_suffix(&sel),
            Some("\n[System instruction: Tone: Concise]".to_string())
        );
        // Every instruction rides the suffix, in order.
        let full = fallback_suffix(&full_sel()).unwrap();
        assert!(full.starts_with("\n[System instruction: Reasoning depth: "));
        assert!(full.contains("Keep this passage verbatim: \"The exact quote\"]"));
    }

    #[test]
    fn rhetorical_rules_use_the_existing_control_block() {
        let mut controls = crate::rhetoric::RhetoricalControls::default();
        controls.set(crate::rhetoric::RhetoricalDimension::Directness, 100);
        let sel = PromptSelections {
            rhetorical: Some(controls),
            ..Default::default()
        };
        let ins = instructions(&sel);
        assert_eq!(ins.len(), 1);
        assert!(ins[0].starts_with("Rhetorical rule: "));
        assert!(ins[0].contains("direct"));

        let neutral = PromptSelections {
            rhetorical: Some(crate::rhetoric::RhetoricalControls::default()),
            ..Default::default()
        };
        assert_eq!(compose_system("Base", &neutral), "Base");
    }

    #[test]
    fn freeze_slot_is_reserved_but_noop_by_default() {
        // DEC-0058 §5: the freeze slot ships empty (the §2C wave fills
        // it) — the default selections inject nothing from it.
        let sel = PromptSelections {
            tone: Some("x".to_string()),
            ..Default::default()
        };
        assert!(sel.freeze.is_empty());
        let ins = instructions(&sel);
        assert_eq!(ins.len(), 1);
        assert!(!ins[0].contains("verbatim"));
    }
}
