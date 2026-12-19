//! Non-destructive writing variants and their semantic fragment stash.
//!
//! A variant is an immutable node in a per-document branch history. Generating
//! or editing from a variant appends children; it never rewrites the parent.
//! The stash keeps exact fragments with their source variant so a discarded
//! alternative can still contribute a sentence to the final draft.

use serde_json::Value;

use crate::prompt_build::{self, PromptSelections};

pub const INVALID_VARIANT_RESPONSE: &str = "invalid_variant_response";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantMode {
    Distinct,
    Dialectical,
}

impl VariantMode {
    pub fn count(self) -> usize {
        match self {
            Self::Distinct => 3,
            Self::Dialectical => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pole {
    Thesis,
    Antithesis,
}

impl Pole {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "thesis" | "pro" => Some(Self::Thesis),
            "antithesis" | "contra" | "counter" => Some(Self::Antithesis),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Thesis => "Thesis",
            Self::Antithesis => "Antithesis",
        }
    }
}

/// One validated alternative returned by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedVariant {
    pub label: String,
    pub text: String,
    pub pole: Option<Pole>,
}

/// An immutable variant node. `source_text` records the exact text used for
/// this generation, including unsaved edits made in the variant editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    pub id: u64,
    pub parent_id: Option<u64>,
    pub label: String,
    pub text: String,
    pub source_text: String,
    pub pole: Option<Pole>,
    pub discarded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    pub id: u64,
    pub variant_id: u64,
    pub text: String,
}

/// Session-local branch history and stash for one editor document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantBook {
    variants: Vec<Variant>,
    stash: Vec<StashEntry>,
    next_variant_id: u64,
    next_stash_id: u64,
}

impl Default for VariantBook {
    fn default() -> Self {
        Self {
            variants: Vec::new(),
            stash: Vec::new(),
            next_variant_id: 1,
            next_stash_id: 1,
        }
    }
}

impl VariantBook {
    pub fn variants(&self) -> &[Variant] {
        &self.variants
    }

    pub fn stash(&self) -> &[StashEntry] {
        &self.stash
    }

    pub fn get(&self, id: u64) -> Option<&Variant> {
        self.variants.iter().find(|variant| variant.id == id)
    }

    pub fn stash_entry(&self, id: u64) -> Option<&StashEntry> {
        self.stash.iter().find(|entry| entry.id == id)
    }

    fn allocate_variant(&mut self) -> u64 {
        let id = self.next_variant_id;
        self.next_variant_id = self.next_variant_id.wrapping_add(1);
        id
    }

    fn allocate_stash(&mut self) -> u64 {
        let id = self.next_stash_id;
        self.next_stash_id = self.next_stash_id.wrapping_add(1);
        id
    }

    /// Append a generated round without changing the parent or any sibling.
    /// Validation happens before allocation, so a bad response is atomic.
    pub fn add_generated(
        &mut self,
        parent_id: Option<u64>,
        source_text: &str,
        mode: VariantMode,
        generated: Vec<GeneratedVariant>,
    ) -> Result<Vec<u64>, String> {
        if let Some(parent_id) = parent_id
            && self.get(parent_id).is_none()
        {
            return Err("parent variant does not exist".to_string());
        }
        validate_generated(mode, &generated)?;
        let mut ids = Vec::with_capacity(generated.len());
        for item in generated {
            let id = self.allocate_variant();
            self.variants.push(Variant {
                id,
                parent_id,
                label: item.label,
                text: item.text,
                source_text: source_text.to_string(),
                pole: item.pole,
                discarded: false,
            });
            ids.push(id);
        }
        Ok(ids)
    }

    /// Save a manual edit as a new child, leaving the edited parent intact.
    pub fn edit_variant(&mut self, parent_id: u64, text: &str, label: &str) -> Result<u64, String> {
        let parent = self
            .get(parent_id)
            .cloned()
            .ok_or_else(|| "parent variant does not exist".to_string())?;
        self.branch_from_text(parent_id, &parent.text, text, label)
    }

