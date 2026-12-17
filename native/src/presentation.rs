// presentation.rs — the presentation presets (AW-06).
//
// The PRESENTATION_PRESETS table, copied VERBATIM from the handoff §3.4
// (the drift fence: the plan cites the handoff, this module IS the
// copy). Pure data — no GTK, no I/O: the UI and the request layer both
// consume it, and the tests pin the table.
//
// The UI labels are NOT here: they live at the call site as
// `i18n::msgid` literals (the extraction-marker pattern — the same as
// the thinking/sampling presets), paired with the table by index.
//
// The injection itself is the AW-03 assembler's job: the presentation
// slot is position 3 in the handoff §3.1 order (after the thinking
// slots, before textart/tone/taboo/freeze), NOT gated by the thinking
// toggle (handoff §3.1: the presentation preset rides when != "None"),
// and the empty "None" prompt drops through the blank-slot filter.

/// One presentation preset (handoff §3.4): the prompt text injected
/// into the request. The prompts are copied VERBATIM from the handoff
/// table. The UI pairs index `i` with the `i`-th label msgid literal at
/// the call site (the extraction-marker pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationPreset {
    /// The prompt text (empty for `None` — the assembler's blank-slot
    /// skip drops it).
    pub prompt: &'static str,
}

/// The PRESENTATION_PRESETS table (handoff §3.4 — 12 presets, verbatim,
/// in table order; "None" first).
pub const PRESENTATION_PRESETS: &[PresentationPreset] = &[
    PresentationPreset { prompt: "" },
    PresentationPreset {
        prompt: "After thinking, explain your answer as simply as possible, like I'm five.",
    },
    PresentationPreset {
        prompt: "After thinking, give the shortest possible answer that is still complete.",
    },
    PresentationPreset {
        prompt: "Present your final answer as a clean bulleted list.",
    },
    PresentationPreset {
        prompt: "Open your answer with a one-sentence TL;DR, then elaborate.",
    },
    PresentationPreset {
        prompt: "Present your answer as a mini-lesson: start with the core concept, build up with examples, and end with a memorable takeaway.",
    },
    PresentationPreset {
        prompt: "Write your answer at graduate level. Use precise technical vocabulary. Assume the reader is a domain expert.",
    },
    PresentationPreset {
        prompt: "Write your answer like you're texting a smart friend. Relaxed, no jargon.",
    },
    PresentationPreset {
        prompt: "Structure your answer as a formal debate: state the proposition, present the strongest case for it, then the strongest case against it, then your verdict.",
    },
    PresentationPreset {
        prompt: "Explain everything exclusively through analogies and metaphors. Do not use technical terms — map every concept to something concrete and familiar.",
    },
    PresentationPreset {
        prompt: "Distill your answer into concrete, numbered action items the user can execute immediately.",
    },
    PresentationPreset {
        prompt: "Instead of stating conclusions directly, guide the user to them through a sequence of probing questions.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_matches_the_handoff() {
        // §3.4 — 12 presets, table order, "None" first.
        assert_eq!(PRESENTATION_PRESETS.len(), 12);
        assert_eq!(PRESENTATION_PRESETS[0].prompt, "");
        assert_eq!(
            PRESENTATION_PRESETS[1].prompt,
            "After thinking, explain your answer as simply as possible, like I'm five."
        );
        assert_eq!(
            PRESENTATION_PRESETS[11].prompt,
            "Instead of stating conclusions directly, guide the user to them through a sequence of probing questions."
        );
        // Every prompt except "None" is non-empty.
        assert!(
            PRESENTATION_PRESETS[1..]
                .iter()
                .all(|p| !p.prompt.trim().is_empty())
        );
    }
}
