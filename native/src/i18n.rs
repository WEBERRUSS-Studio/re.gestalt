// The native i18n spine: gettext catalogs, live switching, and the
// retranslation walker.
//
// The catalog source is the gettext toolchain (data/po/<lang>.po, compiled
// by build.rs with GNU msgfmt — the same build-tool pattern as the
// GSettings schema). The msgid IS the English source literal:
// `tr("Copy Response")` needs no key indirection, the English UI stays
// readable in the source, and an untranslated string degrades to itself.
//
// No FFI, no setlocale: glib-rs 0.22 exposes no gettext module and Rust +
// setlocale is a footgun, so the .mo blob is parsed here (the format is a
// trivial two sorted tables of (len, offset) pairs) and lookups are plain
// map reads. GNU msgfmt remains the compiler of the catalogs — the format
// is GNU's, the reader is ours (measured 2026-12-16: msgfmt 1.0 output,
// little-endian, hash table unused).
//
// Live switching without clobbering content: every widget string the APP
// set is registered (widget pointer -> msgid), so the switch walker
// re-applies exactly the app's own strings — AI responses, file names and
// user input are never in the registry and are never touched. Dynamic
// strings register their template + last arguments ("Saved to {path}"), so
// they re-render in the new locale with the same data.

use gtk4 as gtk;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// The shipped locales — `en` needs no catalog (the msgid is English).
pub const LANGS: [&str; 5] = ["de", "fr", "es", "it", "tr"];

/// The compiled catalogs (build.rs, msgfmt -c). An empty blob means
/// msgfmt was missing at build time — every lookup then degrades to the
/// msgid (the settings-schema posture: the build warns, the unit test
/// fails loudly, nothing half-migrates silently).
const CATALOGS: [(&str, &[u8]); 5] = [
    ("de", include_bytes!(concat!(env!("OUT_DIR"), "/po/de.mo"))),
    ("fr", include_bytes!(concat!(env!("OUT_DIR"), "/po/fr.mo"))),
    ("es", include_bytes!(concat!(env!("OUT_DIR"), "/po/es.mo"))),
    ("it", include_bytes!(concat!(env!("OUT_DIR"), "/po/it.mo"))),
    ("tr", include_bytes!(concat!(env!("OUT_DIR"), "/po/tr.mo"))),
];

/// A translatable string with its last render arguments.
type Shape = (String, Vec<(String, String)>);

/// Everything the app set on one widget that needs re-applying on a
/// locale switch. Widgets never registered here are never rewritten.
#[derive(Default)]
struct Registered {
    text: Option<Shape>,
    placeholder: Option<Shape>,
    tooltip: Option<Shape>,
    heading: Option<String>,
    body: Option<String>,
    responses: Vec<(String, String)>,
    /// The widget's title slot: window/dialog title, or an Adw
    /// preferences page/group/row title — one field, each widget matches
    /// exactly one of the downcasts in apply().
    title: Option<Shape>,
    /// A preferences row's subtitle.
    subtitle: Option<Shape>,
    /// A ComboRow's item msgids — the model is rebuilt in the
    /// new locale (the selected index survives).
    combo_items: Option<Vec<String>>,
}

thread_local! {
    static CURRENT: RefCell<String> = RefCell::new("en".to_string());
    /// Parsed catalogs, keyed by language — parsed once per language and
    /// LEAKED on first use (a process-lifetime cache; the leak is the
    /// point: it removes every borrow/lifetime dance from the lookup and
    /// a rehashing HashMap reference would have been unsound).
    static PARSED: RefCell<HashMap<&'static str, &'static HashMap<String, String>>> =
        RefCell::new(HashMap::new());
    /// widget pointer -> what the app set on it.
    static REGISTRY: RefCell<HashMap<usize, Registered>> = RefCell::new(HashMap::new());
    /// Live registered dialogs. A PRESENTED `AlertDialog` is out-of-tree
    /// (measured, libadwaita 1.10: its own private GtkWindow — not in
    /// `app.windows()`, not in the window's widget tree), so the widget
    /// walk never reaches it. The weak refs do; `WeakRef` clears when the
    /// dialog finalizes, so a freed dialog can never be reached through a
    /// reused pointer (the same reason the walk prunes).
    static DIALOGS: RefCell<Vec<gtk::glib::WeakRef<gtk::Widget>>> = const { RefCell::new(Vec::new()) };
}

