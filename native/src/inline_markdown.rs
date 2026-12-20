//! Pure inline-Markdown presentation plan.
//!
//! The editor keeps the Markdown source in its GtkTextBuffer. This module only
//! computes character ranges for syntax that can be hidden by a text tag; it
//! never returns replacement document text and never writes a buffer.

use pulldown_cmark::{Event, Options, Parser, Tag};
use std::ops::Range;

fn push_span(spans: &mut Vec<Range<usize>>, start: usize, end: usize) {
    if start < end {
        spans.push(start..end);
    }
}

fn run_at(bytes: &[u8], start: usize, end: usize, needle: u8) -> usize {
    let mut length = 0;
    while start + length < end && bytes[start + length] == needle {
        length += 1;
    }
    length
}

fn run_before(bytes: &[u8], start: usize, end: usize, needle: u8) -> usize {
    let mut length = 0;
    while end > start + length && bytes[end - length - 1] == needle {
        length += 1;
    }
    length
}

fn delimiter_spans(
    text: &str,
    range: &Range<usize>,
    delimiters: &[u8],
    spans: &mut Vec<Range<usize>>,
) {
    let bytes = text.as_bytes();
    let Some(&delimiter) = delimiters
        .iter()
        .find(|delimiter| bytes.get(range.start) == Some(delimiter))
    else {
        return;
    };
    let opening = run_at(bytes, range.start, range.end, delimiter);
    let closing = run_before(bytes, range.start, range.end, delimiter);
    if opening == 0 || closing == 0 || opening + closing >= range.len() {
        return;
    }
    push_span(spans, range.start, range.start + opening);
    push_span(spans, range.end - closing, range.end);
}

fn code_spans(text: &str, range: &Range<usize>, spans: &mut Vec<Range<usize>>) {
    delimiter_spans(text, range, b"`", spans);
}

fn heading_spans(text: &str, range: &Range<usize>, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut marker = range.start;
    while marker < range.end && matches!(bytes[marker], b' ' | b'\t') {
        marker += 1;
    }
    if bytes.get(marker) == Some(&b'#') {
        let hashes = run_at(bytes, marker, range.end, b'#');
        let after = marker + hashes;
        if (1..=6).contains(&hashes) && (after == range.end || matches!(bytes[after], b' ' | b'\t'))
        {
            let mut content = after;
            while content < range.end && matches!(bytes[content], b' ' | b'\t') {
                content += 1;
            }
            push_span(spans, range.start, content);

            // A closing ATX sequence is syntax too: `## Head ##` must not
            // leave the trailing hashes visible in the inline presentation.
            let mut line_end = range.end;
            if line_end > range.start && bytes[line_end - 1] == b'\n' {
                line_end -= 1;
                if line_end > range.start && bytes[line_end - 1] == b'\r' {
                    line_end -= 1;
                }
            }
            let mut marker_end = line_end;
            while marker_end > content && matches!(bytes[marker_end - 1], b' ' | b'\t') {
                marker_end -= 1;
            }
            let mut hash_start = marker_end;
            while hash_start > content && bytes[hash_start - 1] == b'#' {
                hash_start -= 1;
            }
            if hash_start < marker_end
                && hash_start > content
                && matches!(bytes[hash_start - 1], b' ' | b'\t')
            {
                let mut closing_start = hash_start;
                while closing_start > content && matches!(bytes[closing_start - 1], b' ' | b'\t') {
                    closing_start -= 1;
                }
                push_span(spans, closing_start, line_end);
            }
        }
        return;
    }

    // Setext headings carry their marker on the following line. Hide that
    // marker line, but retain the heading's own line break.
    let Some(newline) = bytes[range.start..range.end]
        .iter()
        .position(|byte| *byte == b'\n')
    else {
        return;
    };
    let marker_start = range.start + newline + 1;
    let marker_end = bytes[marker_start..range.end]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| marker_start + offset + 1)
        .unwrap_or(range.end);
    if marker_start < marker_end
        && bytes[marker_start..marker_end]
            .iter()
            .all(|byte| matches!(byte, b'=' | b'-' | b' ' | b'\t' | b'\r' | b'\n'))
    {
        push_span(spans, marker_start, marker_end);
    }
}

