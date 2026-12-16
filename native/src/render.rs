// render.rs — the Rendered view. The editor's Rendered mode
// rendered through marked with the guards; natively the
// parser is pulldown-cmark and the output is a GTK widget tree (no HTML
// anywhere — raw markup CANNOT be injected because there is no HTML
// surface: the "no raw HTML" guarantee is structural here, and
// the two guards port as pure functions anyway, tested against the same
// probes).
//
// The pipeline is two steps, both pure except the final widget build:
//   1. parse_markdown: pulldown-cmark events -> a small block tree
//      (headings, paragraphs, code blocks, lists, tables, quotes, rules —
//      the editor's Markdown subset, GFM options on); raw HTML arrives as
//      literal text (ENABLE_HTML stays off) and stays literal text;
//   2. build_rendered: the block tree -> a gtk::Box. Inline runs become
//      Pango markup, always built from ESCAPED text; link hrefs go through
//      the ported URL-protocol whitelist (guard 2 — javascript:/data: are
//      dropped, http/https/mailto/relative/fragment survive).

use gtk4 as gtk;
use gtk4::glib::Propagation;
use gtk4::prelude::*;

/// The URL protocol whitelist (the guard 2, ported verbatim from
/// markdown.ts `isSafeHref`): empty/null is unsafe, an unknown protocol is
/// unsafe, anything without a protocol (relative, fragment, query) is safe.
pub fn is_safe_href(href: Option<&str>) -> bool {
    let Some(trimmed) = href.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    // "scheme:" prefix — same shape test as the regex.
    match trimmed.find(':') {
        Some(colon) if trimmed[..colon].starts_with(|c: char| c.is_ascii_alphabetic()) => {
            let scheme = trimmed[..colon].to_ascii_lowercase();
            scheme == "http" || scheme == "https" || scheme == "mailto"
        }
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// The block tree
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Inline {
    Text(String),
    Code(String),
    Strong(Vec<Inline>),
    Em(Vec<Inline>),
    Strike(Vec<Inline>),
    Link {
        url: Option<String>,
        content: Vec<Inline>,
    },
    Image {
        url: Option<String>,
        alt: String,
    },
    /// A soft line break inside a paragraph (renders as a space — the
    /// original breaks:false contract).
    SoftBreak,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Block {
    Heading {
        level: u32,
        inline: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    CodeBlock {
        lang: Option<String>,
        text: String,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Inline>>,
    },
    Table {
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Quote(Vec<Block>),
    Rule,
}

pub fn parse_markdown(src: &str) -> Vec<Block> {
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS;
    let parser = pulldown_cmark::Parser::new_ext(src, options);

    // The event cursor walks a stack of open containers (root, quotes,
    // list items). Inline runs accumulate into the current `inline`
    // buffer; block boundaries flush it into the current container.
    let mut stack: Vec<Container> = vec![Container::Blocks(Vec::new())];
    let mut inline: Vec<Inline> = Vec::new();
    let mut code_text = String::new();

    fn flush_inline(target: &mut Vec<Inline>, inline: &mut Vec<Inline>) {
        target.append(inline);
    }

    for event in parser {
        use pulldown_cmark::Event as Ev;
        use pulldown_cmark::TagEnd as End;
        match event {
            Ev::Start(tag) => match tag {
                pulldown_cmark::Tag::Heading { .. } => {}
                pulldown_cmark::Tag::Paragraph => {}
                pulldown_cmark::Tag::CodeBlock(kind) => {
                    code_text.clear();
                    let lang = match kind {
                        pulldown_cmark::CodeBlockKind::Fenced(info) => {
                            let info = info.trim().to_string();
                            (!info.is_empty()).then_some(info)
                        }
                        pulldown_cmark::CodeBlockKind::Indented => None,
                    };
                    // The fence opens on End; remember the language on the
                    // stack frame that receives the CodeBlock block.
                    stack.push(Container::Code { lang });
                }
                pulldown_cmark::Tag::List(start) => {
                    stack.push(Container::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
                pulldown_cmark::Tag::Item => {
                    stack.push(Container::Item(Vec::new()));
                }
                pulldown_cmark::Tag::BlockQuote(_) => {
                    stack.push(Container::Quote(Vec::new()));
                }
                pulldown_cmark::Tag::Table(_) => {
                    stack.push(Container::Table {
                        header: Vec::new(),
                        rows: Vec::new(),
                        current: Vec::new(),
                        in_head: true,
                    });
                }
                pulldown_cmark::Tag::TableHead => {}
                pulldown_cmark::Tag::TableRow => {}
                pulldown_cmark::Tag::TableCell => {}
                pulldown_cmark::Tag::Strong => stack.push(Container::Emph {
                    kind: ContainerKind::Strong,
                    runs: Vec::new(),
                }),
                pulldown_cmark::Tag::Emphasis => stack.push(Container::Emph {
                    kind: ContainerKind::Em,
                    runs: Vec::new(),
                }),
                pulldown_cmark::Tag::Strikethrough => stack.push(Container::Emph {
                    kind: ContainerKind::Strike,
                    runs: Vec::new(),
                }),
                pulldown_cmark::Tag::Link { dest_url, .. } => {
                    stack.push(Container::Link {
                        url: dest_url.to_string(),
                        runs: Vec::new(),
                    });
                }
                pulldown_cmark::Tag::Image { dest_url, .. } => {
                    stack.push(Container::Image {
                        url: dest_url.to_string(),
                        runs: Vec::new(),
                    });
                }
                // Outside the editor's Markdown subset (footnotes,
                // definition lists — unreachable HTML blocks are handled
                // explicitly below): ignore the open tag, the content
                // keeps flowing as text.
                pulldown_cmark::Tag::HtmlBlock => stack.push(Container::HtmlRun(Vec::new())),
                _ => {}
            },
            Ev::End(tag) => match tag {
                End::Heading(level) => {
                    let mut run = Vec::new();
                    flush_inline(&mut run, &mut inline);
                    push_block(
                        &mut stack,
                        Block::Heading {
                            level: level as u32,
                            inline: run,
                        },
                    );
                }
                End::Paragraph => {
                    let mut run = Vec::new();
                    flush_inline(&mut run, &mut inline);
                    if !run.is_empty() {
                        push_block(&mut stack, Block::Paragraph(run));
                    }
                }
                End::CodeBlock => {
                    if let Some(Container::Code { lang }) = stack.pop() {
                        push_block(
                            &mut stack,
                            Block::CodeBlock {
                                lang,
                                text: std::mem::take(&mut code_text),
                            },
                        );
                    }
                }
                End::Item => {
                    if let Some(Container::Item(mut run)) = stack.pop() {
                        flush_inline(&mut run, &mut inline);
                        if let Some(Container::List { items, .. }) = stack.last_mut() {
                            items.push(run);
                        }
                    }
                }
                End::List(_) => {
                    if let Some(Container::List {
                        ordered,
                        start,
                        items,
                    }) = stack.pop()
                    {
                        push_block(
                            &mut stack,
                            Block::List {
                                ordered,
                                start,
                                items,
                            },
                        );
                    }
                }
                End::BlockQuote(_) => {
                    if let Some(Container::Quote(blocks)) = stack.pop() {
                        push_block(&mut stack, Block::Quote(blocks));
                    }
                }
                End::TableHead | End::TableRow => {
                    if let Some(Container::Table {
                        header,
                        rows,
                        current,
                        in_head,
                    }) = stack.last_mut()
                    {
                        if std::mem::take(in_head) {
                            std::mem::swap(header, current);
                        } else if !current.is_empty() {
                            rows.push(std::mem::take(current));
                        }
                    }
                }
                End::TableCell => {
                    if let Some(Container::Table { current, .. }) = stack.last_mut() {
                        let mut run = Vec::new();
                        flush_inline(&mut run, &mut inline);
                        current.push(run);
                    }
                }
                End::Table => {
                    if let Some(Container::Table {
                        header,
                        rows,
                        current,
                        in_head,
                    }) = stack.pop()
                    {
                        let _ = (current, in_head);
                        push_block(&mut stack, Block::Table { header, rows });
                    }
                }
                End::Strong | End::Emphasis | End::Strikethrough => {
                    let (kind, run) = match stack.pop() {
                        Some(Container::Emph { kind, runs }) => (kind, runs),
                        _ => continue,
                    };
                    let wrapped = match kind {
                        ContainerKind::Strong => Inline::Strong(run),
                        ContainerKind::Em => Inline::Em(run),
                        ContainerKind::Strike => Inline::Strike(run),
                    };
                    // The wrapped span goes to the OUTER sink (which may
                    // itself be an open capture container — nesting).
                    push_run(&mut stack, &mut inline, wrapped);
                }
                End::Link => {
                    if let Some(Container::Link { url, runs }) = stack.pop() {
                        push_run(
                            &mut stack,
                            &mut inline,
                            Inline::Link {
                                url: Some(url),
                                content: runs,
                            },
                        );
                    }
                }
                End::Image => {
                    if let Some(Container::Image { url, runs }) = stack.pop() {
                        let alt: String = runs
                            .iter()
                            .map(|i| match i {
                                Inline::Text(t) | Inline::Code(t) => t.clone(),
                                _ => String::new(),
                            })
                            .collect();
                        push_run(
                            &mut stack,
                            &mut inline,
                            Inline::Image {
                                url: Some(url),
                                alt,
                            },
                        );
                    }
                }
                End::HtmlBlock => {
                    // Raw HTML (only reachable if ENABLE_HTML were on — it
                    // is not): guard 1 stays structural, the tokens become
                    // a literal paragraph. Its own container flushes at the
                    // block boundary (an unflushed run would leak into the
                    // NEXT block — the XSS unit test caught that).
                    if let Some(Container::HtmlRun(runs)) = stack.pop()
                        && !runs.is_empty()
                    {
                        push_block(&mut stack, Block::Paragraph(runs));
                    }
                }
                _ => {}
            },
            // Inside an open code fence the text belongs to the code block,
            // not to the inline buffer (caught by the unit test: the first
            // version produced empty code blocks).
            Ev::Text(t) | Ev::Html(t) | Ev::InlineHtml(t) => {
                if matches!(stack.last(), Some(Container::Code { .. })) {
                    code_text.push_str(&t);
                } else {
                    // Raw HTML stays literal text (guard 1 is structural:
                    // ENABLE_HTML is off; the arm keeps an accidental
                    // future option change from injecting).
                    push_run(&mut stack, &mut inline, Inline::Text(t.to_string()));
                }
            }
            // Math is outside the editor's Markdown subset: literal text.
            Ev::InlineMath(t) | Ev::DisplayMath(t) => {
                push_run(&mut stack, &mut inline, Inline::Text(t.to_string()));
            }
            Ev::Code(c) => push_run(&mut stack, &mut inline, Inline::Code(c.to_string())),
            Ev::SoftBreak => push_run(&mut stack, &mut inline, Inline::SoftBreak),
            Ev::HardBreak => push_run(&mut stack, &mut inline, Inline::Text("\n".to_string())),
            Ev::Rule => push_block(&mut stack, Block::Rule),
            Ev::TaskListMarker(checked) => push_run(
                &mut stack,
                &mut inline,
                Inline::Text(if checked { "☑ " } else { "☐ " }.to_string()),
            ),
            Ev::FootnoteReference(_) => {}
        }
    }

    match stack.pop() {
        Some(Container::Blocks(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn push_block(stack: &mut [Container], block: Block) {
    match stack.last_mut() {
        Some(Container::Blocks(blocks)) | Some(Container::Quote(blocks)) => blocks.push(block),
        _ => {}
    }
}

#[derive(Debug)]
enum ContainerKind {
    Strong,
    Em,
    Strike,
}

#[derive(Debug)]
enum Container {
    Blocks(Vec<Block>),
    Quote(Vec<Block>),
    Code {
        lang: Option<String>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Inline>>,
    },
    Item(Vec<Inline>),
    Table {
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
        current: Vec<Vec<Inline>>,
        in_head: bool,
    },
    // Inline captures (emphasis, links, images): while one is open, the
    // inline sink is ITS runs — an earlier run in the same paragraph must
    // not get swallowed into the wrapped span (caught by the unit test:
    // the first version drained the whole buffer at every End tag).
    Emph {
        kind: ContainerKind,
        runs: Vec<Inline>,
    },
    Link {
        url: String,
        runs: Vec<Inline>,
    },
    Image {
        url: String,
        runs: Vec<Inline>,
    },
    /// Raw-HTML block: the tokens accumulate here and flush as one
    /// literal-text paragraph (guard 1, structural).
    HtmlRun(Vec<Inline>),
}

/// Push an inline run into the open capture container, else into the outer
/// paragraph buffer.
fn push_run(stack: &mut [Container], outer: &mut Vec<Inline>, run: Inline) {
    match stack.last_mut() {
        Some(Container::Emph { runs, .. })
        | Some(Container::Link { runs, .. })
        | Some(Container::Image { runs, .. })
        | Some(Container::HtmlRun(runs)) => runs.push(run),
        _ => outer.push(run),
    }
}

// ---------------------------------------------------------------------------
// The GTK surface
// ---------------------------------------------------------------------------

/// Pango markup escape: every string reaches markup through here (the
/// structural guard-1 equivalent — text is never markup).
fn pango_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Inline runs -> Pango markup (escaped text, <b>/<i>/<s>/<tt> wrappers,
/// links as <a href> ONLY for whitelisted protocols — an unsafe href
/// renders as plain text, the guard-2 contract).
fn inline_markup(runs: &[Inline]) -> String {
    let mut out = String::new();
    for run in runs {
        match run {
            Inline::Text(t) => out.push_str(&pango_escape(t)),
            Inline::Code(c) => out.push_str(&format!("<tt>{}</tt>", pango_escape(c))),
            Inline::Strong(inner) => out.push_str(&format!("<b>{}</b>", inline_markup(inner))),
            Inline::Em(inner) => out.push_str(&format!("<i>{}</i>", inline_markup(inner))),
            Inline::Strike(inner) => out.push_str(&format!("<s>{}</s>", inline_markup(inner))),
            Inline::SoftBreak => out.push(' '),
            Inline::Link { url, content } => {
                if is_safe_href(url.as_deref()) {
                    out.push_str(&format!(
                        "<a href=\"{}\">{}</a>",
                        url.clone()
                            .unwrap_or_default()
                            .replace('&', "&amp;")
                            .replace('"', "&quot;"),
                        inline_markup(content)
                    ));
                } else {
                    // Unsafe protocol: the text survives, the link dies.
                    out.push_str(&inline_markup(content));
                }
            }
            Inline::Image { url, alt } => {
                // A native surface renders an image as its alt text; the
                // safe URL rides behind it as the link target.
                let label = format!("[{alt}]");
                if is_safe_href(url.as_deref()) {
                    out.push_str(&format!(
                        "<a href=\"{}\">{}</a>",
                        url.clone()
                            .unwrap_or_default()
                            .replace('&', "&amp;")
                            .replace('"', "&quot;"),
                        pango_escape(&label)
                    ));
                } else {
                    out.push_str(&pango_escape(&label));
                }
            }
        }
    }
    out
}

/// The heading's libadwaita typographic class (the token spine's classes,
/// no painted literals).
fn heading_class(level: u32) -> &'static str {
    match level {
        1 => "title-1",
        2 => "title-2",
        3 => "title-3",
        4 => "title-4",
        _ => "title-5",
    }
}

fn make_label(markup: &str, selectable: bool) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_markup(markup);
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.set_yalign(0.0);
    label.set_selectable(selectable);
    // The rendered view opened links externally; natively the label's
    // link activation launches the default app for the URI (the href is
    // already whitelist-filtered by inline_markup — guard 2 upstream).
    label.connect_activate_link(|_label, uri| {
        eprintln!("[re-gestalt] render: link -> {uri}");
        // gio's default-URI launcher (UriLauncher is feature-gated above
        // this crate's GTK version floor — measured 2026-12-16; launch_default_for_uri
        // goes through the desktop portal on Wayland, the same path).
        if let Err(e) =
            gtk::gio::AppInfo::launch_default_for_uri(uri, None::<&gtk::gio::AppLaunchContext>)
        {
            eprintln!("[re-gestalt] render: link launch failed: {e}");
        }
        Propagation::Stop
    });
    label
}

/// Build the rendered surface (the block tree -> widgets). The caller owns
/// it in a ScrolledWindow and rebuilds it whenever the view switches.
pub fn build_rendered(blocks: &[Block]) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    // The four GTK setters (relm4's set_margin_all is a relm4 extension
    // trait — this module stays relm4-free).
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.set_margin_top(12);
    root.set_margin_bottom(12);
    for block in blocks {
        match block {
            Block::Heading { level, inline } => {
                let label = make_label(&inline_markup(inline), true);
                label.add_css_class(heading_class(*level));
                root.append(&label);
            }
            Block::Paragraph(runs) => root.append(&make_label(&inline_markup(runs), true)),
            Block::CodeBlock { lang, text } => {
                let prefix = lang
                    .as_ref()
                    .map(|l| {
                        format!(
                            "<span size=\"small\" alpha=\"16384\">{}</span>\n",
                            pango_escape(l)
                        )
                    })
                    .unwrap_or_default();
                let label = make_label(&format!("{prefix}<tt>{}</tt>", pango_escape(text)), true);
                label.add_css_class("monospace");
                root.append(&label);
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                for (i, item) in items.iter().enumerate() {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let marker = if *ordered {
                        format!("{}.", start + i as u64)
                    } else {
                        "•".to_string()
                    };
                    let marker_label = gtk::Label::new(Some(&marker));
                    marker_label.add_css_class("dim-label");
                    marker_label.set_valign(gtk::Align::Start);
                    row.append(&marker_label);
                    row.append(&make_label(&inline_markup(item), true));
                    root.append(&row);
                }
            }
            Block::Table { header, rows } => {
                let grid = gtk::Grid::new();
                grid.set_column_spacing(12);
                grid.set_row_spacing(4);
                for (c, cell) in header.iter().enumerate() {
                    let label = make_label(&format!("<b>{}</b>", inline_markup(cell)), true);
                    grid.attach(&label, c as i32, 0, 1, 1);
                }
                for (r, row) in rows.iter().enumerate() {
                    for (c, cell) in row.iter().enumerate() {
                        let label = make_label(&inline_markup(cell), true);
                        grid.attach(&label, c as i32, r as i32 + 1, 1, 1);
                    }
                }
                root.append(&grid);
            }
            Block::Quote(inner) => {
                let box_ = gtk::Box::new(gtk::Orientation::Vertical, 4);
                box_.set_margin_start(12);
                for widget in block_widgets(inner) {
                    box_.append(&widget);
                }
                root.append(&box_);
            }
            Block::Rule => root.append(&gtk::Separator::new(gtk::Orientation::Horizontal)),
        }
    }
    root
}

/// The widgets of the block list (shared with the quote nesting — no
/// intermediate container to unpack).
fn block_widgets(blocks: &[Block]) -> Vec<gtk::Widget> {
    let box_ = build_rendered(blocks);
    let mut out = Vec::new();
    let mut child = box_.first_child();
    while let Some(w) = child {
        out.push(w.clone());
        child = w.next_sibling();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The probes ported from the original build: the same inputs, the
    // same expectations, expressed on the block tree + the guard instead
    // of HTML output — there is no HTML surface to attack.

    #[test]
    fn renders_the_basics() {
        let blocks = parse_markdown("# Title\n\nSome **bold** text.\n");
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 1,
                inline: vec![Inline::Text("Title".into())],
            }
        );
        let Block::Paragraph(runs) = &blocks[1] else {
            panic!("paragraph expected: {blocks:?}");
        };
        assert!(runs.iter().any(
            |r| matches!(r, Inline::Strong(inner) if matches!(&inner[..], [Inline::Text(t)] if t == "bold"))
        ));
    }

    #[test]
    fn xss_probe_script_tag_stays_literal_text() {
        let blocks = parse_markdown("<script>alert(\"xss\")</script>\n\n# Safe\n");
        // The script never becomes markup: it is text in the tree, and the
        // markup builder escapes it (guard 1 structural).
        let text: String = blocks
            .iter()
            .map(|b| match b {
                Block::Paragraph(runs) => inline_markup(runs),
                _ => String::new(),
            })
            .collect();
        assert!(!text.contains("<script"), "{text}");
        assert!(text.contains("&lt;script&gt;"), "{text}");
        assert!(matches!(
            blocks.last(),
            Some(Block::Heading { level: 1, .. })
        ));
    }

    #[test]
    fn xss_probe_img_onerror_payload_stays_inert_text() {
        let blocks = parse_markdown("<img src=x onerror=alert(1)>\n");
        let text: String = blocks
            .iter()
            .map(|b| match b {
                Block::Paragraph(runs) => inline_markup(runs),
                _ => String::new(),
            })
            .collect();
        assert!(!text.contains("<img"), "{text}");
        assert!(text.contains("&lt;img"), "{text}");
    }

    #[test]
    fn xss_probe_javascript_link_urls_are_dropped() {
        let blocks = parse_markdown("[click](javascript:alert(1))\n");
        let markup = match &blocks[0] {
            Block::Paragraph(runs) => inline_markup(runs),
            other => panic!("paragraph expected: {other:?}"),
        };
        assert!(!markup.contains("javascript:"), "{markup}");
        assert!(markup.contains("click"), "the text survives: {markup}");
    }

    #[test]
    fn xss_probe_data_image_urls_are_dropped() {
        let blocks = parse_markdown("![img](data:text/html;base64,PHNjcmlwdD4=)\n");
        let markup = match &blocks[0] {
            Block::Paragraph(runs) => inline_markup(runs),
            other => panic!("paragraph expected: {other:?}"),
        };
        assert!(!markup.contains("data:text/html"), "{markup}");
        assert!(markup.contains("[img]"), "the alt survives: {markup}");
    }

    #[test]
    fn safe_protocols_survive() {
        for url in [
            "https://example.com",
            "http://example.com",
            "mailto:x@example.com",
            "./other.md",
            "#section",
            "?query=1",
        ] {
            assert!(is_safe_href(Some(url)), "{url}");
        }
        let blocks = parse_markdown("[a](https://example.com)\n");
        let markup = match &blocks[0] {
            Block::Paragraph(runs) => inline_markup(runs),
            other => panic!("paragraph expected: {other:?}"),
        };
        assert!(markup.contains("href=\"https://example.com\""), "{markup}");
    }

    #[test]
    fn unsafe_and_empty_hrefs_are_refused() {
        for url in [
            "javascript:alert(1)",
            "data:text/html,x",
            "vbscript:x",
            "",
            "   ",
        ] {
            assert!(!is_safe_href(Some(url)), "{url}");
        }
        assert!(!is_safe_href(None));
    }

    #[test]
    fn gfm_tables_parse() {
        let blocks = parse_markdown("| a | b |\n| --- | --- |\n| 1 | 2 |\n");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("table expected: {blocks:?}");
        };
        assert_eq!(header.len(), 2);
        assert_eq!(rows.len(), 1);
        let cell = inline_markup(&rows[0][0]);
        assert_eq!(cell, "1");
    }

    #[test]
    fn fenced_code_blocks_keep_their_language() {
        let blocks = parse_markdown("```rust\nfn main() {}\n```\n");
        assert_eq!(
            blocks[0],
            Block::CodeBlock {
                lang: Some("rust".into()),
                text: "fn main() {}\n".into(),
            }
        );
    }

    #[test]
    fn lists_keep_their_kind_and_order() {
        let blocks = parse_markdown("- one\n- two\n\n1. first\n2. second\n");
        assert_eq!(
            blocks[0],
            Block::List {
                ordered: false,
                start: 1,
                items: vec![
                    vec![Inline::Text("one".into())],
                    vec![Inline::Text("two".into())],
                ]
            }
        );
        assert!(matches!(
            blocks[1],
            Block::List {
                ordered: true,
                start: 1,
                ..
            }
        ));
    }

    #[test]
    fn inline_styles_and_strikethrough_nest() {
        let blocks = parse_markdown("**bold and *em* together** ~~gone~~\n");
        let Block::Paragraph(runs) = &blocks[0] else {
            panic!("paragraph expected: {blocks:?}");
        };
        let markup = inline_markup(runs);
        assert!(
            markup.contains("<b>bold and <i>em</i> together</b>"),
            "{markup}"
        );
        assert!(markup.contains("<s>gone</s>"), "{markup}");
    }

    #[test]
    fn quotes_and_rules_parse() {
        let blocks = parse_markdown("> quoted\n\n---\n");
        assert!(
            matches!(&blocks[0], Block::Quote(inner) if matches!(&inner[..], [Block::Paragraph(_)]))
        );
        assert_eq!(blocks[1], Block::Rule);
    }

    #[test]
    fn headings_map_to_typographic_classes() {
        assert_eq!(heading_class(1), "title-1");
        assert_eq!(heading_class(3), "title-3");
        assert_eq!(heading_class(6), "title-5");
    }
}
