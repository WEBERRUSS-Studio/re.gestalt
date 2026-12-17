// sampling.rs — the sampling presets (AW-05, DEC-0059).
//
// The SAMPLING_PRESETS table, copied VERBATIM from the handoff §3.5 (the
// drift fence: the plan cites the handoff, this module IS the copy).
// Pure data + logic — no GTK, no I/O: the UI and the request layer both
// consume it, and the tests pin the table.
//
// The UI labels are NOT here: they live at the call site as
// `i18n::msgid` literals (the extraction-marker pattern — the same as
// the thinking presets), paired with the table by index.
//
// Payload mapping (DEC-0059): a non-Default preset writes its parameters
// at the request-body root AND mirrors the six Ollama-compatibility
// keys into `body["options"]` (the handoff §3.1 mirror list — no
// `repetition_penalty` in the mirror). `Default` writes NO overrides:
// the body keeps the config temperature and carries none of the new
// keys — the no-op fence extends to the sampling fields.

use serde_json::{Value, json};

/// One sampling preset's parameters (handoff §3.5 columns).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplingParams {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub min_p: f32,
    pub presence_penalty: f32,
    pub repeat_penalty: f32,
    pub repetition_penalty: f32,
}

/// The SAMPLING_PRESETS table (handoff §3.5 — 5 presets, verbatim, in
/// table order). Index 0 is `Default`: `None` = no overrides. The UI
/// pairs index `i` with the `i`-th label msgid literal at the call site.
pub const SAMPLING_PRESETS: &[Option<SamplingParams>] = &[
    // Default — no parameter overrides.
    None,
    // Instruct General
    Some(SamplingParams {
        temperature: 0.7,
        top_p: 0.8,
        top_k: 20,
        min_p: 0.0,
        presence_penalty: 1.5,
        repeat_penalty: 1.0,
        repetition_penalty: 1.0,
    }),
    // Instruct Reasoning
    Some(SamplingParams {
        temperature: 1.0,
        top_p: 0.95,
        top_k: 20,
        min_p: 0.0,
        presence_penalty: 1.5,
        repeat_penalty: 1.0,
        repetition_penalty: 1.0,
    }),
    // Thinking General
    Some(SamplingParams {
        temperature: 1.0,
        top_p: 0.95,
        top_k: 20,
        min_p: 0.0,
        presence_penalty: 1.5,
        repeat_penalty: 1.0,
        repetition_penalty: 1.0,
    }),
    // Thinking Precise
    Some(SamplingParams {
        temperature: 0.6,
        top_p: 0.95,
        top_k: 20,
        min_p: 0.0,
        presence_penalty: 0.0,
        repeat_penalty: 1.0,
        repetition_penalty: 1.0,
    }),
];

/// The sampling fields of one request body: the preset's parameters at
/// the root + the Ollama mirror in `options`. `Default` (or no preset)
/// → the fallback temperature and every optional field `None` — the body
/// carries exactly the keys it carried before the feature.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingBody {
    /// The request's temperature: the preset's (sanitized by the caller)
    /// or the config/fallback value.
    pub temperature: f32,
    pub top_p: Option<f32>,
    pub top_k: Option<u32>,
    pub min_p: Option<f32>,
    pub presence_penalty: Option<f32>,
    pub repeat_penalty: Option<f32>,
    pub repetition_penalty: Option<f32>,
    /// The `body["options"]` mirror (the six Ollama-compatibility keys —
    /// no `repetition_penalty`; handoff §3.1). `None` for Default.
    pub options: Option<Value>,
}