fn link_spans(text: &str, range: &Range<usize>, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let prefix = if bytes.get(range.start) == Some(&b'[') {
        1
    } else if bytes.get(range.start) == Some(&b'!') && bytes.get(range.start + 1) == Some(&b'[') {
        2
    } else {
        return;
    };
    let mut depth = 1usize;
    let mut escaped = false;
    let mut cursor = range.start + prefix;
    let mut closing = None;
    while cursor < range.end {
        if escaped {
            escaped = false;
            cursor += 1;
            continue;
        }
        match bytes[cursor] {
            b'\\' => escaped = true,
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    closing = Some(cursor);
                    break;
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    if let Some(closing) = closing {
        push_span(spans, range.start, range.start + prefix);
        // This includes the closing bracket and an inline/reference
        // destination. The link or image label remains editable source text.
        push_span(spans, closing, range.end);
    }
}

fn fence_prefix(bytes: &[u8], start: usize, end: usize) -> Option<(u8, usize, usize)> {
    let mut cursor = start;
    while cursor < end && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    let fence = *bytes.get(cursor)?;
    if !matches!(fence, b'`' | b'~') {
        return None;
    }
    let length = run_at(bytes, cursor, end, fence);
    (length >= 3).then_some((fence, length, cursor + length))
}

fn fence_line(bytes: &[u8], start: usize, end: usize) -> Option<(u8, usize)> {
    let (fence, length, remainder) = fence_prefix(bytes, start, end)?;
    if !bytes[remainder..end]
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
    {
        return None;
    }
    Some((fence, length))
}

fn code_block_spans(text: &str, range: &Range<usize>, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let Some(opening_newline) = bytes[range.start..range.end]
        .iter()
        .position(|byte| *byte == b'\n')
    else {
        return;
    };
    let opening_end = range.start + opening_newline + 1;
    // The parser has already established that this is a fenced code block.
    // Unlike a closing fence, the opening fence may carry an info string
    // such as ```rust, so validate its prefix rather than requiring an empty
    // remainder.
    let Some((fence, minimum, _)) = fence_prefix(bytes, range.start, opening_end - 1) else {
        return;
    };
    // Include the opening line break: the fence and its info string are not
    // document content in the inline presentation.
    push_span(spans, range.start, opening_end);

    let mut content_end = range.end;
    if content_end > range.start && bytes[content_end - 1] == b'\n' {
        content_end -= 1;
    }
    let closing_start = bytes[opening_end..content_end]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|offset| opening_end + offset + 1)
        .unwrap_or(opening_end);
    if closing_start >= opening_end
        && fence_line(bytes, closing_start, content_end)
            .is_some_and(|(closing, length)| closing == fence && length >= minimum)
    {
        // pulldown-cmark excludes the line break after the closing fence
        // from the event range. Hide that marker-line break too; otherwise
        // the content newline and the source newline become two visible
        // blank lines after the opening fence is hidden.
        let closing_end = match bytes.get(range.end) {
            Some(b'\n') => range.end + 1,
            Some(b'\r') if bytes.get(range.end + 1) == Some(&b'\n') => range.end + 2,
            _ => range.end,
        };
        push_span(spans, closing_start, closing_end);
    }
}

fn normalized_byte_spans(spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut spans = spans;
    spans.sort_by_key(|range| (range.start, range.end));
    let mut normalized: Vec<Range<usize>> = Vec::new();
    for range in spans {
        if let Some(previous) = normalized.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
        } else {
            normalized.push(range);
        }
    }
    normalized
}

