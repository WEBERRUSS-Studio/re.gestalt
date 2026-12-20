// tone.rs — model-estimated tone coordinates and explicit tone targets
// (AW-B10).
//
// The radar has two independent axes. Values are bounded integers from -100
// through +100: Abstract/Concrete on the first axis and Top-Down/Bottom-Up on
// the second. A model estimate is evidence for a preview, never a verified
// measurement or an automatic document/profile change.

use serde::{Deserialize, Serialize};

pub const TONE_LIMIT: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToneTarget {
    pub abstract_concrete: i32,
    pub top_down_bottom_up: i32,
}

impl ToneTarget {
    /// Construct a target from UI coordinates, clamping only at the documented
    /// poles. Persisted/model data uses `validate` instead of silently clamping.
    pub fn from_ui(abstract_concrete: i32, top_down_bottom_up: i32) -> Self {
        Self {
            abstract_concrete: abstract_concrete.clamp(-TONE_LIMIT, TONE_LIMIT),
            top_down_bottom_up: top_down_bottom_up.clamp(-TONE_LIMIT, TONE_LIMIT),
        }
    }

    pub fn validate(self) -> Result<Self, String> {
        if !(-TONE_LIMIT..=TONE_LIMIT).contains(&self.abstract_concrete)
            || !(-TONE_LIMIT..=TONE_LIMIT).contains(&self.top_down_bottom_up)
        {
            return Err("Tone coordinates must be between -100 and 100".to_string());
        }
        Ok(self)
    }

    /// Map a click in a radar rectangle to the two axes. The top edge is
    /// Top-Down (-100) and the bottom edge is Bottom-Up (+100); the left edge
    /// is Abstract and the right edge is Concrete. Pixel bounds are checked
    /// rather than allowed to produce an out-of-range target.
    pub fn from_pixel(x: f64, y: f64, width: f64, height: f64) -> Result<Self, String> {
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 1.0
            || height <= 1.0
            || x < 0.0
            || y < 0.0
            || x > width
            || y > height
        {
            return Err("The tone radar click is outside its bounds".to_string());
        }
        let horizontal = (x / width * 200.0 - 100.0).round() as i32;
        let vertical = (y / height * 200.0 - 100.0).round() as i32;
        Ok(Self::from_ui(horizontal, vertical))
    }

    /// Compose the approved target through the existing tone slot. The five
    /// AW-B08 rhetorical controls remain independent; a radar click never
    /// mutates them, a profile, or a document.
    pub fn apply_to_selections(self, selections: &mut crate::prompt_build::PromptSelections) {
        let target = self.instruction();
        selections.tone = Some(match selections.tone.take() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing}\n{target}"),
            _ => target,
        });
    }

    pub fn instruction(self) -> String {
        let concreteness = match self.abstract_concrete.cmp(&0) {
            std::cmp::Ordering::Less => "abstract framing",
            std::cmp::Ordering::Equal => "a neutral level of abstraction",
            std::cmp::Ordering::Greater => "concrete, observable details",
        };
        let direction = match self.top_down_bottom_up.cmp(&0) {
            std::cmp::Ordering::Less => "top-down conclusions first",
            std::cmp::Ordering::Equal => "a neutral balance of reasoning direction",
            std::cmp::Ordering::Greater => "bottom-up reasoning from concrete details",
        };
        format!("Tone target: use {concreteness} and {direction}; preserve the source meaning.")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TonePreviewOrigin {
    Manual,
    Model { tab_id: u64, source: String },
}

/// Session-local radar state. `target` is the visible preview; `approved_target`
/// is the separate explicit Apply value. A detected preview carries its source
/// identity so edits/tab switches can invalidate only unapproved model output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TonePreviewState {
    pub target: Option<ToneTarget>,
    pub approved_target: Option<ToneTarget>,
    pub revision: u64,
    pub origin: TonePreviewOrigin,
}

impl Default for TonePreviewState {
    fn default() -> Self {
        Self {
            target: None,
            approved_target: None,
            revision: 0,
            origin: TonePreviewOrigin::Manual,
        }
    }
}

impl TonePreviewState {
    fn next_revision(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }

    pub fn manual_preview(&mut self, target: ToneTarget) {
        self.next_revision();
        self.target = Some(target);
        self.origin = TonePreviewOrigin::Manual;
    }

