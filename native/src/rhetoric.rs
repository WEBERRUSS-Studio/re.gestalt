// rhetoric.rs — the five bipolar rhetorical controls (AW-B08).
//
// The controls are values, not a collection of independent style presets.
// Each non-neutral value becomes a concrete generation rule in the shared
// prompt assembler. Zero means neutral and contributes no instruction.

use serde::{Deserialize, Serialize};

pub const RHETORICAL_LIMIT: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RhetoricalDimension {
    Directness,
    Concreteness,
    Confidence,
    Emotionality,
    Cooperativeness,
}

impl RhetoricalDimension {
    pub const ALL: [Self; 5] = [
        Self::Directness,
        Self::Concreteness,
        Self::Confidence,
        Self::Emotionality,
        Self::Cooperativeness,
    ];

    /// Stable storage/UI identifier. The labels themselves remain gettext
    /// msgids at the widget boundary.
    pub fn id(self) -> &'static str {
        match self {
            Self::Directness => "directness",
            Self::Concreteness => "concreteness",
            Self::Confidence => "confidence",
            Self::Emotionality => "emotionality",
            Self::Cooperativeness => "cooperativeness",
        }
    }

    /// English msgid used by the widget boundary for the dimension label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Directness => "Directness",
            Self::Concreteness => "Concreteness",
            Self::Confidence => "Confidence",
            Self::Emotionality => "Emotionality",
            Self::Cooperativeness => "Cooperativeness",
        }
    }

    /// The two poles in storage order: negative value first, positive second.
    pub fn poles(self) -> (&'static str, &'static str) {
        match self {
            Self::Directness => ("Indirect", "Direct"),
            Self::Concreteness => ("Abstract", "Concrete"),
            Self::Confidence => ("Cautious", "Assertive"),
            Self::Emotionality => ("Factual", "Emotional"),
            Self::Cooperativeness => ("Confrontational", "Cooperative"),
        }
    }
}

/// Values run from -100 (the first pole) through 0 (neutral) to +100 (the
/// second pole). The struct is serializable so a later UI/store can persist
/// the controls without introducing a second settings format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RhetoricalControls {
    pub directness: i32,
    pub concreteness: i32,
    pub confidence: i32,
    pub emotionality: i32,
    pub cooperativeness: i32,
}

impl RhetoricalControls {
    pub fn value(&self, dimension: RhetoricalDimension) -> i32 {
        match dimension {
            RhetoricalDimension::Directness => self.directness,
            RhetoricalDimension::Concreteness => self.concreteness,
            RhetoricalDimension::Confidence => self.confidence,
            RhetoricalDimension::Emotionality => self.emotionality,
            RhetoricalDimension::Cooperativeness => self.cooperativeness,
        }
    }

    /// Set one dimension, clamping out-of-range values at the documented
    /// poles. Other dimensions are left untouched.
    pub fn set(&mut self, dimension: RhetoricalDimension, value: i32) {
        let value = value.clamp(-RHETORICAL_LIMIT, RHETORICAL_LIMIT);
        match dimension {
            RhetoricalDimension::Directness => self.directness = value,
            RhetoricalDimension::Concreteness => self.concreteness = value,
            RhetoricalDimension::Confidence => self.confidence = value,
            RhetoricalDimension::Emotionality => self.emotionality = value,
            RhetoricalDimension::Cooperativeness => self.cooperativeness = value,
        }
    }

    pub fn is_neutral(&self) -> bool {
        RhetoricalDimension::ALL
            .iter()
            .all(|dimension| self.value(*dimension) == 0)
    }