fn current_lang() -> String {
    CURRENT.with(|c| c.borrow().clone())
}

fn catalog(lang: &str) -> Option<&'static HashMap<String, String>> {
    PARSED.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(existing) = p.get(lang) {
            return Some(*existing);
        }
        let blob = CATALOGS.iter().find(|(l, _)| *l == lang).map(|(_, b)| *b);
        let map = match blob {
            Some(b) if !b.is_empty() => parse_mo(b),
            _ => HashMap::new(),
        };
        let key: &'static str = Box::leak(lang.to_owned().into_boxed_str());
        let leaked: &'static HashMap<String, String> = Box::leak(Box::new(map));
        p.insert(key, leaked);
        Some(leaked)
    })
}

/// The locale codes the `language` setting accepts.
pub fn is_locale(code: &str) -> bool {
    code == "en" || LANGS.contains(&code)
}

/// Resolve the `language` setting (GSettings) to a catalog language:
/// an explicit locale wins; "system" follows the C/POSIX env vars; anything
/// unknown falls back to English (the safe default — the `system`
/// resolution contract).
pub fn resolve_locale(setting: &str) -> String {
    if setting != "system" {
        return if is_locale(setting) {
            setting.to_string()
        } else {
            "en".to_string()
        };
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            let base = v.split(['.', '@']).next().unwrap_or("");
            if base == "C" || base == "POSIX" {
                return "en".to_string();
            }
            let lang = base.split('_').next().unwrap_or("");
            if lang == "en" || LANGS.contains(&lang) {
                return lang.to_string();
            }
        }
    }
    "en".to_string()
}

pub fn set_locale(code: &str) {
    CURRENT.with(|c| *c.borrow_mut() = code.to_string());
}

/// Translate a msgid; an empty msgstr or a miss degrades to the msgid.
pub fn tr(msgid: &str) -> String {
    let lang = current_lang();
    if lang == "en" {
        return msgid.to_string();
    }
    catalog(&lang)
        .and_then(|c| c.get(msgid))
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| msgid.to_string())
}

/// Translate, then substitute `{name}` placeholders. Arguments are
/// already-rendered DATA (callers pre-translate the words among them).
pub fn t_fmt(msgid: &str, args: &[(&str, &str)]) -> String {
    let mut out = tr(msgid);
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

fn shape(msgid: &str) -> Shape {
    (msgid.to_string(), Vec::new())
}

fn register<F: FnOnce(&mut Registered)>(ptr: usize, f: F) {
    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        f(r.entry(ptr).or_default());
    });
}

fn track_dialog(dlg: &adw::AlertDialog) {
    track_surface(dlg);
}

fn wptr(w: &impl IsA<gtk::Widget>) -> usize {
    w.as_ptr() as usize
}

// --- registration helpers: set the string AND remember its msgid ---------

pub fn label(w: &gtk::Label, msgid: &str) {
    w.set_text(&tr(msgid));
    register(wptr(w), |e| e.text = Some(shape(msgid)));
}

pub fn label_fmt(w: &gtk::Label, msgid: &str, args: impl IntoIterator<Item = (String, String)>) {
    let args: Vec<(String, String)> = args.into_iter().collect();
    w.set_text(&render(&(msgid.to_string(), args.clone())));
    register(wptr(w), |e| e.text = Some((msgid.to_string(), args)));
}

pub fn button(w: &gtk::Button, msgid: &str) {
    w.set_label(&tr(msgid));
    register(wptr(w), |e| e.text = Some(shape(msgid)));
}