    /// Clear only the visible preview, retain an explicitly approved target,
    /// and return the epoch that a detection result must still match.
    pub fn begin_detection(&mut self, tab_id: u64, source: &str) -> u64 {
        let revision = self.next_revision();
        self.target = None;
        self.origin = TonePreviewOrigin::Model {
            tab_id,
            source: source.to_string(),
        };
        revision
    }

    pub fn accept_estimate(&mut self, revision: u64, target: ToneTarget) -> bool {
        if self.revision != revision || !matches!(self.origin, TonePreviewOrigin::Model { .. }) {
            return false;
        }
        self.target = Some(target);
        true
    }

    /// Apply is a separate explicit action. It advances the epoch as well so a
    /// late detection cannot overwrite the approved preview.
    pub fn apply(&mut self) -> Option<ToneTarget> {
        let target = self.target?;
        self.approved_target = Some(target);
        self.origin = TonePreviewOrigin::Manual;
        self.next_revision();
        Some(target)
    }

    pub fn clear(&mut self) {
        self.next_revision();
        self.target = None;
        self.approved_target = None;
        self.origin = TonePreviewOrigin::Manual;
    }

    /// Invalidate an unapproved detected preview after its source changed.
    /// Clicked previews and explicitly approved targets are intentional state
    /// and are preserved.
    pub fn invalidate_detected_for_source(&mut self, tab_id: u64) -> bool {
        let TonePreviewOrigin::Model {
            tab_id: origin_tab, ..
        } = &self.origin
        else {
            return false;
        };
        if *origin_tab != tab_id {
            return false;
        }
        self.next_revision();
        self.target = None;
        self.origin = TonePreviewOrigin::Manual;
        true
    }

    /// A tab switch invalidates detected previews from another document, but
    /// never clears a clicked or approved target.
    pub fn invalidate_detected_for_tab_switch(&mut self, current_tab_id: Option<u64>) -> bool {
        let TonePreviewOrigin::Model {
            tab_id: origin_tab, ..
        } = &self.origin
        else {
            return false;
        };
        if Some(*origin_tab) == current_tab_id {
            return false;
        }
        self.next_revision();
        self.target = None;
        self.origin = TonePreviewOrigin::Manual;
        true
    }
}

/// The exact source range used by one tone request. Character offsets and the
/// complete document are captured together so a selection-only change cannot
/// be mistaken for the same request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToneSourceSnapshot {
    pub tab_id: u64,
    pub document: String,
    pub start: usize,
    pub end: usize,
    pub source: String,
}

impl ToneSourceSnapshot {
    pub fn capture(
        tab_id: u64,
        document: &str,
        selection: Option<(usize, usize)>,
    ) -> Result<Self, String> {
        let chars: Vec<char> = document.chars().collect();
        let (start, end) = match selection {
            None => (0, chars.len()),
            Some((start, end)) => {
                if start > end || end > chars.len() {
                    return Err("The tone source range is outside the document".to_string());
                }
                if start == end {
                    // GTK reports a collapsed selection as no selection. It
                    // must not turn an invalid reversed range into the whole
                    // document or silently broaden the request.
                    (0, chars.len())
                } else {
                    (start, end)
                }
            }
        };
        Self::capture_range(tab_id, document, start, end)
    }

    /// Capture an already projected analysis range. A collapsed projected
    /// range is intentionally not interpreted as “whole document”: if all
    /// selected text was excluded, the request must fail instead of broadening.
    pub fn capture_projected(
        tab_id: u64,
        document: &str,
        start: usize,
        end: usize,
    ) -> Result<Self, String> {
        Self::capture_range(tab_id, document, start, end)
    }