    /// Branch from an explicit source snapshot (the variant editor may contain
    /// unsaved manual edits). The parent remains untouched.
    pub fn branch_from_text(
        &mut self,
        parent_id: u64,
        source_text: &str,
        text: &str,
        label: &str,
    ) -> Result<u64, String> {
        if self.get(parent_id).is_none() {
            return Err("parent variant does not exist".to_string());
        }
        if text.trim().is_empty() {
            return Err("variant text is empty".to_string());
        }
        let id = self.allocate_variant();
        self.variants.push(Variant {
            id,
            parent_id: Some(parent_id),
            label: if label.trim().is_empty() {
                "Edited variant".to_string()
            } else {
                label.trim().to_string()
            },
            text: text.to_string(),
            source_text: source_text.to_string(),
            pole: None,
            discarded: false,
        });
        Ok(id)
    }

    /// Discard is a status change, not deletion: the node and its descendants
    /// remain available for branching and semantic salvage.
    pub fn discard(&mut self, id: u64) -> bool {
        let Some(variant) = self.variants.iter_mut().find(|variant| variant.id == id) else {
            return false;
        };
        if variant.discarded {
            return false;
        }
        variant.discarded = true;
        true
    }

    /// Stash an exact fragment from a discarded variant. Requiring the fragment
    /// to occur in that node keeps the semantic provenance honest.
    pub fn stash_fragment(&mut self, variant_id: u64, fragment: &str) -> Result<u64, String> {
        let variant = self
            .get(variant_id)
            .ok_or_else(|| "variant does not exist".to_string())?;
        if !variant.discarded {
            return Err("discard the variant before stashing its fragment".to_string());
        }
        let fragment = fragment.trim();
        if fragment.is_empty() {
            return Err("the stashed fragment is empty".to_string());
        }
        if !variant.text.contains(fragment) {
            return Err("the fragment does not occur in the discarded variant".to_string());
        }
        let id = self.allocate_stash();
        self.stash.push(StashEntry {
            id,
            variant_id,
            text: fragment.to_string(),
        });
        Ok(id)
    }
}

/// A spanning selection is the variant source; otherwise the document is the
/// notes/source buffer. An empty or collapsed selection never erases the
/// document fallback.
pub fn source_from_selection<'a>(selection: Option<&'a str>, document: &'a str) -> &'a str {
    selection
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(document)
}

/// The model-facing instruction is kept separate from the writing controls so
/// the existing assembler and all pre-variant request shapes remain unchanged.
pub fn instruction(mode: VariantMode) -> String {
    match mode {
        VariantMode::Distinct => format!(
            "Generate exactly {} complete alternatives from the supplied notes or selected text. \
             Make the alternatives differ in structure and style, not just wording. Preserve the \
             source facts and do not invent citations. Reply with ONE JSON object and nothing else: \
             {{\"variants\":[{{\"label\":\"...\",\"text\":\"...\"}}]}}. \
             Use exactly {} objects in the variants array; escape newlines as \\n.",
            mode.count(),
            mode.count()
        ),
        VariantMode::Dialectical => {
            "Generate exactly two complete alternatives from the supplied notes or selected text: \
             a THESIS and an ANTITHESIS with genuinely opposing poles. Unless the notes specify \
             other dimensions, make the thesis maximally radical and direct and the antithesis \
             maximally diplomatic and inviting. Do not synthesize a middle position. Reply with ONE \
             JSON object and nothing else: {\"variants\":[{\"label\":\"...\",\"pole\":\"thesis\",\
             \"text\":\"...\"},{\"label\":\"...\",\"pole\":\"antithesis\",\"text\":\"...\"}]}. \
             Use exactly two objects, one for each pole, and escape newlines as \\n."
                .to_string()
        }
    }
}

