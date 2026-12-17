// thinking.rs — the thinking controls (AW-04, DEC-0059).
//
// The depth map + depth hints and the thinking-style preset table,
// copied VERBATIM from the handoff §3.2/§3.3 (the drift fence: the plan
// cites the handoff, this module IS the copy). Pure data + logic — no
// GTK, no I/O: the UI and the request layer both consume it, and the
// tests pin the tables.
//
// The UI labels are NOT here: they live at the call site as
// `i18n::msgid` literals (the extraction-marker pattern — the language
// picker's), paired with the prompts by index — xgettext only sees
// literals next to its keywords, and the coverage test pins the drift.
//
// Payload mapping (DEC-0059): the thinking fields ride the request body
// ONLY when thinking is enabled — `chat_template_kwargs:
// {"enable_thinking": true}` + `reasoning_budget` from the DEPTH_MAP.
// With thinking off the request serializes exactly as before (the AW-03
// no-op fence extends to the body); toggling off returns to that shape.
// The fields are llama.cpp/Ollama conventions — other OpenAI-compatible
// servers ignore unknown fields; the app never claims thinking happened
// when the server did not honor the field.

use serde_json::{Value, json};

/// The thinking depth (handoff §3.2 DEPTH_MAP). The budget is the
/// `reasoning_budget` value the request carries when thinking is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ThinkingDepth {
    /// −1: no cap (the server's own budget).
    Unlimited,
    /// 16000.
    Max,
    /// 8192.
    Deep,
    /// 3072 — the default level.
    #[default]
    Normal,
    /// 512.
    Quick,
}

impl ThinkingDepth {
    /// The DEPTH_MAP levels, in UI order (the labels are the call
    /// site's msgid literals, paired by index).
    pub const ALL: [ThinkingDepth; 5] = [
        ThinkingDepth::Unlimited,
        ThinkingDepth::Max,
        ThinkingDepth::Deep,
        ThinkingDepth::Normal,
        ThinkingDepth::Quick,
    ];

    /// The DEPTH_MAP budget: Unlimited −1 · MAX 16000 · Deep 8192 ·
    /// Normal 3072 · Quick 512.
    pub fn budget(self) -> i32 {
        match self {
            ThinkingDepth::Unlimited => -1,
            ThinkingDepth::Max => 16000,
            ThinkingDepth::Deep => 8192,
            ThinkingDepth::Normal => 3072,
            ThinkingDepth::Quick => 512,
        }
    }

    /// The DEPTH_HINT (handoff §3.2) — injected into the prompt only
    /// when thinking is enabled. `Unlimited` carries the empty hint
    /// (the assembler's blank-slot skip drops it).
    pub fn hint(self) -> &'static str {
        match self {
            ThinkingDepth::Unlimited => "",
            ThinkingDepth::Max => {
                "You have an enormous reasoning budget. Use every token of it. Explore exhaustively."
            }
            ThinkingDepth::Deep => {
                "Reason carefully and thoroughly through every step before answering."
            }
            ThinkingDepth::Normal => {
                "Think through the problem before answering, but stay concise."
            }
            ThinkingDepth::Quick => "Think briefly, then give a direct and concise answer.",
        }
    }
}

/// One thinking-style preset (handoff §3.3): the prompt text injected
/// into the request. The prompts are copied VERBATIM from the handoff
/// table. The UI pairs index `i` with the `i`-th label msgid literal at
/// the call site (the extraction-marker pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingPreset {
    /// The prompt text (empty for `None` — the assembler's blank-slot
    /// skip drops it).
    pub prompt: &'static str,
}

