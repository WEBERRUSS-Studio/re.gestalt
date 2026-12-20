// context.rs — editor context tags and their request-boundary projection
// (AW-B02).
//
// Offsets are CHARACTER offsets, matching GtkTextBuffer. Excluded spans are
// removed only from the text sent to the model; they remain in the editor.
// Frozen spans are returned verbatim for the assembler's existing freeze
// instruction slot. No function in this module writes the document.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSpan {
    pub start: usize,
    pub end: usize,
}

impl TextSpan {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    fn valid_for(&self, char_len: usize) -> bool {
        self.start < self.end && self.end <= char_len
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTags {
    pub excluded: Vec<TextSpan>,
    pub frozen: Vec<TextSpan>,
}

/// The exact request inputs produced from one document snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestProjection {
    pub text: String,
    pub freeze: Vec<String>,
    /// For each character in `text`, the index of that character in the
    /// original document. This lets plan anchors be checked against both
    /// snapshots without guessing across an excluded range.
    pub(crate) source_char_indexes: Vec<usize>,
}

impl RequestProjection {
    /// Map a byte range in the projected snapshot to the corresponding
    /// character range in the source snapshot. A range spanning an excluded
    /// gap does not map to the same text and is rejected by the caller.
    pub(crate) fn source_char_range(
        &self,
        projected: &str,
        start_byte: usize,
        end_byte: usize,
    ) -> Option<(usize, usize)> {
        if projected != self.text
            || start_byte > end_byte
            || end_byte > projected.len()
            || !projected.is_char_boundary(start_byte)
            || !projected.is_char_boundary(end_byte)
        {
            return None;
        }
        let start_char = projected[..start_byte].chars().count();
        let end_char = projected[..end_byte].chars().count();
        if start_char >= end_char || end_char > self.source_char_indexes.len() {
            return None;
        }
        let source_start = *self.source_char_indexes.get(start_char)?;
        let source_end = self.source_char_indexes.get(end_char - 1)? + 1;
        Some((source_start, source_end))
    }
}

/// A targeted edit projection. `start`/`end` are character offsets in
/// `document`; the caller can derive its surrounding context from that same
/// filtered snapshot. The original selection range remains the apply target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionProjection {
    pub document: String,
    pub selection: String,
    pub start: usize,
    pub end: usize,
    pub freeze: Vec<String>,
}

impl ContextTags {
    /// Validate ranges and reject ambiguous exclusion/freeze conflicts. The
    /// caller can keep the previous valid tags when this returns an error.
    pub fn validate(&self, char_len: usize) -> Result<(), String> {
        for span in self.excluded.iter().chain(&self.frozen) {
            if !span.valid_for(char_len) {
                return Err(format!(
                    "Context span {}..{} is outside the document",
                    span.start, span.end
                ));
            }
        }
        let excluded = normalize(&self.excluded)?;
        let frozen = normalize(&self.frozen)?;
        if excluded
            .iter()
            .any(|left| frozen.iter().any(|right| left.overlaps(right)))
        {
            return Err("A passage cannot be both excluded and frozen".to_string());
        }
        Ok(())
    }

    /// Project a whole-document context without changing the source snapshot.
    pub fn project(&self, text: &str) -> Result<RequestProjection, String> {
        let char_len = text.chars().count();
        self.validate(char_len)?;
        let excluded = normalize(&self.excluded)?;
        let exclusion_mask = exclusion_mask(text, &excluded)?;
        let mut source_char_indexes = Vec::new();
        let mut projected = String::with_capacity(text.len());
        for (index, ch) in text.chars().enumerate() {
            if !exclusion_mask[index] {
                source_char_indexes.push(index);
                projected.push(ch);
            }
        }
        Ok(RequestProjection {
            text: projected,
            freeze: frozen_passages(text, &self.frozen)?,
            source_char_indexes,
        })
    }