/// Assemble a variant request through the same writing-control assembler used
/// by chat, edit and plan requests. The variant contract is opt-in; default
/// `PromptSelections` still compose to the original base prompt byte-for-byte.
pub fn messages(
    sel: &PromptSelections,
    source: &str,
    notes: &str,
    mode: VariantMode,
) -> Vec<(String, String)> {
    let base = match mode {
        VariantMode::Distinct => {
            "You are a Markdown writing assistant generating independent alternatives."
        }
        VariantMode::Dialectical => {
            "You are a Markdown writing assistant generating a dialectical thesis and antithesis."
        }
    };
    let system = prompt_build::compose_system(base, sel);
    let mut user = format!("Notes and instruction:\n---\n{notes}\n---\n");
    if !source.trim().is_empty() {
        user.push_str(&format!("\nSource text:\n---\n{source}\n---\n"));
    }
    user.push_str(&format!("\n{}", instruction(mode)));
    vec![("system".to_string(), system), ("user".to_string(), user)]
}

fn invalid(detail: &str) -> String {
    format!("{INVALID_VARIANT_RESPONSE}: {detail}")
}

/// Extract the first complete JSON object/array, tolerating prose and fences
/// without accepting a truncated response.
fn loose_json(raw: &str) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_str(raw.trim()) {
        return Ok(value);
    }
    for (start, ch) in raw.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        let bytes = raw.as_bytes();
        let mut stack = Vec::new();
        let mut in_string = false;
        let mut escaped = false;
        for (offset, byte) in bytes.iter().copied().enumerate().skip(start) {
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => stack.push(b'}'),
                b'[' => stack.push(b']'),
                b'}' | b']' => {
                    if stack.pop() != Some(byte) {
                        break;
                    }
                    if stack.is_empty() {
                        if let Ok(value) = serde_json::from_str(&raw[start..=offset]) {
                            return Ok(value);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    Err(invalid("no complete JSON variants response"))
}

fn pole_from_label(label: &str) -> Option<Pole> {
    let label = label.to_lowercase();
    if label.contains("antithesis") || label.contains("counter") {
        Some(Pole::Antithesis)
    } else if label.contains("thesis") || label.contains("pro") {
        Some(Pole::Thesis)
    } else {
        None
    }
}

fn generated_from_value(value: &Value, index: usize) -> Option<GeneratedVariant> {
    if let Some(text) = value.as_str() {
        return Some(GeneratedVariant {
            label: format!("Variant {}", index + 1),
            text: text.to_string(),
            pole: None,
        });
    }
    let object = value.as_object()?;
    let text = ["text", "content", "variant"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))?;
    let label = ["label", "name", "title"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| format!("Variant {}", index + 1));
    let pole = ["pole", "role", "stance"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .and_then(Pole::parse)
        .or_else(|| pole_from_label(&label));
    Some(GeneratedVariant {
        label,
        text: text.to_string(),
        pole,
    })
}

fn response_items(value: &Value, mode: VariantMode) -> Option<Vec<GeneratedVariant>> {
    if let Some(items) = value.as_array() {
        return Some(
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| generated_from_value(item, index))
                .collect(),
        );
    }
    if let Some(items) = value.get("variants").and_then(Value::as_array) {
        return Some(
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| generated_from_value(item, index))
                .collect(),
        );
    }
    // Also accept the natural dialectical shape when a model uses two named
    // fields instead of the requested array.
    if mode == VariantMode::Dialectical {
        let thesis = value.get("thesis");
        let antithesis = value.get("antithesis");
        if let (Some(thesis), Some(antithesis)) = (thesis, antithesis) {
            let mut items = Vec::new();
            for (pole, value) in [(Pole::Thesis, thesis), (Pole::Antithesis, antithesis)] {
                let mut item = generated_from_value(value, items.len())?;
                item.pole = Some(pole);
                items.push(item);
            }
            return Some(items);
        }
    }
    None
}

fn validate_generated(mode: VariantMode, items: &[GeneratedVariant]) -> Result<(), String> {
    if items.len() != mode.count() {
        return Err(invalid(&format!(
            "expected {} variants, received {}",
            mode.count(),
            items.len()
        )));
    }
    let mut texts: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if item.text.trim().is_empty() {
            return Err(invalid("a variant has empty text"));
        }
        let normalized = item.text.to_lowercase();
        if texts.contains(&normalized) {
            return Err(invalid("variants must be distinct"));
        }
        texts.push(normalized);
    }
    if mode == VariantMode::Dialectical {
        let has_thesis = items.iter().any(|item| item.pole == Some(Pole::Thesis));
        let has_antithesis = items.iter().any(|item| item.pole == Some(Pole::Antithesis));
        if !has_thesis || !has_antithesis {
            return Err(invalid(
                "dialectical variants need thesis and antithesis poles",
            ));
        }
    }
    Ok(())
}

