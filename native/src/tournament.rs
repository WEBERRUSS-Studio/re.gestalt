//! Variant Tournament — the pure, deterministic core of handoff §2I.
//!
//! The model deliberately does not write an editor buffer. It records named
//! variants, user scores, weighted rankings, recombination parents, and the
//! user's explicit continuation choice. The GTK layer turns that choice into
//! the existing reviewable edit proposal; this module never does so itself.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

pub const INVALID_WEIGHTS: &str = "invalid_weights";
pub const INVALID_SCORES: &str = "invalid_scores";
pub const INVALID_TOURNAMENT: &str = "invalid_tournament";

/// The four user-facing comparison criteria, in weight-array order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Criterion {
    Clarity,
    Concision,
    Tone,
    Originality,
}

impl Criterion {
    pub const ALL: [Self; 4] = [
        Self::Clarity,
        Self::Concision,
        Self::Tone,
        Self::Originality,
    ];

    /// English msgid; the widget layer translates it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Clarity => "Clarity",
            Self::Concision => "Concision",
            Self::Tone => "Tone",
            Self::Originality => "Originality",
        }
    }
}

/// Percentage weights. They must sum to exactly 100 so a weighted score is
/// directly interpretable on the usual 0–100 scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Weights {
    pub clarity: u32,
    pub concision: u32,
    pub tone: u32,
    pub originality: u32,
}

impl Weights {
    pub const DEFAULT: Self = Self {
        clarity: 40,
        concision: 30,
        tone: 20,
        originality: 10,
    };

    pub fn new(values: [u32; 4]) -> Result<Self, String> {
        let weights = Self {
            clarity: values[0],
            concision: values[1],
            tone: values[2],
            originality: values[3],
        };
        if weights.as_array().iter().sum::<u32>() != 100 {
            return Err(INVALID_WEIGHTS.to_string());
        }
        Ok(weights)
    }

    pub fn as_array(self) -> [u32; 4] {
        [self.clarity, self.concision, self.tone, self.originality]
    }

    fn get(self, criterion: Criterion) -> u32 {
        match criterion {
            Criterion::Clarity => self.clarity,
            Criterion::Concision => self.concision,
            Criterion::Tone => self.tone,
            Criterion::Originality => self.originality,
        }
    }
}

impl Default for Weights {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A 0–100 score for each criterion. Scores are integers at the UI boundary;
/// the weighted result retains hundredths for deterministic ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scores {
    pub clarity: u8,
    pub concision: u8,
    pub tone: u8,
    pub originality: u8,
}

impl Scores {
    pub fn new(values: [u8; 4]) -> Result<Self, String> {
        if values.iter().any(|score| *score > 100) {
            return Err(INVALID_SCORES.to_string());
        }
        Ok(Self {
            clarity: values[0],
            concision: values[1],
            tone: values[2],
            originality: values[3],
        })
    }

    pub fn as_array(self) -> [u8; 4] {
        [self.clarity, self.concision, self.tone, self.originality]
    }

    pub fn get(self, criterion: Criterion) -> u8 {
        match criterion {
            Criterion::Clarity => self.clarity,
            Criterion::Concision => self.concision,
            Criterion::Tone => self.tone,
            Criterion::Originality => self.originality,
        }
    }

    fn validate(self) -> Result<(), String> {
        Self::new(self.as_array()).map(|_| ())
    }
}

impl Default for Scores {
    fn default() -> Self {
        Self {
            clarity: 50,
            concision: 50,
            tone: 50,
            originality: 50,
        }
    }
}

/// The model-facing shape shared by generation and recombination responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantDraft {
    pub name: String,
    pub intended_effect: String,
    pub text: String,
}

impl VariantDraft {
    pub fn new(name: &str, intended_effect: &str, text: &str) -> Self {
        Self {
            name: name.to_string(),
            intended_effect: intended_effect.to_string(),
            text: text.to_string(),
        }
    }
}

/// A stored variant. `parents` is empty for round one and contains the two
/// finalist ids for a recombined round, making the lineage inspectable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    pub id: String,
    pub name: String,
    pub intended_effect: String,
    pub text: String,
    pub round: u32,
    pub parents: Vec<String>,
}

/// One variant's weighted result. `weighted_score` is in hundredths of a
/// point: 8_000 means 80.00/100. Keeping the integer avoids float ties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoredVariant {
    pub id: String,
    pub scores: Scores,
    pub weighted_score: u32,
}