    /// The explicit strength band used in the generated rule. Keeping this
    /// visible makes a small correction different from a strong stylistic
    /// intervention instead of treating every non-zero value alike.
    pub fn strength(value: i32) -> &'static str {
        match value.unsigned_abs() {
            0 => "Neutral",
            1..=33 => "Weak",
            34..=66 => "Moderate",
            _ => "Strong",
        }
    }

    /// Translate the current values into generation rules. Neutral dimensions
    /// are omitted, so `Some(RhetoricalControls::default())` is also a no-op.
    pub fn instructions(&self) -> Vec<String> {
        let mut rules = Vec::new();
        for dimension in RhetoricalDimension::ALL {
            let value = self.value(dimension);
            let rule = match (dimension, value.cmp(&0)) {
                (RhetoricalDimension::Directness, std::cmp::Ordering::Less) => {
                    "Prefer indirect, qualified phrasing and avoid direct accusations."
                }
                (RhetoricalDimension::Directness, std::cmp::Ordering::Greater) => {
                    "Use direct, unambiguous phrasing and state requests plainly."
                }
                (RhetoricalDimension::Concreteness, std::cmp::Ordering::Less) => {
                    "Use abstract framing and general principles; add examples only when they clarify the argument."
                }
                (RhetoricalDimension::Concreteness, std::cmp::Ordering::Greater) => {
                    "Prefer concrete details, observable terms and useful examples."
                }
                (RhetoricalDimension::Confidence, std::cmp::Ordering::Less) => {
                    "Use cautious, hedged language and acknowledge uncertainty explicitly."
                }
                (RhetoricalDimension::Confidence, std::cmp::Ordering::Greater) => {
                    "State conclusions confidently where evidence supports them; do not overclaim."
                }
                (RhetoricalDimension::Emotionality, std::cmp::Ordering::Less) => {
                    "Keep the language factual, impersonal and free of emotional framing."
                }
                (RhetoricalDimension::Emotionality, std::cmp::Ordering::Greater) => {
                    "Use emotionally resonant language while preserving the facts."
                }
                (RhetoricalDimension::Cooperativeness, std::cmp::Ordering::Less) => {
                    "Challenge opposing positions directly while remaining respectful."
                }
                (RhetoricalDimension::Cooperativeness, std::cmp::Ordering::Greater) => {
                    "Acknowledge shared goals and invite collaboration."
                }
                (_, std::cmp::Ordering::Equal) => continue,
            };
            rules.push(format!(
                "{} {} rule: {}",
                Self::strength(value),
                dimension.id(),
                rule
            ));
        }
        rules
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_controls_emit_no_rules() {
        let controls = RhetoricalControls::default();
        assert!(controls.is_neutral());
        assert!(controls.instructions().is_empty());
    }

    #[test]
    fn values_are_clamped_without_touching_other_dimensions() {
        let mut controls = RhetoricalControls::default();
        controls.set(RhetoricalDimension::Directness, 500);
        controls.set(RhetoricalDimension::Concreteness, -500);
        controls.set(RhetoricalDimension::Confidence, 25);
        assert_eq!(controls.directness, 100);
        assert_eq!(controls.concreteness, -100);
        assert_eq!(controls.confidence, 25);
        assert_eq!(controls.emotionality, 0);
        assert_eq!(controls.cooperativeness, 0);
    }

    #[test]
    fn every_dimension_maps_to_its_own_pole_rules() {
        let mut controls = RhetoricalControls::default();
        for dimension in RhetoricalDimension::ALL {
            controls.set(dimension, -1);
            let negative = controls.instructions();
            assert_eq!(negative.len(), 1);
            assert!(!negative[0].is_empty());
            controls.set(dimension, 0);
            controls.set(dimension, 1);
            let positive = controls.instructions();
            assert_eq!(positive.len(), 1);
            assert_ne!(negative, positive);
            controls.set(dimension, 0);
        }
        assert!(controls.is_neutral());
    }

    #[test]
    fn rules_compose_in_dimension_order() {
        let mut controls = RhetoricalControls::default();
        controls.set(RhetoricalDimension::Directness, 100);
        controls.set(RhetoricalDimension::Concreteness, -100);
        controls.set(RhetoricalDimension::Confidence, 100);
        let rules = controls.instructions();
        assert_eq!(rules.len(), 3);
        assert!(rules[0].contains("direct"));
        assert!(rules[1].contains("abstract"));
        assert!(rules[2].contains("confidently"));
    }

    #[test]
    fn strength_changes_the_rule_without_changing_neutrality() {
        let mut controls = RhetoricalControls::default();
        controls.set(RhetoricalDimension::Directness, -1);
        let weak = controls.instructions();
        controls.set(RhetoricalDimension::Directness, -50);
        let moderate = controls.instructions();
        controls.set(RhetoricalDimension::Directness, -100);
        let strong = controls.instructions();
        assert!(weak[0].starts_with("Weak directness rule:"));
        assert!(moderate[0].starts_with("Moderate directness rule:"));
        assert!(strong[0].starts_with("Strong directness rule:"));
        assert_ne!(weak, moderate);
        assert_ne!(moderate, strong);
        controls.set(RhetoricalDimension::Directness, 0);
        assert!(controls.instructions().is_empty());
        assert_eq!(RhetoricalControls::strength(i32::MIN), "Strong");
    }

    #[test]
    fn controls_round_trip_through_json() {
        let mut controls = RhetoricalControls::default();
        controls.set(RhetoricalDimension::Emotionality, -75);
        controls.set(RhetoricalDimension::Cooperativeness, 60);
        let json = serde_json::to_string(&controls).unwrap();
        let decoded: RhetoricalControls = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, controls);
    }
}