/// The THINKING_PRESETS table (handoff §3.3 — 14 presets, verbatim, in
/// table order; "None" first).
pub const THINKING_PRESETS: &[ThinkingPreset] = &[
    ThinkingPreset { prompt: "" },
    ThinkingPreset {
        prompt: "Do not overthink. Reach a conclusion quickly and avoid excessive reasoning.",
    },
    ThinkingPreset {
        prompt: "Think deeply and explore multiple angles before settling on an answer.",
    },
    ThinkingPreset {
        prompt: "Before answering, conduct an extended internal deliberation. Explore the problem space broadly: consider edge cases, alternative interpretations, counterarguments, and second-order effects. Stress-test your initial conclusions. Only converge on an answer after exhausting the major lines of reasoning.",
    },
    ThinkingPreset {
        prompt: "You are in maximum reasoning mode. Think as long and as deeply as humanly possible — do not cut corners, do not rush to conclusions. Map out every relevant concept, assumption, and implication. Consider the problem from first principles, from domain expertise, from edge cases, and from adversarial angles. Challenge every intermediate conclusion before accepting it. If a chain of reasoning feels complete, ask yourself: what have I missed? Only after exhaustive internal deliberation should you begin composing your answer.",
    },
    ThinkingPreset {
        prompt: "Break down your reasoning into clear numbered steps.",
    },
    ThinkingPreset {
        prompt: "Consider and steelman the opposing viewpoint before giving your answer.",
    },
    ThinkingPreset {
        prompt: "Strip the problem down to its most fundamental truths. Refuse to rely on analogy or convention. Rebuild your reasoning from the ground up using only what can be directly justified.",
    },
    ThinkingPreset {
        prompt: "Before answering, generate at least ten distinct hypotheses or approaches. Briefly evaluate each. Then select and develop the most promising one.",
    },
    ThinkingPreset {
        prompt: "Interrogate the question itself before answering. What assumptions does it carry? Are those assumptions valid? What is really being asked beneath the surface?",
    },
    ThinkingPreset {
        prompt: "Explain your reasoning step by step out loud as if teaching it to someone who knows nothing. Narrate every logical move. Catch your own mistakes as you speak them.",
    },
    ThinkingPreset {
        prompt: "Assume your answer or plan will fail. Think through every plausible reason it could go wrong before you commit to it. Then adjust your answer to address those failure modes.",
    },
    ThinkingPreset {
        prompt: "Reason probabilistically. Assign rough confidence levels to key claims. Update them as you reason. State your final answer with an honest calibrated uncertainty.",
    },
    ThinkingPreset {
        prompt: "Your default stance is skepticism. Challenge the framing of the question. Push back on obvious answers. Only accept a conclusion if it survives hard scrutiny.",
    },
];

/// The thinking payload for a request (DEC-0059): `Some` fields ONLY
/// when thinking is enabled — with it off, both are `None` and the
/// request serializes exactly as before the feature (the no-op fence).
/// Enabled: `chat_template_kwargs: {"enable_thinking": true}` + the
/// DEPTH_MAP budget. (The handoff's "false → 0" shape describes a client
/// that always sends the fields; the additive mapping sends them only
/// when they carry information — DEC-0059.)
pub fn payload(enabled: bool, depth: ThinkingDepth) -> (Option<Value>, Option<i32>) {
    if enabled {
        (
            Some(json!({ "enable_thinking": true })),
            Some(depth.budget()),
        )
    } else {
        (None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_map_matches_the_handoff() {
        // §3.2 — the budgets, verbatim.
        assert_eq!(ThinkingDepth::Unlimited.budget(), -1);
        assert_eq!(ThinkingDepth::Max.budget(), 16000);
        assert_eq!(ThinkingDepth::Deep.budget(), 8192);
        assert_eq!(ThinkingDepth::Normal.budget(), 3072);
        assert_eq!(ThinkingDepth::Quick.budget(), 512);
    }

    #[test]
    fn depth_hints_match_the_handoff() {
        assert_eq!(ThinkingDepth::Unlimited.hint(), "");
        assert_eq!(
            ThinkingDepth::Max.hint(),
            "You have an enormous reasoning budget. Use every token of it. Explore exhaustively."
        );
        assert_eq!(
            ThinkingDepth::Deep.hint(),
            "Reason carefully and thoroughly through every step before answering."
        );
        assert_eq!(
            ThinkingDepth::Normal.hint(),
            "Think through the problem before answering, but stay concise."
        );
        assert_eq!(
            ThinkingDepth::Quick.hint(),
            "Think briefly, then give a direct and concise answer."
        );
    }

    #[test]
    fn the_default_depth_is_normal() {
        assert_eq!(ThinkingDepth::default(), ThinkingDepth::Normal);
        assert_eq!(ThinkingDepth::ALL.len(), 5);
    }

    #[test]
    fn preset_table_matches_the_handoff() {
        // §3.3 — 14 presets, table order, "None" first.
        assert_eq!(THINKING_PRESETS.len(), 14);
        assert_eq!(THINKING_PRESETS[0].prompt, "");
        assert_eq!(
            THINKING_PRESETS[1].prompt,
            "Do not overthink. Reach a conclusion quickly and avoid excessive reasoning."
        );
        // Every prompt except "None" is non-empty.
        assert!(THINKING_PRESETS[1..].iter().all(|p| !p.prompt.is_empty()));
    }

    #[test]
    fn payload_is_absent_when_thinking_is_off() {
        // The no-op fence at the body level (DEC-0059): off → no fields.
        let (kwargs, budget) = payload(false, ThinkingDepth::Max);
        assert_eq!(kwargs, None);
        assert_eq!(budget, None);
    }

    #[test]
    fn payload_carries_the_depth_budget_when_on() {
        let (kwargs, budget) = payload(true, ThinkingDepth::Deep);
        assert_eq!(kwargs, Some(json!({ "enable_thinking": true })));
        assert_eq!(budget, Some(8192));
        // Unlimited: the budget is −1 (the server's own cap).
        let (_, budget) = payload(true, ThinkingDepth::Unlimited);
        assert_eq!(budget, Some(-1));
    }
}