/// Parse and validate a model response. No partial list is returned when the
/// requested count, distinctness, or dialectical poles are not satisfied.
pub fn parse_generated(raw: &str, mode: VariantMode) -> Result<Vec<GeneratedVariant>, String> {
    let value = loose_json(raw)?;
    let items =
        response_items(&value, mode).ok_or_else(|| invalid("response has no variants array"))?;
    validate_generated(mode, &items)?;
    Ok(items)
}

/// Text to insert at a character cursor, adding only the whitespace needed to
/// avoid merging words. The existing document is never changed by this pure
/// helper; the editor inserts the returned fragment at its caret.
pub fn stash_insertion(document: &str, cursor: usize, fragment: &str) -> Result<String, String> {
    let fragment = fragment.trim();
    if fragment.is_empty() {
        return Err("the stashed fragment is empty".to_string());
    }
    let chars: Vec<char> = document.chars().collect();
    if cursor > chars.len() {
        return Err("the caret is outside the document".to_string());
    }
    let previous = cursor.checked_sub(1).and_then(|index| chars.get(index));
    let next = chars.get(cursor);
    let mut insertion = fragment.to_string();
    if previous.is_some_and(|ch| !ch.is_whitespace() && !matches!(ch, '(' | '[' | '{' | '/' | '\\'))
    {
        insertion.insert(0, ' ');
    }
    if next.is_some_and(|ch| {
        !ch.is_whitespace() && !matches!(ch, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '/')
    }) {
        insertion.push(' ');
    }
    Ok(insertion)
}