pub fn toggle(w: &gtk::ToggleButton, msgid: &str) {
    w.set_label(&tr(msgid));
    register(wptr(w), |e| e.text = Some(shape(msgid)));
}

pub fn placeholder(w: &gtk::Entry, msgid: &str) {
    w.set_placeholder_text(Some(&tr(msgid)));
    register(wptr(w), |e| e.placeholder = Some(shape(msgid)));
}

pub fn tooltip(w: &impl IsA<gtk::Widget>, msgid: &str) {
    w.set_tooltip_text(Some(&tr(msgid)));
    register(wptr(w), |e| e.tooltip = Some(shape(msgid)));
}

/// A tooltip rendered from a template (the model select's error contract:
/// "Models could not be loaded: {error}" — the error text is data and
/// passes through `tr` unchanged).
pub fn tooltip_fmt(
    w: &impl IsA<gtk::Widget>,
    msgid: &str,
    args: impl IntoIterator<Item = (String, String)>,
) {
    let args: Vec<(String, String)> = args.into_iter().collect();
    w.set_tooltip_text(Some(&render(&(msgid.to_string(), args.clone()))));
    register(wptr(w), |e| e.tooltip = Some((msgid.to_string(), args)));
}

pub fn window_title(w: &impl IsA<gtk::Window>, msgid: &str, args: &[(&str, &str)]) {
    w.set_title(Some(&t_fmt(msgid, args)));
    let shape = (
        msgid.to_string(),
        args.iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
    );
    register(wptr(w.as_ref()), |e| e.title = Some(shape));
}

/// Identity marker for msgids that live in the PURE cores (the refusal
/// presentation, the uniqueness labels): the literal stays a literal in
/// the source (xgettext sees it via the build.rs keyword), the model
/// carries the English msgid, and rendering applies `tr` at the widget.
/// An Adw preferences row title — ComboRow, EntryRow, SwitchRow,
/// SpinRow, ActionRow, … all ARE-A PreferencesRow.
pub fn row_title(r: &impl IsA<adw::PreferencesRow>, msgid: &str) {
    r.set_title(&tr(msgid));
    register(wptr(r.as_ref()), |e| e.title = Some(shape(msgid)));
}

pub fn row_title_fmt(
    r: &impl IsA<adw::PreferencesRow>,
    msgid: &str,
    args: impl IntoIterator<Item = (String, String)>,
) {
    let owned: Vec<(String, String)> = args.into_iter().collect();
    let pairs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    r.set_title(&t_fmt(msgid, &pairs));
    register(wptr(r.as_ref()), |e| {
        e.title = Some((msgid.to_string(), owned))
    });
}

/// A row subtitle — ActionRow is where subtitles live (the subtitle
/// property is on the subclasses, not on PreferencesRow itself).
pub fn row_subtitle(
    r: &adw::ActionRow,
    msgid: &str,
    args: impl IntoIterator<Item = (String, String)>,
) {
    let owned: Vec<(String, String)> = args.into_iter().collect();
    let pairs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    r.set_subtitle(&t_fmt(msgid, &pairs));
    register(wptr(r), |e| e.subtitle = Some((msgid.to_string(), owned)));
}

pub fn page_title(p: &adw::PreferencesPage, msgid: &str) {
    p.set_title(&tr(msgid));
    register(wptr(p), |e| e.title = Some(shape(msgid)));
}

pub fn group_title(g: &adw::PreferencesGroup, msgid: &str) {
    g.set_title(&tr(msgid));
    register(wptr(g), |e| e.title = Some(shape(msgid)));
}

/// An AdwDialog title, tracked for the switch (the settings
/// dialog — an AdwDialog surface of its own, the measured fact).
pub fn dialog_title(d: &impl IsA<adw::Dialog>, msgid: &str, args: &[(&str, &str)]) {
    d.set_title(&t_fmt(msgid, args));
    register(wptr(d.as_ref()), |e| {
        e.title = Some((
            msgid.to_string(),
            args.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ))
    });
    track_surface(d.as_ref());
}