    /// Project a targeted edit against the original document. An exclusion
    /// inside the edited selection is rejected: silently rewriting a different
    /// remaining substring would make the proposal's apply target ambiguous.
    pub fn project_selection(
        &self,
        text: &str,
        selection: TextSpan,
    ) -> Result<SelectionProjection, String> {
        self.project_selection_impl(text, selection, true)
    }

    /// Project a read-only analysis selection. Unlike an edit, an analysis
    /// does not splice the selection back into the document, so excluded
    /// passages may be removed from the request instead of making the whole
    /// analysis fail. The original range remains the identity of the capture.
    pub fn project_analysis_selection(
        &self,
        text: &str,
        selection: TextSpan,
    ) -> Result<SelectionProjection, String> {
        self.project_selection_impl(text, selection, false)
    }

    fn project_selection_impl(
        &self,
        text: &str,
        selection: TextSpan,
        reject_excluded: bool,
    ) -> Result<SelectionProjection, String> {
        let char_len = text.chars().count();
        self.validate(char_len)?;
        if !selection.valid_for(char_len) {
            return Err("The edited selection is outside the document".to_string());
        }
        let excluded = normalize(&self.excluded)?;
        if reject_excluded && excluded.iter().any(|span| span.overlaps(&selection)) {
            return Err("The edited selection overlaps an excluded passage".to_string());
        }

        let projected = self.project(text)?;
        let excluded_chars = exclusion_mask(text, &excluded)?;
        let map_boundary = |boundary: usize| {
            boundary
                - excluded_chars[..boundary]
                    .iter()
                    .filter(|removed| **removed)
                    .count()
        };
        let start = map_boundary(selection.start);
        let end = map_boundary(selection.end);
        let filtered_chars: Vec<char> = projected.text.chars().collect();
        Ok(SelectionProjection {
            selection: filtered_chars[start..end].iter().collect(),
            document: projected.text,
            start,
            end,
            freeze: projected.freeze,
        })
    }
}

fn normalize(spans: &[TextSpan]) -> Result<Vec<TextSpan>, String> {
    let mut spans = spans.to_vec();
    if spans.iter().any(|span| span.start >= span.end) {
        return Err("A context span must have a non-empty range".to_string());
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<TextSpan> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
        } else {
            merged.push(span);
        }
    }
    Ok(merged)
}

fn exclusion_mask(text: &str, spans: &[TextSpan]) -> Result<Vec<bool>, String> {
    let char_len = text.chars().count();
    if spans.iter().any(|span| !span.valid_for(char_len)) {
        return Err("A context span is outside the document".to_string());
    }
    let mut excluded = vec![false; char_len];
    for span in spans {
        for removed in excluded.iter_mut().take(span.end).skip(span.start) {
            *removed = true;
        }
    }
    Ok(excluded)
}

/// Remove excluded character ranges while preserving every other character
/// byte-for-byte. Invalid ranges fail closed with an error, never with a
/// partial context that could accidentally send excluded text.
pub fn filter_excluded(text: &str, spans: &[TextSpan]) -> Result<String, String> {
    let spans = normalize(spans)?;
    let excluded = exclusion_mask(text, &spans)?;
    Ok(text
        .chars()
        .enumerate()
        .filter(|(index, _)| !excluded[*index])
        .map(|(_, ch)| ch)
        .collect())
}