impl ScoredVariant {
    pub fn score_percent(&self) -> f64 {
        self.weighted_score as f64 / 100.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ranking {
    pub round: u32,
    pub ordered: Vec<ScoredVariant>,
}

/// A two-round tournament. Round one produces the initial variants; comparing
/// them selects the top two; recombination produces round two; comparing round
/// two enables the explicit final choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tournament {
    source: String,
    rounds: Vec<Vec<Variant>>,
    ranking: Option<Ranking>,
    continuation: Option<String>,
}

impl Tournament {
    pub fn new(source: &str) -> Result<Self, String> {
        if source.trim().is_empty() {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        Ok(Self {
            source: source.to_string(),
            rounds: Vec::new(),
            ranking: None,
            continuation: None,
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn rounds(&self) -> &[Vec<Variant>] {
        &self.rounds
    }

    pub fn current_round_number(&self) -> u32 {
        self.rounds.len() as u32
    }

    pub fn current_round(&self) -> &[Variant] {
        self.rounds.last().map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn ranking(&self) -> Option<&Ranking> {
        self.ranking.as_ref()
    }

    pub fn variant(&self, id: &str) -> Option<&Variant> {
        self.rounds
            .iter()
            .flatten()
            .find(|variant| variant.id == id)
    }

    pub fn add_initial_round(&mut self, drafts: Vec<VariantDraft>) -> Result<(), String> {
        if !self.rounds.is_empty() || drafts.len() < 2 {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        validate_drafts(&drafts)?;
        let variants = drafts
            .into_iter()
            .enumerate()
            .map(|(index, draft)| Variant {
                id: format!("r1v{}", index + 1),
                name: draft.name,
                intended_effect: draft.intended_effect,
                text: draft.text,
                round: 1,
                parents: Vec::new(),
            })
            .collect();
        self.rounds.push(variants);
        self.ranking = None;
        self.continuation = None;
        Ok(())
    }

    /// Score every variant in the current round and rank them. Ties are
    /// resolved by variant id, never by hash-map or model-response order.
    pub fn compare(
        &mut self,
        weights: Weights,
        scores: &BTreeMap<String, Scores>,
    ) -> Result<Vec<ScoredVariant>, String> {
        if self.continuation.is_some() || self.current_round().len() < 2 {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        // Weights::new is the constructor boundary; this also protects the
        // public fields when a caller deserializes or constructs one directly.
        Weights::new(weights.as_array())?;
        let current_ids: HashSet<&str> = self
            .current_round()
            .iter()
            .map(|variant| variant.id.as_str())
            .collect();
        if scores.keys().any(|id| !current_ids.contains(id.as_str())) {
            return Err(INVALID_SCORES.to_string());
        }

        let mut ordered = Vec::with_capacity(self.current_round().len());
        for variant in self.current_round() {
            let score = scores
                .get(&variant.id)
                .copied()
                .ok_or_else(|| INVALID_SCORES.to_string())?;
            score.validate()?;
            let weighted_score = Criterion::ALL
                .iter()
                .map(|criterion| score.get(*criterion) as u32 * weights.get(*criterion))
                .sum();
            ordered.push(ScoredVariant {
                id: variant.id.clone(),
                scores: score,
                weighted_score,
            });
        }
        ordered.sort_by(|a, b| {
            b.weighted_score
                .cmp(&a.weighted_score)
                .then_with(|| a.id.cmp(&b.id))
        });
        self.ranking = Some(Ranking {
            round: self.current_round_number(),
            ordered: ordered.clone(),
        });
        Ok(ordered)
    }

    /// The best two variants from the latest comparison, in ranking order.
    pub fn finalist_variants(&self) -> Vec<Variant> {
        let Some(ranking) = &self.ranking else {
            return Vec::new();
        };
        ranking
            .ordered
            .iter()
            .take(2)
            .filter_map(|scored| self.variant(&scored.id).cloned())
            .collect()
    }

    pub fn can_recombine(&self) -> bool {
        self.rounds.len() == 1
            && self
                .ranking
                .as_ref()
                .is_some_and(|ranking| ranking.round == 1)
            && self.finalist_variants().len() == 2
            && self.continuation.is_none()
    }

    /// Add round two from exactly the two ranked finalists. The new variants
    /// must be distinct from one another and from both parent texts.
    pub fn recombine(&mut self, drafts: Vec<VariantDraft>) -> Result<(), String> {
        if !self.can_recombine() || drafts.len() != 2 {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        validate_drafts(&drafts)?;
        let parents = self.finalist_variants();
        if drafts
            .iter()
            .any(|draft| parents.iter().any(|parent| parent.text == draft.text))
        {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        let parent_ids: Vec<String> = parents.into_iter().map(|variant| variant.id).collect();
        let round = self.current_round_number() + 1;
        let variants = drafts
            .into_iter()
            .enumerate()
            .map(|(index, draft)| Variant {
                id: format!("r{round}v{}", index + 1),
                name: draft.name,
                intended_effect: draft.intended_effect,
                text: draft.text,
                round,
                parents: parent_ids.clone(),
            })
            .collect();
        self.rounds.push(variants);
        self.ranking = None;
        self.continuation = None;
        Ok(())
    }

    pub fn can_compare(&self) -> bool {
        self.current_round().len() >= 2 && self.continuation.is_none()
    }

    /// A continuation choice becomes available only after round two has been
    /// compared. No choice is inferred from the ranking.
    pub fn can_choose(&self) -> bool {
        self.rounds.len() >= 2
            && self.continuation.is_none()
            && self
                .ranking
                .as_ref()
                .is_some_and(|ranking| ranking.round == self.current_round_number())
    }

    pub fn choose_continuation(&mut self, id: &str) -> Result<Variant, String> {
        if !self.can_choose() || !self.current_round().iter().any(|variant| variant.id == id) {
            return Err(INVALID_TOURNAMENT.to_string());
        }
        let variant = self
            .current_round()
            .iter()
            .find(|variant| variant.id == id)
            .cloned()
            .ok_or_else(|| INVALID_TOURNAMENT.to_string())?;
        self.continuation = Some(id.to_string());
        Ok(variant)
    }

    pub fn continuation(&self) -> Option<&Variant> {
        let id = self.continuation.as_deref()?;
        self.variant(id)
    }

    /// Scores or weights changed after a comparison. The variants and their
    /// lineage stay intact, but the old ranking can no longer authorize a
    /// recombination or final choice.
    pub fn invalidate_ranking(&mut self) {
        if self.continuation.is_none() {
            self.ranking = None;
        }
    }

    pub fn ranked_score(&self, id: &str) -> Option<u32> {
        self.ranking
            .as_ref()?
            .ordered
            .iter()
            .find(|scored| scored.id == id)
            .map(|scored| scored.weighted_score)
    }
}

fn validate_drafts(drafts: &[VariantDraft]) -> Result<(), String> {
    let mut names = HashSet::new();
    let mut texts = HashSet::new();
    for draft in drafts {
        if draft.name.trim().is_empty()
            || draft.intended_effect.trim().is_empty()
            || draft.text.trim().is_empty()
            || !names.insert(draft.name.trim())
            || !texts.insert(draft.text.trim())
        {
            return Err(INVALID_TOURNAMENT.to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, text: &str) -> VariantDraft {
        VariantDraft::new(name, "test intended effect", text)
    }

    fn scores(values: [u8; 4]) -> Scores {
        Scores::new(values).unwrap()
    }

    fn initial() -> Tournament {
        let mut tournament = Tournament::new("Source text").unwrap();
        tournament
            .add_initial_round(vec![
                draft("Clear", "clear text"),
                draft("Brief", "brief text"),
                draft("Bold", "bold text"),
            ])
            .unwrap();
        tournament
    }

    fn all_scores(tournament: &Tournament, values: [u8; 4]) -> BTreeMap<String, Scores> {
        tournament
            .current_round()
            .iter()
            .map(|variant| (variant.id.clone(), scores(values)))
            .collect()
    }

    #[test]
    fn default_weights_match_the_handoff_example() {
        assert_eq!(Weights::default().as_array(), [40, 30, 20, 10]);
        assert!(Weights::new([40, 30, 20, 10]).is_ok());
        assert!(Weights::new([40, 30, 20, 11]).is_err());
        assert!(Scores::new([0, 100, 50, 101]).is_err());
    }

    #[test]
    fn weighted_comparison_uses_all_criteria_and_hundredths() {
        let mut tournament = initial();
        let mut input = all_scores(&tournament, [0; 4]);
        input.insert("r1v1".to_string(), scores([90, 80, 70, 60]));
        input.insert("r1v2".to_string(), scores([50, 50, 50, 50]));
        input.insert("r1v3".to_string(), scores([10, 20, 30, 40]));
        let ranked = tournament.compare(Weights::default(), &input).unwrap();
        assert_eq!(ranked[0].id, "r1v1");
        // 90*40 + 80*30 + 70*20 + 60*10 = 8000 hundredths.
        assert_eq!(ranked[0].weighted_score, 8_000);
        assert_eq!(ranked[0].score_percent(), 80.0);
        assert_eq!(ranked[1].id, "r1v2");
        assert_eq!(ranked[2].id, "r1v3");
    }

    #[test]
    fn comparison_requires_complete_current_scores() {
        let mut tournament = initial();
        let mut input = all_scores(&tournament, [50; 4]);
        input.remove("r1v2");
        assert!(tournament.compare(Weights::default(), &input).is_err());
        input.insert("r1v2".to_string(), scores([50; 4]));
        input.insert("other".to_string(), scores([50; 4]));
        assert!(tournament.compare(Weights::default(), &input).is_err());
    }

    #[test]
    fn ties_have_a_stable_id_order() {
        let mut tournament = initial();
        let input = all_scores(&tournament, [50; 4]);
        let ranked = tournament.compare(Weights::default(), &input).unwrap();
        let ids: Vec<&str> = ranked.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["r1v1", "r1v2", "r1v3"]);
    }

    #[test]
    fn recombination_uses_the_best_two_and_preserves_parents() {
        let mut tournament = initial();
        let mut input = all_scores(&tournament, [0; 4]);
        input.insert("r1v1".to_string(), scores([90, 90, 90, 90]));
        input.insert("r1v2".to_string(), scores([80, 80, 80, 80]));
        input.insert("r1v3".to_string(), scores([70, 70, 70, 70]));
        tournament.compare(Weights::default(), &input).unwrap();
        let finalists = tournament.finalist_variants();
        assert_eq!(
            finalists.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(),
            ["r1v1", "r1v2"]
        );
        tournament
            .recombine(vec![
                draft("Synthesis", "combined text"),
                draft("Contrast", "contrasting text"),
            ])
            .unwrap();
        assert_eq!(tournament.current_round_number(), 2);
        assert!(
            tournament
                .current_round()
                .iter()
                .all(|variant| { variant.parents == ["r1v1".to_string(), "r1v2".to_string()] })
        );
        assert!(tournament.ranking().is_none());
        assert!(!tournament.can_choose());
    }

    #[test]
    fn recombination_rejects_duplicate_or_parent_text() {
        let mut tournament = initial();
        let input = all_scores(&tournament, [50; 4]);
        tournament.compare(Weights::default(), &input).unwrap();
        assert!(
            tournament
                .recombine(vec![draft("One", "clear text"), draft("Two", "new text")])
                .is_err()
        );
        assert!(
            tournament
                .recombine(vec![draft("One", "new one"), draft("Two", "new two")])
                .is_ok()
        );
    }

    #[test]
    fn final_choice_is_explicit_and_limited_to_the_compared_round() {
        let mut tournament = initial();
        assert!(tournament.choose_continuation("r1v1").is_err());
        let input = all_scores(&tournament, [50; 4]);
        tournament.compare(Weights::default(), &input).unwrap();
        assert!(tournament.choose_continuation("r1v1").is_err());
        tournament
            .recombine(vec![draft("One", "new one"), draft("Two", "new two")])
            .unwrap();
        let input = all_scores(&tournament, [50; 4]);
        tournament.compare(Weights::default(), &input).unwrap();
        assert!(tournament.can_choose());
        let chosen = tournament.choose_continuation("r2v2").unwrap();
        assert_eq!(chosen.id, "r2v2");
        assert_eq!(tournament.continuation().unwrap().text, "new two");
        assert!(tournament.choose_continuation("r2v1").is_err());
    }

    #[test]
    fn changing_scores_invalidates_authorization_but_not_lineage() {
        let mut tournament = initial();
        let input = all_scores(&tournament, [50; 4]);
        tournament.compare(Weights::default(), &input).unwrap();
        tournament.invalidate_ranking();
        assert!(!tournament.can_recombine());
        assert_eq!(tournament.rounds().len(), 1);
        tournament.compare(Weights::default(), &input).unwrap();
        assert!(tournament.can_recombine());
    }

    #[test]
    fn generation_requires_named_distinct_nonempty_variants() {
        let mut tournament = Tournament::new("source").unwrap();
        assert!(
            tournament
                .add_initial_round(vec![draft("Same", "text"), draft("Same", "other")])
                .is_err()
        );
        assert!(
            tournament
                .add_initial_round(vec![draft("One", "text"), draft("Two", "text")])
                .is_err()
        );
        assert!(
            tournament
                .add_initial_round(vec![draft("One", "text"), draft("Two", "")])
                .is_err()
        );
        assert!(
            tournament
                .add_initial_round(vec![draft("One", "text"), draft("Two", "other")])
                .is_ok()
        );
    }
}