/// Track a widget for the locale switch even when it is NOT under any
/// app window (dialog surfaces of their own). Public for the widgets the
/// dialog helpers above do not cover (PreferencesDialog).
pub fn track_surface(w: &impl IsA<gtk::Widget>) {
    DIALOGS.with(|d| {
        let w_ref = gtk::glib::WeakRef::<gtk::Widget>::new();
        w_ref.set(Some(w.as_ref()));
        d.borrow_mut().push(w_ref);
    });
}

/// A ComboRow whose items are msgids (the language picker — the
/// item list re-renders on the switch, the selected index survives).
pub fn combo(c: &adw::ComboRow, items: &[&str]) {
    let translated: Vec<String> = items.iter().map(|m| tr(m)).collect();
    let refs: Vec<&str> = translated.iter().map(String::as_str).collect();
    c.set_model(Some(&gtk::StringList::new(&refs)));
    register(wptr(c), |e| {
        e.combo_items = Some(items.iter().map(|m| m.to_string()).collect());
    });
}

/// An extraction marker for msgids that are NOT translated at the call
/// site (the language picker's item list — `combo()` translates
/// the items when it builds the model, so the call site holds msgids).
/// xgettext sees `msgid:` via the build.rs keyword list; identity at
/// runtime.
pub const fn msgid(m: &'static str) -> &'static str {
    m
}

pub fn msg(text: &str) -> String {
    text.to_string()
}

/// A response button for `dialog`/`dialog_heading` (response id, msgid).
pub fn resp(id: &str, msgid: &str) -> (String, String) {
    (id.to_string(), msgid.to_string())
}

pub fn dialog(dlg: &adw::AlertDialog, heading: &str, body: &str, responses: &[(String, String)]) {
    dlg.set_heading(Some(&tr(heading)));
    dlg.set_body(&tr(body));
    for (id, msgid) in responses {
        dlg.add_response(id, &tr(msgid));
    }
    register(wptr(dlg), |e| {
        e.heading = Some(heading.to_string());
        e.body = Some(body.to_string());
        e.responses = responses.to_vec();
    });
    track_dialog(dlg);
}

pub fn dialog_heading(dlg: &adw::AlertDialog, heading: &str, responses: &[(String, String)]) {
    dlg.set_heading(Some(&tr(heading)));
    for (id, msgid) in responses {
        dlg.add_response(id, &tr(msgid));
    }
    register(wptr(dlg), |e| {
        e.heading = Some(heading.to_string());
        e.responses = responses.to_vec();
    });
    track_dialog(dlg);
}

/// An AdwDialog's body on its own (paired with [`dialog_heading`]:
/// heading + body + responses, each registered for the locale switch —
/// xgettext extracts both halves through their own keywords, so the
/// pair needs no plural-shaped keyword of its own).
pub fn dialog_body(d: &adw::AlertDialog, msgid: &str) {
    d.set_body(&tr(msgid));
    register(wptr(d), |e| e.body = Some(msgid.to_string()));
    track_dialog(d);
}

fn render(shape: &Shape) -> String {
    let args: Vec<(&str, &str)> = shape
        .1
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    t_fmt(&shape.0, &args)
}

// --- the switch: re-apply every registered string in a new locale -------

fn apply(w: &gtk::Widget, e: &Registered) {
    if let Some(s) = &e.text {
        let text = render(s);
        if let Some(l) = w.downcast_ref::<gtk::Label>() {
            l.set_text(&text);
        } else if let Some(b) = w.downcast_ref::<gtk::Button>() {
            b.set_label(&text);
        } else if let Some(t) = w.downcast_ref::<gtk::ToggleButton>() {
            t.set_label(&text);
        }
    }
    if let Some(s) = &e.placeholder
        && let Some(en) = w.downcast_ref::<gtk::Entry>()
    {
        en.set_placeholder_text(Some(&render(s)));
    }
    if let Some(s) = &e.tooltip {
        w.set_tooltip_text(Some(&render(s)));
    }
    if let Some(d) = w.downcast_ref::<adw::AlertDialog>() {
        if let Some(h) = &e.heading {
            d.set_heading(Some(&tr(h)));
        }
        if let Some(b) = &e.body {
            d.set_body(&tr(b));
        }
        if !e.responses.is_empty() {
            // The label of an existing response has no setter — remove
            // and re-add in the stored order (measured: the order is
            // kept; only with-style entries would need the style back,
            // the app adds none).
            for (id, _) in &e.responses {
                d.remove_response(id);
            }
            for (id, m) in &e.responses {
                d.add_response(id, &tr(m));
            }
        }
    }
    if let Some(s) = &e.title {
        let text = render(s);
        if let Some(win) = w.downcast_ref::<gtk::Window>() {
            win.set_title(Some(&text));
        } else if let Some(d) = w.downcast_ref::<adw::Dialog>() {
            d.set_title(&text);
        } else if let Some(p) = w.downcast_ref::<adw::PreferencesPage>() {
            p.set_title(&text);
        } else if let Some(g) = w.downcast_ref::<adw::PreferencesGroup>() {
            g.set_title(&text);
        } else if let Some(r) = w.downcast_ref::<adw::PreferencesRow>() {
            r.set_title(&text);
        }
    }
    if let Some(s) = &e.subtitle
        && let Some(r) = w.downcast_ref::<adw::ActionRow>()
    {
        r.set_subtitle(&render(s));
    }
    if let Some(items) = &e.combo_items
        && let Some(c) = w.downcast_ref::<adw::ComboRow>()
    {
        let translated: Vec<String> = items.iter().map(|m| tr(m)).collect();
        let refs: Vec<&str> = translated.iter().map(String::as_str).collect();
        // Replace the item text IN PLACE (splice). Swapping the whole
        // StringList resets the row's selection to 0 — and a settings
        // handler reads every selection change as a user choice (the
        // probe measured the swap echoing a `language=system`
        // write over the user's real choice).
        match c.model().and_then(|m| m.downcast::<gtk::StringList>().ok()) {
            Some(list) => list.splice(0, list.n_items(), &refs),
            None => c.set_model(Some(&gtk::StringList::new(&refs))),
        }
    }
}

/// Apply the switch to every live dialog the walk cannot reach, and drop
/// the dead ones (their registry entries then prune with them).
fn walk_dialogs(visited: &mut HashSet<usize>) {
    DIALOGS.with(|d| {
        let mut d = d.borrow_mut();
        d.retain(|w| {
            let Some(w) = w.upgrade() else {
                return false;
            };
            walk(&w, visited);
            true
        });
    });
}

fn walk(w: &gtk::Widget, visited: &mut HashSet<usize>) {
    let ptr = w.as_ptr() as usize;
    visited.insert(ptr);
    REGISTRY.with(|r| {
        let r = r.borrow();
        if let Some(e) = r.get(&ptr) {
            apply(w, e);
        }
    });
    if let Some(child) = w.first_child() {
        walk(&child, visited);
        let mut next = child.next_sibling();
        while let Some(s) = next {
            walk(&s, visited);
            next = s.next_sibling();
        }
    }
}

/// Retranslate a widget tree in the CURRENT locale, and prune registry
/// entries whose widgets are gone (freed widget pointers can be reused —
/// pruning is what keeps the registry from rewriting a NEW widget's data).
pub fn retranslate(root: &impl IsA<gtk::Widget>) {
    let mut visited = HashSet::new();
    walk(root.as_ref(), &mut visited);
    walk_dialogs(&mut visited);
    REGISTRY.with(|r| r.borrow_mut().retain(|ptr, _| visited.contains(ptr)));
}

/// Retranslate every window of the application (sheets and dialogs are
/// adw::Window/AlertDialog surfaces of their own — the windows() list
/// reaches them, the measured fact). Registry pruning runs once over
/// the union of all trees.
pub fn retranslate_all(app: &gtk::Application) {
    let mut visited = HashSet::new();
    for w in app.windows() {
        walk(w.as_ref(), &mut visited);
    }
    walk_dialogs(&mut visited);
    REGISTRY.with(|r| r.borrow_mut().retain(|ptr, _| visited.contains(ptr)));
}

// --- the .mo reader (GNU msgfmt output, little-endian) ------------------

fn parse_mo(bytes: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let get_u32 = |at: usize| -> Option<u32> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    if get_u32(0) != Some(0x9504_12de) {
        // Not little-endian GNU .mo (the BE magic is the byte-swapped
        // value) — degrade to "no catalog", every string shows English.
        return map;
    }
    let (Some(count), Some(orig_off), Some(trans_off)) = (get_u32(8), get_u32(12), get_u32(16))
    else {
        return map;
    };
    for i in 0..count {
        let (Some(olen), Some(ooff), Some(tlen), Some(toff)) = (
            get_u32(orig_off as usize + 8 * i as usize),
            get_u32(orig_off as usize + 8 * i as usize + 4),
            get_u32(trans_off as usize + 8 * i as usize),
            get_u32(trans_off as usize + 8 * i as usize + 4),
        ) else {
            break;
        };
        let (Some(orig), Some(trans)) = (
            bytes.get(ooff as usize..(ooff + olen) as usize),
            bytes.get(toff as usize..(toff + tlen) as usize),
        ) else {
            break;
        };
        // Plural entries: the msgid carries \0-separated forms and the
        // msgstr \0-separated translations. The app has no plurals —
        // index the singular form with the first translation.
        let msgid = orig.split(|b| *b == 0).next().unwrap_or(b"");
        let msgstr = trans.split(|b| *b == 0).next().unwrap_or(b"");
        if msgid.is_empty() {
            continue; // the header entry
        }
        map.insert(
            String::from_utf8_lossy(msgid).into_owned(),
            String::from_utf8_lossy(msgstr).into_owned(),
        );
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE: these tests only exercise the pure core (resolution, the .mo
    // reader, t_fmt). The widget registration needs a display — the live
    // switch is proven by the probe example.

    #[test]
    fn the_setting_resolution_follows_the_contract() {
        assert_eq!(resolve_locale("de"), "de");
        assert_eq!(resolve_locale("tr"), "tr");
        assert_eq!(resolve_locale("en"), "en");
        // Unknown explicit choices degrade to English, they do not guess.
        assert_eq!(resolve_locale("xx"), "en");
        assert!(!is_locale("xx"));
    }

    #[test]
    fn every_shipped_catalog_compiles_and_is_keyed_by_msgid() {
        for (lang, blob) in CATALOGS {
            assert!(
                !blob.is_empty(),
                "msgfmt must compile data/po/{lang}.po — it is a native build dependency"
            );
            let map = parse_mo(blob);
            assert!(!map.is_empty(), "{lang}: the catalog carries entries");
        }
    }

    #[test]
    fn the_mo_reader_degrades_on_garbage() {
        assert!(parse_mo(b"not a mo").is_empty());
        // Big-endian magic (0xde120495 LE-read): refused, English shows.
        assert!(parse_mo(&[0x95u8, 0x04, 0x12, 0xde, 0, 0, 0, 0]).is_empty());
    }

    #[test]
    fn placeholders_substitute_after_translation() {
        set_locale("en");
        assert_eq!(
            t_fmt("Saved to {path}", &[("path", "/x/y")]),
            "Saved to /x/y"
        );
        // A miss degrades to the msgid — arbitrary data (an AI error text)
        // passes through untouched.
        assert_eq!(
            tr("network error: connection refused"),
            "network error: connection refused"
        );
    }

    #[test]
    fn untranslated_msgstr_falls_back_to_the_msgid() {
        // The header entry never enters the map; an empty msgstr must not
        // blank a visible string — build a tiny catalog by hand.
        let mo = build_mo(&[("Hello", "")]);
        let map = parse_mo(&mo);
        assert_eq!(map.get("Hello").map(String::as_str), Some(""));
        // Through tr(), the empty msgstr filters out to the msgid:
        set_locale("de");
        assert_eq!(tr("Hello"), "Hello");
        set_locale("en");
    }

    // --- the coverage gate (the i18n.coverage.test.ts mirror):
    // every .po carries exactly the msgids the source extracted (the
    // build.rs pot), and every msgstr is non-empty. A new UI string
    // without translations, a stale .po entry, or a dropped locale goes
    // red here. ---

    /// Parse (msgid, msgstr) pairs out of a gettext source file
    /// (msgid line + continuation lines, then the msgstr block).
    fn parse_po(path: &std::path::Path) -> Vec<(String, String)> {
        let text = std::fs::read_to_string(path).expect("the po file exists");
        let lines: Vec<&str> = text.lines().collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < lines.len() {
            let l = lines[i].trim();
            if let Some(first) = l.strip_prefix("msgid ") {
                let msgid = read_string_run(first, &lines, &mut i);
                while i < lines.len() && lines[i].trim().is_empty() {
                    i += 1;
                }
                if i < lines.len()
                    && let Some(first) = lines[i].trim().strip_prefix("msgstr ")
                {
                    let msgstr = read_string_run(first, &lines, &mut i);
                    if !msgid.is_empty() {
                        out.push((msgid, msgstr));
                    }
                }
                continue;
            }
            i += 1;
        }
        out
    }

    fn read_string_run(first: &str, lines: &[&str], i: &mut usize) -> String {
        let mut parts: Vec<String> = Vec::new();
        let t = first.trim();
        if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
            parts.push(t[1..t.len() - 1].to_string());
        }
        *i += 1;
        while *i < lines.len() {
            let l = lines[*i].trim();
            if l.len() >= 2 && l.starts_with('"') && l.ends_with('"') {
                parts.push(l[1..l.len() - 1].to_string());
                *i += 1;
            } else {
                break;
            }
        }
        parts.join("")
    }

    /// The toolchain probe (NR-45): the coverage gate compares the
    /// dictionaries against the POT the build extracted — a container
    /// image whose xgettext does not know `--language=Rust` makes
    /// build.rs degrade to a warning (the POT cannot carry the Rust
    /// strings), and the comparison would then fail on missing entries,
    /// not on the dictionaries. The probe runs the same toolchain check
    /// on a small fixture: exit 0 = Rust-capable gettext. Unsupported:
    /// the test skips itself with a named reason (the local suite stays
    /// the gate — hard rule 5).
    fn xgettext_knows_rust() -> bool {
        let fixture = std::env::temp_dir().join(format!(
            "re-gestalt-xgettext-probe-{}.rs",
            std::process::id()
        ));
        std::fs::write(&fixture, "fn main() { tr(\"Hello\"); }\n").unwrap();
        let ok = std::process::Command::new("xgettext")
            .args(["--language=Rust", "--keyword=tr:1", "-o", "/dev/null"])
            .arg(&fixture)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = std::fs::remove_file(&fixture);
        ok
    }

    #[test]
    fn every_locale_carries_exactly_the_extracted_msgids_with_full_translations() {
        if !xgettext_knows_rust() {
            eprintln!(
                "SKIP (named reason): xgettext lacks --language=Rust — \
                 the i18n coverage gate needs a Rust-capable gettext"
            );
            return;
        }
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let pot_path = std::path::Path::new(env!("OUT_DIR"))
            .join("po")
            .join("re-gestalt.pot");
        let pot = parse_po(&pot_path);
        assert!(
            pot.len() > 60,
            "the pot must carry the UI strings (xgettext ran): {}",
            pot.len()
        );
        let pot_ids: std::collections::BTreeSet<&str> =
            pot.iter().map(|(m, _)| m.as_str()).collect();
        for lang in LANGS {
            let po = parse_po(&manifest.join("data").join("po").join(format!("{lang}.po")));
            assert!(!po.is_empty(), "{lang}: the po carries entries");
            let ids: std::collections::BTreeSet<&str> =
                po.iter().map(|(m, _)| m.as_str()).collect();
            // Every extracted msgid is present ...
            let missing: Vec<&&str> = pot_ids.iter().filter(|m| !ids.contains(**m)).collect();
            assert!(
                missing.is_empty(),
                "{lang}: untranslated msgids: {missing:?}"
            );
            // ... and nothing stale is kept (a renamed msgid must not
            // leave a phantom translation behind).
            let stale: Vec<&&str> = ids.iter().filter(|m| !pot_ids.contains(**m)).collect();
            assert!(stale.is_empty(), "{lang}: stale po entries: {stale:?}");
            // ... and every msgstr is non-empty (the coverage failure).
            let empty: Vec<&String> = po
                .iter()
                .filter(|(_, t)| t.is_empty())
                .map(|(m, _)| m)
                .collect();
            assert!(empty.is_empty(), "{lang}: empty translations for {empty:?}");
            // Placeholders survive the translation ({name}, {count}, …).
            let ph_re_missing: Vec<&String> = po
                .iter()
                .filter(|(m, t)| {
                    let mut want: Vec<String> = Vec::new();
                    let mut src = m.as_str();
                    while let Some(a) = src.find('{') {
                        if let Some(b) = src[a..].find('}') {
                            want.push(src[a..a + b + 1].to_string());
                            src = &src[a + b + 1..];
                        } else {
                            break;
                        }
                    }
                    want.iter().any(|p| !t.contains(p))
                })
                .map(|(m, _)| m)
                .collect();
            assert!(
                ph_re_missing.is_empty(),
                "{lang}: translations dropped placeholders: {ph_re_missing:?}"
            );
        }
    }

    /// A minimal valid little-endian .mo (no hash table).
    fn build_mo(pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut strings = Vec::<(Vec<u8>, Vec<u8>)>::new();
        strings.push((
            Vec::new(),
            b"Content-Type: text/plain; charset=UTF-8\n".to_vec(),
        ));
        for (m, t) in pairs {
            strings.push((m.as_bytes().to_vec(), t.as_bytes().to_vec()));
        }
        let count = strings.len() as u32;
        let header = 28;
        let tables = 16 * count as usize;
        let mut blob = Vec::new();
        let mut strs = Vec::new();
        let mut orig_table = Vec::new();
        let mut trans_table = Vec::new();
        for (o, t) in &strings {
            let oo = (header + tables + strs.len()) as u32;
            strs.extend_from_slice(o);
            strs.push(0);
            let to = (header + tables + strs.len()) as u32;
            strs.extend_from_slice(t);
            strs.push(0);
            orig_table.extend_from_slice(&(o.len() as u32).to_le_bytes());
            orig_table.extend_from_slice(&oo.to_le_bytes());
            trans_table.extend_from_slice(&(t.len() as u32).to_le_bytes());
            trans_table.extend_from_slice(&to.to_le_bytes());
        }
        blob.extend_from_slice(&0x9504_12deu32.to_le_bytes());
        blob.extend_from_slice(&0u32.to_le_bytes()); // revision
        blob.extend_from_slice(&count.to_le_bytes());
        blob.extend_from_slice(&(header as u32).to_le_bytes());
        blob.extend_from_slice(&((header + 8 * count as usize) as u32).to_le_bytes());
        blob.extend_from_slice(&0u32.to_le_bytes()); // hash size
        blob.extend_from_slice(&0u32.to_le_bytes()); // hash offset
        blob.extend_from_slice(&orig_table);
        blob.extend_from_slice(&trans_table);
        blob.extend_from_slice(&strs);
        blob
    }
}