    fn capture_range(
        tab_id: u64,
        document: &str,
        start: usize,
        end: usize,
    ) -> Result<Self, String> {
        let chars: Vec<char> = document.chars().collect();
        if start > end || end > chars.len() {
            return Err("The tone source range is outside the document".to_string());
        }
        let source: String = chars[start..end].iter().collect();
        if source.trim().is_empty() {
            return Err("Tone detection requires non-empty source text".to_string());
        }
        Ok(Self {
            tab_id,
            document: document.to_string(),
            start,
            end,
            source,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToneEstimate {
    pub target: ToneTarget,
    /// The model's own explanation, always presented as an explanation rather
    /// than as access to internal reasoning or as a verified measurement.
    pub model_explanation: String,
}

#[derive(Debug, Deserialize)]
struct RawToneEstimate {
    abstract_concrete: i32,
    top_down_bottom_up: i32,
    #[serde(default)]
    explanation: Option<String>,
}

/// Parse the deliberately small JSON contract used by the detection step.
/// Extra fields are ignored; missing, malformed or out-of-range coordinates
/// fail closed instead of becoming a neutral estimate.
pub fn parse_estimate(raw: &str) -> Result<ToneEstimate, String> {
    let raw: RawToneEstimate = serde_json::from_str(raw.trim())
        .map_err(|error| format!("Invalid tone estimate: {error}"))?;
    let target = ToneTarget {
        abstract_concrete: raw.abstract_concrete,
        top_down_bottom_up: raw.top_down_bottom_up,
    }
    .validate()?;
    let model_explanation = raw
        .explanation
        .filter(|explanation| !explanation.trim().is_empty())
        .unwrap_or_else(|| "The model did not provide an explanation.".to_string());
    Ok(ToneEstimate {
        target,
        model_explanation,
    })
}

/// The detection request is intentionally independent of the active writing
/// controls: a target must not steer the estimate of the source text.
pub fn messages(source: &str) -> Vec<(String, String)> {
    let system = "You estimate the tone of the supplied text. Return only one JSON object with integer fields abstract_concrete and top_down_bottom_up, each from -100 through 100, and an optional explanation string. The first axis runs from Abstract (-100) to Concrete (100); the second from Top-Down (-100) to Bottom-Up (100). Do not claim a verified measurement and do not edit the text.";
    let user = format!(
        "Estimate this text without changing it:\n---\n{source}\n---\n\nReturn the JSON object only."
    );
    vec![
        ("system".to_string(), system.to_string()),
        ("user".to_string(), user),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_epochs_reject_late_estimates_and_preserve_approved_state() {
        let mut state = TonePreviewState::default();
        let detected_revision = state.begin_detection(4, "source");
        assert!(state.accept_estimate(detected_revision, ToneTarget::from_ui(20, -30)));
        assert_eq!(state.apply(), Some(ToneTarget::from_ui(20, -30)));
        assert_eq!(state.approved_target, state.target);

        state.manual_preview(ToneTarget::from_ui(80, 60));
        assert!(!state.accept_estimate(detected_revision, ToneTarget::from_ui(20, -30)));
        assert_eq!(state.target, Some(ToneTarget::from_ui(80, 60)));
        assert_eq!(state.approved_target, Some(ToneTarget::from_ui(20, -30)));

        let clearing_revision = state.begin_detection(4, "source");
        state.clear();
        assert!(!state.accept_estimate(clearing_revision, ToneTarget::from_ui(1, 2)));
        assert_eq!(state.target, None);
        assert_eq!(state.approved_target, None);
    }

    #[test]
    fn projected_empty_selection_never_becomes_a_whole_document_request() {
        assert!(ToneSourceSnapshot::capture_projected(4, "visible", 2, 2).is_err());
        let snapshot = ToneSourceSnapshot::capture_projected(4, "visible", 1, 4).unwrap();
        assert_eq!(snapshot.source, "isi");
        assert_eq!((snapshot.start, snapshot.end), (1, 4));
    }

    #[test]
    fn source_and_tab_invalidation_only_remove_unapproved_estimates() {
        let mut state = TonePreviewState::default();
        let revision = state.begin_detection(4, "source");
        assert!(state.accept_estimate(revision, ToneTarget::from_ui(20, -30)));
        assert!(state.invalidate_detected_for_source(4));
        assert_eq!(state.target, None);

        let revision = state.begin_detection(4, "source");
        assert!(state.accept_estimate(revision, ToneTarget::from_ui(20, -30)));
        assert_eq!(state.apply(), Some(ToneTarget::from_ui(20, -30)));
        assert!(!state.invalidate_detected_for_source(4));
        assert!(!state.invalidate_detected_for_tab_switch(Some(9)));
        // The approved target is intentional and survives the tab switch.
        assert_eq!(state.target, Some(ToneTarget::from_ui(20, -30)));
        assert_eq!(state.approved_target, Some(ToneTarget::from_ui(20, -30)));
    }

    #[test]
    fn detected_preview_is_invalidated_even_when_it_matches_the_approved_target() {
        let mut state = TonePreviewState::default();
        let approved = ToneTarget::from_ui(20, -30);
        state.manual_preview(approved);
        assert_eq!(state.apply(), Some(approved));
        let revision = state.begin_detection(4, "changed source");
        assert!(state.accept_estimate(revision, approved));
        assert!(state.invalidate_detected_for_source(4));
        assert_eq!(state.target, None);
        assert_eq!(state.approved_target, Some(approved));
    }

    #[test]
    fn source_capture_distinguishes_selection_ranges_and_rejects_empty_text() {
        let document = "alpha beta";
        let whole = ToneSourceSnapshot::capture(4, document, None).unwrap();
        let selected = ToneSourceSnapshot::capture(4, document, Some((6, 10))).unwrap();
        assert_eq!(whole.source, document);
        assert_eq!(selected.source, "beta");
        assert_ne!(whole.start, selected.start);
        let collapsed = ToneSourceSnapshot::capture(4, document, Some((6, 6))).unwrap();
        assert_eq!(collapsed, whole);
        assert!(ToneSourceSnapshot::capture(4, document, Some((8, 6))).is_err());
        assert!(ToneSourceSnapshot::capture(4, document, Some((99, 99))).is_err());
        assert!(ToneSourceSnapshot::capture(4, "  ", None).is_err());
    }

    #[test]
    fn in_flight_detection_is_invalidated_even_without_a_visible_target() {
        let mut state = TonePreviewState::default();
        state.begin_detection(4, "source");
        assert!(state.invalidate_detected_for_source(4));
        state.begin_detection(4, "source");
        assert!(state.invalidate_detected_for_tab_switch(Some(9)));
    }

    #[test]
    fn estimate_requires_valid_coordinates() {
        let estimate = parse_estimate(
            r#"{"abstract_concrete":-40,"top_down_bottom_up":75,"explanation":"Concrete examples and bottom-up reasoning."}"#,
        )
        .unwrap();
        assert_eq!(estimate.target.abstract_concrete, -40);
        assert_eq!(estimate.target.top_down_bottom_up, 75);
        assert!(estimate.model_explanation.contains("Concrete"));
        assert!(parse_estimate(r#"{"abstract_concrete":101,"top_down_bottom_up":0}"#).is_err());
        assert!(parse_estimate("not json").is_err());
        assert!(parse_estimate(r#"{"abstract_concrete":0}"#).is_err());
    }

    #[test]
    fn missing_explanation_is_explicitly_labelled() {
        let estimate = parse_estimate(r#"{"abstract_concrete":0,"top_down_bottom_up":0}"#).unwrap();
        assert_eq!(
            estimate.model_explanation,
            "The model did not provide an explanation."
        );
    }

    #[test]
    fn radar_pixel_mapping_checks_bounds_and_vertical_axis() {
        let top_left = ToneTarget::from_pixel(0.0, 0.0, 200.0, 100.0).unwrap();
        assert_eq!(top_left.abstract_concrete, -100);
        assert_eq!(top_left.top_down_bottom_up, -100);
        let bottom_right = ToneTarget::from_pixel(200.0, 100.0, 200.0, 100.0).unwrap();
        assert_eq!(bottom_right.abstract_concrete, 100);
        assert_eq!(bottom_right.top_down_bottom_up, 100);
        assert!(ToneTarget::from_pixel(-1.0, 0.0, 200.0, 100.0).is_err());
        assert!(ToneTarget::from_pixel(0.0, 0.0, 0.0, 100.0).is_err());
    }

    #[test]
    fn target_instruction_uses_both_axes() {
        let target = ToneTarget::from_ui(80, -60);
        let instruction = target.instruction();
        assert!(instruction.contains("concrete"));
        assert!(instruction.contains("top-down"));
        assert!(
            ToneTarget::from_ui(500, -500)
                .instruction()
                .contains("concrete")
        );
    }

    #[test]
    fn approved_target_uses_the_existing_tone_slot() {
        let mut selections = crate::prompt_build::PromptSelections {
            tone: Some("Diplomatic".to_string()),
            ..Default::default()
        };
        ToneTarget::from_ui(80, -60).apply_to_selections(&mut selections);
        assert!(selections.tone.as_deref().unwrap().contains("Diplomatic"));
        assert!(selections.tone.as_deref().unwrap().contains("Tone target"));
        assert!(selections.rhetorical.is_none());
    }

    #[test]
    fn detection_messages_do_not_include_active_style_controls() {
        let messages = messages("A concrete example.");
        assert_eq!(messages.len(), 2);
        assert!(messages[0].1.contains("JSON"));
        assert!(messages[1].1.contains("A concrete example."));
        assert!(!messages[0].1.contains("Writing controls"));
    }
}