/// The sampling body for a request: `preset` is the selected table entry
/// (index 0 = `Default` = `None`); `fallback_temperature` is the
/// sanitized config temperature the body carries when no preset
/// overrides it.
pub fn body(preset: Option<SamplingParams>, fallback_temperature: f32) -> SamplingBody {
    match preset {
        None => SamplingBody {
            temperature: fallback_temperature,
            top_p: None,
            top_k: None,
            min_p: None,
            presence_penalty: None,
            repeat_penalty: None,
            repetition_penalty: None,
            options: None,
        },
        Some(p) => SamplingBody {
            temperature: p.temperature,
            top_p: Some(p.top_p),
            top_k: Some(p.top_k),
            min_p: Some(p.min_p),
            presence_penalty: Some(p.presence_penalty),
            repeat_penalty: Some(p.repeat_penalty),
            repetition_penalty: Some(p.repetition_penalty),
            // The mirror: the six keys the handoff lists for Ollama
            // compatibility — `repetition_penalty` stays root-only.
            options: Some(json!({
                "temperature": p.temperature,
                "top_p": p.top_p,
                "top_k": p.top_k,
                "min_p": p.min_p,
                "presence_penalty": p.presence_penalty,
                "repeat_penalty": p.repeat_penalty,
            })),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// f32 values serialize through f64 (0.7f32 → 0.699999988…): the
    /// table's decimal values are compared within float tolerance,
    /// never exactly.
    fn close(v: &Value, expected: f32) -> bool {
        v.as_f64()
            .is_some_and(|f| (f - f64::from(expected)).abs() < 1e-5)
    }

    #[test]
    fn the_table_matches_the_handoff() {
        // §3.5 — 5 presets, table order, Default first.
        assert_eq!(SAMPLING_PRESETS.len(), 5);
        assert_eq!(SAMPLING_PRESETS[0], None);

        let instruct_general = SAMPLING_PRESETS[1].unwrap();
        assert_eq!(instruct_general.temperature, 0.7);
        assert_eq!(instruct_general.top_p, 0.8);
        assert_eq!(instruct_general.top_k, 20);
        assert_eq!(instruct_general.min_p, 0.0);
        assert_eq!(instruct_general.presence_penalty, 1.5);
        assert_eq!(instruct_general.repeat_penalty, 1.0);
        assert_eq!(instruct_general.repetition_penalty, 1.0);

        let instruct_reasoning = SAMPLING_PRESETS[2].unwrap();
        assert_eq!(instruct_reasoning.temperature, 1.0);
        assert_eq!(instruct_reasoning.top_p, 0.95);

        let thinking_general = SAMPLING_PRESETS[3].unwrap();
        assert_eq!(thinking_general.temperature, 1.0);
        assert_eq!(thinking_general.top_p, 0.95);

        let thinking_precise = SAMPLING_PRESETS[4].unwrap();
        assert_eq!(thinking_precise.temperature, 0.6);
        assert_eq!(thinking_precise.top_p, 0.95);
        assert_eq!(thinking_precise.presence_penalty, 0.0);
    }

    #[test]
    fn default_body_carries_no_overrides() {
        // The no-op fence: Default → the fallback temperature, every
        // optional field None (the body keeps exactly its old keys).
        let b = body(None, 0.7);
        assert_eq!(b.temperature, 0.7);
        assert_eq!(b.top_p, None);
        assert_eq!(b.top_k, None);
        assert_eq!(b.min_p, None);
        assert_eq!(b.presence_penalty, None);
        assert_eq!(b.repeat_penalty, None);
        assert_eq!(b.repetition_penalty, None);
        assert_eq!(b.options, None);
    }

    #[test]
    fn a_preset_body_mirrors_the_six_ollama_keys() {
        let b = body(SAMPLING_PRESETS[1], 0.7);
        assert_eq!(b.temperature, 0.7);
        assert_eq!(b.top_p, Some(0.8));
        assert_eq!(b.top_k, Some(20));
        assert_eq!(b.min_p, Some(0.0));
        assert_eq!(b.presence_penalty, Some(1.5));
        assert_eq!(b.repeat_penalty, Some(1.0));
        assert_eq!(b.repetition_penalty, Some(1.0));
        // The mirror: exactly the six keys — NO repetition_penalty.
        let options = b.options.unwrap();
        let obj = options.as_object().unwrap();
        assert_eq!(obj.len(), 6);
        assert!(obj.contains_key("temperature"));
        assert!(obj.contains_key("top_p"));
        assert!(obj.contains_key("top_k"));
        assert!(obj.contains_key("min_p"));
        assert!(obj.contains_key("presence_penalty"));
        assert!(obj.contains_key("repeat_penalty"));
        assert!(!obj.contains_key("repetition_penalty"));
        // The mirror agrees with the root values (within float
        // tolerance — f32 through f64).
        assert!(close(&obj["temperature"], 0.7));
        assert!(close(&obj["top_p"], 0.8));
        assert_eq!(obj["top_k"], json!(20));
    }
}