/// Compute character ranges whose Markdown syntax should be invisible in the
/// inline editor. All offsets are Unicode scalar character offsets, matching
/// GtkTextBuffer; the source string itself is never changed.
pub fn hidden_spans(text: &str) -> Vec<(usize, usize)> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<_> = Parser::new_ext(text, options).into_offset_iter().collect();
    let mut spans = Vec::new();
    for (event, range) in &events {
        match event {
            Event::Start(Tag::Heading { .. }) => heading_spans(text, range, &mut spans),
            Event::Start(Tag::Strong) | Event::Start(Tag::Emphasis) => {
                delimiter_spans(text, range, b"*_", &mut spans)
            }
            Event::Start(Tag::Strikethrough) => delimiter_spans(text, range, b"~", &mut spans),
            Event::Code(_) => code_spans(text, range, &mut spans),
            Event::Start(Tag::Link { .. }) | Event::Start(Tag::Image { .. }) => {
                link_spans(text, range, &mut spans)
            }
            Event::Start(Tag::CodeBlock(_)) => code_block_spans(text, range, &mut spans),
            _ => {}
        }
    }
    // GtkTextBuffer offsets are Unicode scalar positions, while pulldown
    // reports UTF-8 byte offsets. Build the boundary table once rather than
    // rescanning the document for every hidden span.
    let mut byte_to_char = vec![0usize; text.len() + 1];
    for (char_idx, (byte, ch)) in text.char_indices().enumerate() {
        let end = byte + ch.len_utf8();
        byte_to_char[byte..end].fill(char_idx);
    }
    byte_to_char[text.len()] = text.chars().count();
    normalized_byte_spans(spans)
        .into_iter()
        .map(|range| (byte_to_char[range.start], byte_to_char[range.end]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(text: &str, spans: &[(usize, usize)]) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut output = String::new();
        let mut cursor = 0;
        for &(start, end) in spans {
            assert!(cursor <= start && start < end && end <= chars.len());
            output.extend(&chars[cursor..start]);
            cursor = end;
        }
        output.extend(&chars[cursor..]);
        output
    }

    #[test]
    fn hides_syntax_but_preserves_the_editable_source() {
        let source = "# Head **bold** *em* `code` [link](https://example.com)\n";
        let spans = hidden_spans(source);
        assert_eq!(visible(source, &spans), "Head bold em code link\n");
        assert_eq!(
            source,
            "# Head **bold** *em* `code` [link](https://example.com)\n"
        );
    }

    #[test]
    fn escaped_and_unclosed_markers_stay_visible() {
        let source = "\\*escaped\\* and **unclosed\n";
        assert!(hidden_spans(source).is_empty());
        assert_eq!(visible(source, &hidden_spans(source)), source);
    }

    #[test]
    fn offsets_are_characters_not_utf8_bytes() {
        let source = "α **bold** café\n";
        let spans = hidden_spans(source);
        assert_eq!(visible(source, &spans), "α bold café\n");
        assert!(
            spans
                .iter()
                .all(|(start, end)| *start < *end && *end <= source.chars().count())
        );
    }

    #[test]
    fn code_fences_and_setext_markers_disappear_without_touching_code() {
        let fenced = "```rust\nfn x() {}\n```\n";
        assert_eq!(visible(fenced, &hidden_spans(fenced)), "fn x() {}\n");
        let setext = "Title\n=====\n";
        assert_eq!(visible(setext, &hidden_spans(setext)), "Title\n");
    }

    #[test]
    fn closing_heading_markers_and_empty_fences_are_hidden() {
        assert_eq!(
            visible("## Head ##  \n", &hidden_spans("## Head ##  \n")),
            "Head\n"
        );
        assert_eq!(visible("```\n```\n", &hidden_spans("```\n```\n")), "");
        assert_eq!(
            visible("```rust\n```\n", &hidden_spans("```rust\n```\n")),
            ""
        );
    }

    #[test]
    fn crlf_fences_keep_the_content_line_ending() {
        let source = "```rust\r\nfn x() {}\r\n```\r\n";
        assert_eq!(visible(source, &hidden_spans(source)), "fn x() {}\r\n");
    }

    #[test]
    fn nested_formatting_and_reference_links_are_normalized() {
        let source = "[a **b**](url) and [text][ref]\n\n[ref]: https://example.com\n";
        let spans = hidden_spans(source);
        assert_eq!(
            visible(source, &spans),
            "a b and text\n\n[ref]: https://example.com\n"
        );
    }
}