/// Extract frozen passages in source order. Overlapping frozen ranges are
/// coalesced so the model receives one verbatim island, not duplicate text.
pub fn frozen_passages(text: &str, spans: &[TextSpan]) -> Result<Vec<String>, String> {
    let char_len = text.chars().count();
    if spans.iter().any(|span| !span.valid_for(char_len)) {
        return Err("A frozen span is outside the document".to_string());
    }
    let spans = normalize(spans)?;
    let chars: Vec<char> = text.chars().collect();
    Ok(spans
        .into_iter()
        .map(|span| chars[span.start..span.end].iter().collect())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_remove_only_the_selected_characters() {
        let text = "keep this, exclude this, keep this too";
        let start = text.find("exclude").unwrap();
        let end = text.find(", keep").unwrap();
        let spans = vec![TextSpan::new(start, end)];
        assert_eq!(
            filter_excluded(text, &spans).unwrap(),
            "keep this, , keep this too"
        );
        assert_eq!(text, "keep this, exclude this, keep this too");
    }

    #[test]
    fn offsets_are_characters_not_utf8_bytes() {
        let text = "a\u{df}b secret c";
        let spans = vec![TextSpan::new(4, 10)];
        assert_eq!(filter_excluded(text, &spans).unwrap(), "a\u{df}b  c");
        assert_eq!(
            frozen_passages(text, &[TextSpan::new(0, 3)]).unwrap(),
            vec!["a\u{df}b"]
        );
    }

    #[test]
    fn overlapping_exclusions_are_coalesced() {
        let text = "abcdef";
        let spans = vec![TextSpan::new(1, 4), TextSpan::new(3, 5)];
        assert_eq!(filter_excluded(text, &spans).unwrap(), "af");
    }

    #[test]
    fn invalid_exclusions_fail_closed() {
        assert!(filter_excluded("secret", &[TextSpan::new(2, 99)]).is_err());
        assert!(filter_excluded("secret", &[TextSpan::new(3, 3)]).is_err());
    }

    #[test]
    fn frozen_passages_are_verbatim_and_ordered() {
        let text = "one two three";
        let spans = vec![TextSpan::new(8, 13), TextSpan::new(0, 3)];
        assert_eq!(frozen_passages(text, &spans).unwrap(), vec!["one", "three"]);
    }

    #[test]
    fn exclusion_and_freeze_conflicts_are_rejected() {
        let tags = ContextTags {
            excluded: vec![TextSpan::new(0, 4)],
            frozen: vec![TextSpan::new(2, 6)],
        };
        assert!(tags.validate(10).is_err());
        assert!(tags.project("abcdefghij").is_err());
    }

    #[test]
    fn whole_document_projection_keeps_exclusions_and_freeze_separate() {
        let tags = ContextTags {
            excluded: vec![TextSpan::new(4, 7)],
            frozen: vec![TextSpan::new(0, 3)],
        };
        let projected = tags.project("one two three").unwrap();
        assert_eq!(projected.text, "one  three");
        assert_eq!(projected.freeze, vec!["one"]);
    }

    #[test]
    fn selection_projection_maps_offsets_after_exclusions() {
        let tags = ContextTags {
            excluded: vec![TextSpan::new(2, 4)],
            frozen: vec![],
        };
        let projected = tags
            .project_selection("aaXXbbSELECTcc", TextSpan::new(6, 12))
            .unwrap();
        assert_eq!(projected.document, "aabbSELECTcc");
        assert_eq!(projected.selection, "SELECT");
        assert_eq!((projected.start, projected.end), (4, 10));
    }

    #[test]
    fn selection_overlapping_an_exclusion_is_rejected() {
        let tags = ContextTags {
            excluded: vec![TextSpan::new(2, 4)],
            frozen: vec![],
        };
        assert!(
            tags.project_selection("aaXXbbSELECTcc", TextSpan::new(3, 8))
                .is_err()
        );
    }

    #[test]
    fn analysis_selection_removes_exclusions_without_an_edit_fallback() {
        let tags = ContextTags {
            excluded: vec![TextSpan::new(6, 12)],
            frozen: vec![],
        };
        let projected = tags
            .project_analysis_selection("aaXXbbSELECTcc", TextSpan::new(4, 14))
            .unwrap();
        assert_eq!(projected.document, "aaXXbbcc");
        assert_eq!(projected.selection, "bbcc");
        assert_eq!((projected.start, projected.end), (4, 8));
        assert!(
            tags.project_selection("aaXXbbSELECTcc", TextSpan::new(4, 14))
                .is_err()
        );
    }

    #[test]
    fn default_projection_is_byte_identical() {
        let projected = ContextTags::default().project("a\u{df}b\n").unwrap();
        assert_eq!(projected.text, "a\u{df}b\n");
        assert!(projected.freeze.is_empty());
    }
}