/// Pure character-domain insertion used by tests and other non-GTK callers.
pub fn insert_stash(document: &str, cursor: usize, fragment: &str) -> Result<String, String> {
    let insertion = stash_insertion(document, cursor, fragment)?;
    let mut chars: Vec<char> = document.chars().collect();
    chars.splice(cursor..cursor, insertion.chars());
    Ok(chars.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generated(label: &str, text: &str, pole: Option<Pole>) -> GeneratedVariant {
        GeneratedVariant {
            label: label.to_string(),
            text: text.to_string(),
            pole,
        }
    }

    #[test]
    fn branching_appends_without_overwriting_the_parent() {
        let mut book = VariantBook::default();
        let parent = book
            .add_generated(
                None,
                "notes",
                VariantMode::Distinct,
                vec![
                    generated("A", "first", None),
                    generated("B", "second", None),
                    generated("C", "third", None),
                ],
            )
            .unwrap();
        let original = book.get(parent[0]).unwrap().clone();
        let child = book
            .edit_variant(parent[0], "first, manually edited", "Edited")
            .unwrap();
        assert_ne!(child, parent[0]);
        assert_eq!(book.get(parent[0]), Some(&original));
        assert_eq!(book.get(child).unwrap().parent_id, Some(parent[0]));
        assert_eq!(book.get(child).unwrap().source_text, "first");

        let children = book
            .add_generated(
                Some(child),
                "first, manually edited",
                VariantMode::Distinct,
                vec![
                    generated("D", "child one", None),
                    generated("E", "child two", None),
                    generated("F", "child three", None),
                ],
            )
            .unwrap();
        assert_eq!(book.get(children[0]).unwrap().parent_id, Some(child));
        assert_eq!(
            book.get(children[0]).unwrap().source_text,
            "first, manually edited"
        );
        assert_eq!(book.get(parent[0]), Some(&original));
    }

    #[test]
    fn dialectical_instruction_and_parser_require_opposing_poles() {
        let prompt = instruction(VariantMode::Dialectical);
        assert!(prompt.contains("THESIS"));
        assert!(prompt.contains("ANTITHESIS"));
        assert!(prompt.contains("opposing poles"));
        let parsed = parse_generated(
            r#"{"variants":[
                {"label":"Thesis — direct","pole":"thesis","text":"Do it now."},
                {"label":"Antithesis — inviting","pole":"antithesis","text":"Would you consider it?"}
            ]}"#,
            VariantMode::Dialectical,
        )
        .unwrap();
        assert_eq!(parsed[0].pole, Some(Pole::Thesis));
        assert_eq!(parsed[1].pole, Some(Pole::Antithesis));
        assert!(
            parse_generated(
                r#"{"variants":[
                {"label":"Same","pole":"thesis","text":"One."},
                {"label":"Same","pole":"thesis","text":"Two."}
            ]}"#,
                VariantMode::Dialectical
            )
            .is_err()
        );
    }

    #[test]
    fn distinct_parser_rejects_partial_or_duplicate_rounds() {
        assert!(
            parse_generated(
                r#"{"variants":[{"text":"only one"}]}"#,
                VariantMode::Distinct
            )
            .is_err()
        );
        assert!(
            parse_generated(
                r#"{"variants":[{"text":"same"},{"text":"same"},{"text":"other"}]}"#,
                VariantMode::Distinct
            )
            .is_err()
        );
        let parsed = parse_generated(
            "```json\n{\"variants\":[{\"text\":\"one\"},{\"text\":\"two\"},{\"text\":\"three\"}]}\n```",
            VariantMode::Distinct,
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn stash_requires_a_discarded_source_and_exact_fragment() {
        let mut book = VariantBook::default();
        let ids = book
            .add_generated(
                None,
                "notes",
                VariantMode::Distinct,
                vec![
                    generated("A", "A useful sentence. Another sentence.", None),
                    generated("B", "second", None),
                    generated("C", "third", None),
                ],
            )
            .unwrap();
        assert!(book.stash_fragment(ids[0], "useful sentence").is_err());
        assert!(book.discard(ids[0]));
        assert!(!book.discard(ids[0]));
        assert!(book.stash_fragment(ids[0], "not present").is_err());
        let stash_id = book.stash_fragment(ids[0], "A useful sentence.").unwrap();
        assert_eq!(book.stash_entry(stash_id).unwrap().variant_id, ids[0]);
        assert_eq!(
            book.get(ids[0]).unwrap().text,
            "A useful sentence. Another sentence."
        );
    }

    #[test]
    fn stash_insertion_is_character_safe_and_preserves_spacing() {
        assert_eq!(
            insert_stash("Hello world", 5, "beautiful").unwrap(),
            "Hello beautiful world"
        );
        assert_eq!(
            insert_stash("Hello", 5, "beautiful").unwrap(),
            "Hello beautiful"
        );
        assert_eq!(
            insert_stash("Hello", 0, "beautiful").unwrap(),
            "beautiful Hello"
        );
        assert_eq!(
            insert_stash("A \u{1F980} test", 2, "small").unwrap(),
            "A small 🦀 test"
        );
        assert!(insert_stash("Hello", 99, "x").is_err());
        assert!(insert_stash("Hello", 2, "  ").is_err());
    }

    #[test]
    fn source_fallback_and_default_book_are_noop_compatible() {
        assert_eq!(
            source_from_selection(Some("selected"), "document"),
            "selected"
        );
        assert_eq!(source_from_selection(Some("  "), "document"), "document");
        assert_eq!(source_from_selection(None, "document"), "document");
        let book = VariantBook::default();
        assert!(book.variants().is_empty());
        assert!(book.stash().is_empty());
    }

    #[test]
    fn variant_assembly_does_not_change_existing_prompt_noop() {
        let selections = PromptSelections::default();
        let original = selections.clone();
        let messages = messages(&selections, "selected text", "notes", VariantMode::Distinct);
        assert_eq!(selections, original);
        assert_eq!(prompt_build::compose_system("base", &selections), "base");
        assert_eq!(messages.len(), 2);
        assert!(messages[1].1.contains("selected text"));
        assert!(messages[1].1.contains("Generate exactly 3"));
    }
}
