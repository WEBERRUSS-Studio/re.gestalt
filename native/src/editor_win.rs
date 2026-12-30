// editor_win.rs — the editor window. The editor mode's
// contract, ported to a native window: open / edit / save round-trip, the
// dirty marker + the discard guard for every path that would drop unsaved
// text (the original EditorView: confirm, then decide), save (Ctrl+S) with
// save-target memory, save-as, close — and close only HIDES the window
// (the pattern: the next tray "Editor" re-presents the same
// instance, document and all).
//
// It is a lib module built fully imperatively (the onboarding pattern):
// relm4 0.11 has no secondary-window support (no AppWindow/AppStart —
// measured 2026-12-16), and the window is owned by main()'s tray wiring,
// not by the component loop. All file I/O goes through the editor module's
// guards; the discard/error dialogs are AdwAlertDialogs.
//
// Scope boundary: the Source↔Rendered toggle, the instruct→diff→accept
// flow, the plan surface, the tabs and the undo stack each landed in an
// earlier step.

// The gtk_v4_10 libadwaita feature (UX-05 — AdwOverlaySplitView, the
// collapsible AI panel the owner chose) enables gtk-rs's v4_10 cfg, which
// marks the pre-4.10 GTK APIs this file uses deprecated (StyleContext::
// lookup_color for the search/markdown accents, Widget::hide). The runtime
// is GTK 4.24 — they work; migrating to the 4.10+ replacements is separate
// future work. The allow keeps the `-D warnings` gate green.
#![allow(deprecated)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

// The lib target sees the raw crate names (the bin's adw/gtk come from
// relm4's prelude re-exports — measured 2026-12-16).
use gtk4 as gtk;
use libadwaita as adw;

use adw::prelude::*;
use gtk4::glib::Propagation;

use crate::ai;
use crate::contracts::{self, RuleStatus};
use crate::critique::{self, CritiqueRole, FindingKind};
use crate::diff_review::{self, ChangeDecision};
use crate::editor;
use crate::history::{self, Outcome};
use crate::i18n;
use crate::inline_markdown;
use crate::model_routing::{self, WorkflowStep};
use crate::profiles;
use crate::prompt_build::PromptSelections;
use crate::recipes::{self, Recipe, RecipeRun, RecipeRunStatus, RecipeStep, RecipeStepKind};
use crate::recovery;
use crate::render;
use crate::thinking::{self, ThinkingDepth};
use crate::tournament::{Scores, Tournament, VariantDraft};
use crate::tournament_ui::TournamentUi;
use crate::variants::{self, VariantMode};

const CONTEXT_EXCLUDED_TAG: &str = "aw-context-excluded";
const CONTEXT_FROZEN_TAG: &str = "aw-context-frozen";
const INLINE_MARKER_TAG: &str = "re-gestalt-md-inline-marker";
const CRITIQUE_TAGS: [FindingKind; 4] = [
    FindingKind::UnsupportedClaim,
    FindingKind::Cliche,
    FindingKind::Taboo,
    FindingKind::PassiveEvasion,
];

fn critique_tag_name(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::UnsupportedClaim => "aw-critique-unsupported-claim",
        FindingKind::Cliche => "aw-critique-cliche",
        FindingKind::Taboo => "aw-critique-taboo",
        FindingKind::PassiveEvasion => "aw-critique-passive-evasion",
    }
}

/// The shared editor instance (None until the first tray "Editor" opens
/// it; then the SAME window is re-presented — hidden on close, never
/// destroyed).
pub type EditorState = Rc<RefCell<Option<Rc<EditorDoc>>>>;

/// The thinking UI state (AW-04): the toggle + the picked depth + the
/// picked preset. Session state — the rounds read it when they build
/// their `PromptSelections`; the profile store (AW-07) will persist the
/// textart/tone/taboo layer, the thinking controls ride the round.
#[derive(Debug, Clone, Default)]
struct ThinkingUiState {
    enabled: bool,
    depth: ThinkingDepth,
    /// The index into `thinking::THINKING_PRESETS` (0 = "None").
    preset: usize,
}

struct ContextUi {
    toggle: gtk::ToggleButton,
    section: gtk::Box,
    exclude: gtk::Button,
    freeze: gtk::Button,
    clear: gtk::Button,
    status: gtk::Label,
}

impl ContextUi {
    fn new() -> Self {
        Self {
            toggle: gtk::ToggleButton::new(),
            section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            exclude: gtk::Button::new(),
            freeze: gtk::Button::new(),
            clear: gtk::Button::new(),
            status: gtk::Label::new(None),
        }
    }
}

/// AW-B03 owns a read-only critique surface. The source buffer remains the
/// only editable document; this struct never exposes an accept/insert action.
struct CritiqueUi {
    toggle: gtk::ToggleButton,
    section: gtk::Box,
    scan: gtk::Button,
    ask: gtk::Button,
    clear: gtk::Button,
    status: gtk::Label,
    report: gtk::TextView,
    report_scroll: gtk::ScrolledWindow,
}

impl CritiqueUi {
    fn new() -> Self {
        Self {
            toggle: gtk::ToggleButton::new(),
            section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            scan: gtk::Button::new(),
            ask: gtk::Button::new(),
            clear: gtk::Button::new(),
            status: gtk::Label::new(None),
            report: gtk::TextView::new(),
            report_scroll: gtk::ScrolledWindow::new(),
        }
    }
}

/// AW-B09 recipe library and run surface. The widgets are shared by all
/// tabs; the active run keeps its stable tab target and never retargets a
/// delayed result to whichever document is visible when it arrives.
struct RecipeUi {
    toggle: gtk::ToggleButton,
    section: gtk::Box,
    picker: gtk::DropDown,
    run: gtk::Button,
    stop: gtk::Button,
    save: gtk::Button,
    name: gtk::Entry,
    instruction: gtk::Entry,
    status: gtk::Label,
    report: gtk::TextView,
}

impl RecipeUi {
    fn new() -> Self {
        Self {
            toggle: gtk::ToggleButton::new(),
            section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            picker: gtk::DropDown::from_strings(&[]),
            run: gtk::Button::new(),
            stop: gtk::Button::new(),
            save: gtk::Button::new(),
            name: gtk::Entry::new(),
            instruction: gtk::Entry::new(),
            status: gtk::Label::new(None),
            report: gtk::TextView::new(),
        }
    }
}

impl ThinkingUiState {
    /// The selections for one round: the thinking toggle gates the
    /// composition (DEC-0058) and the payload (DEC-0059) — the preset
    /// prompt rides regardless (the assembler drops it when disabled).
    fn selections(&self) -> PromptSelections {
        let preset = thinking::THINKING_PRESETS
            .get(self.preset)
            .unwrap_or(&thinking::THINKING_PRESETS[0]);
        PromptSelections {
            thinking_enabled: self.enabled,
            thinking_depth: self.depth,
            thinking_preset: Some(preset.prompt.to_string()),
            ..Default::default()
        }
    }
}

/// The self-reference cell for the taboo list rebuild (AW-07): the
/// remove handlers call the rebuild through it — the borrow drops
/// before the call, so no re-borrow panic.
type RebuildCell = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// The exclusive picker group (the AW-04/05/06/07 pickers): flat
/// toggle-button rows, one active at a time — picking a row clears the
/// others and fires `on_pick` with the row index. The labels are i18n
/// msgids (registered — the live switch retranslates them); the store-
/// driven sections pass `String` names, the const tables pass
/// `&'static str` literals.
fn add_toggle_group<S: AsRef<str>>(
    parent: &gtk::Box,
    msgids: &[S],
    initial: usize,
    on_pick: Rc<dyn Fn(usize)>,
) {
    let buttons: Rc<Vec<gtk::ToggleButton>> = Rc::new(
        msgids
            .iter()
            .map(|m| {
                let b = gtk::ToggleButton::new();
                b.add_css_class("flat");
                b.set_halign(gtk::Align::Start);
                i18n::toggle(&b, m.as_ref());
                b
            })
            .collect(),
    );
    for (i, button) in buttons.iter().enumerate() {
        let siblings = buttons.clone();
        let pick = on_pick.clone();
        button.connect_toggled(move |b| {
            if !b.is_active() {
                return;
            }
            for (j, other) in siblings.iter().enumerate() {
                if j != i {
                    other.set_active(false);
                }
            }
            pick(i);
        });
        parent.append(button);
        if i == initial {
            button.set_active(true);
        }
    }
}

/// The round's selections (AW-04/05/06/07): the thinking state, the
/// sampling and presentation preset indices and the style layer (textart,
/// tone and taboo, from the JSON profile store) compose into one
/// `PromptSelections` — the three request call sites read this at send
/// time (owned — no borrow across await). The indices are clamped into
/// their tables (an out-of-range index reads as the first entry —
/// `Default`/`None` = no overrides).
fn round_selections(doc: &EditorDoc, tab_id: u64) -> PromptSelections {
    let mut sel = doc.thinking.borrow().selections();
    sel.request_tab_id = Some(tab_id);
    sel.sampling = crate::sampling::SAMPLING_PRESETS
        .get(doc.sampling.get())
        .copied()
        .flatten();
    if let Some(preset) = crate::presentation::PRESENTATION_PRESETS.get(doc.presentation.get()) {
        sel.presentation_preset = Some(preset.prompt.to_string());
    }
    crate::profiles::round_style(doc.textart.get(), doc.tone.get(), &mut sel);
    let rhetorical = *doc.rhetorical.borrow();
    sel.rhetorical = (!rhetorical.is_neutral()).then_some(rhetorical);
    let tone_target = doc.tone_preview_state.borrow().approved_target;
    if let Some(target) = tone_target {
        target.apply_to_selections(&mut sel);
    }
    sel
}

/// Resolve the global provider configuration and the durable per-step model
/// override immediately before a request. A damaged routing file fails the
/// round instead of silently sending to the global default model.
fn config_for_step(step: WorkflowStep) -> Result<ai::AIConfig, String> {
    let config = crate::settings::Store::open().ai_config();
    let routing = model_routing::load()?;
    Ok(routing.resolve(config, step))
}

fn config_for_recipe_step(step: &RecipeStep) -> Result<ai::AIConfig, String> {
    let config = crate::settings::Store::open().ai_config();
    let routing = model_routing::load()?;
    let workflow_step = if step.kind == RecipeStepKind::Transform {
        WorkflowStep::Transform
    } else {
        WorkflowStep::Critique
    };
    routing.resolve_recipe_step(config, workflow_step, step.model.as_deref())
}

/// Resolve the contract for one targeted edit without hiding a compression
/// request behind the static contract picker. Intent actions pass an explicit
/// contract override and therefore keep their own contract semantics.
fn edit_contract_for_round(
    contract_index: usize,
    budget: contracts::ChangeBudget,
    compression: Option<u8>,
    explicit_contract: bool,
) -> Result<Option<contracts::Contract>, String> {
    if !explicit_contract
        && let Some(percent) = compression
        && percent < 100
    {
        return contracts::compression_contract(percent).map(Some);
    }
    Ok(contracts::contract_at(contract_index).map(|contract| contract.with_budget(budget)))
}

/// The stable identity of the tab that started a round. The numeric id is
/// session-unique and never reused after a close; the history key is the
/// fallback record destination when that tab has already been closed.
#[derive(Clone)]
struct TabTarget {
    id: u64,
    thread_key: String,
}

/// The active round for one window-level busy flag. Keeping the tab id in
/// the token prevents a delayed result from completing a newer round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequestRound {
    tab_id: u64,
    generation: u64,
}

impl RequestRound {
    fn new(target: &TabTarget, generation: u64) -> Self {
        Self {
            tab_id: target.id,
            generation,
        }
    }
}

impl TabTarget {
    fn new(tab: &Tab) -> Self {
        Self {
            id: tab.id,
            thread_key: tab_history_key(tab),
        }
    }
}

/// The instruct round-trip message: the outcome plus the captured
/// selection range plus the stable tab target at send time (the proposal
/// must land on the document it was made for, never the one that happens
/// to be selected when the AI answers) plus the round's instruction +
/// model (UX-07 — the resolved turn records them on the thread).
struct ProposeMsg {
    outcome: Result<ai::EditProposal, String>,
    generation: u64,
    start: usize,
    end: usize,
    /// The exact selected source sent to the edit contract. The granular
    /// review is built from this snapshot, never from a later buffer state.
    source: String,
    /// The unprojected selection captured with the same character range.
    /// Context exclusions must not make Accept compare different strings.
    original_source: String,
    target: TabTarget,
    instruction: String,
    model: String,
    contract: Option<contracts::Contract>,
}

/// The plan round-trip message: the outcome plus the stable tab target at
/// send time (same landing rule as the proposal) plus the round's
/// instruction + model (UX-07).
struct PlanMsg {
    outcome: Result<Vec<ai::ResolvedEdit>, String>,
    generation: u64,
    target: TabTarget,
    instruction: String,
    model: String,
}

/// The chat round-trip message (UX-08): the answer (or the error) plus
/// the stable tab target at send time (the same landing rule) plus the
/// round's instruction + model — the thread records the Question turn.
struct ChatMsg {
    outcome: Result<String, String>,
    generation: u64,
    target: TabTarget,
    instruction: String,
    model: String,
    /// `/btw` answers stay transient unless the user explicitly opts in to
    /// adding this answer to the persistent conversation.
    ephemeral: bool,
}

/// A read-only critique round. The answer is report data, never a proposal
/// or a buffer write; the stable target keeps late answers on their source tab.
struct CritiqueMsg {
    outcome: Result<String, String>,
    generation: u64,
    target: TabTarget,
    instruction: String,
    model: String,
}

/// AW-B10 tone detection is read-only. The source snapshot prevents a late
/// estimate from being painted over a changed selection or document.
struct ToneMsg {
    outcome: Result<crate::tone::ToneEstimate, String>,
    generation: u64,
    target: TabTarget,
    snapshot: crate::tone::ToneSourceSnapshot,
    resolved: model_routing::ResolvedRequestSnapshot,
    revision: u64,
}

#[derive(Clone)]
struct TonePreviewUi {
    state: Rc<RefCell<crate::tone::TonePreviewState>>,
    area: gtk::DrawingArea,
    label: gtk::Label,
    explanation: gtk::Label,
    status: gtk::Label,
}

impl TonePreviewUi {
    fn render(&self) {
        let target = self.state.borrow().target;
        match target {
            Some(target) => {
                i18n::label_fmt(
                    &self.label,
                    "Tone preview (not applied): {x}, {y}",
                    [
                        ("x".to_string(), target.abstract_concrete.to_string()),
                        ("y".to_string(), target.top_down_bottom_up.to_string()),
                    ],
                );
            }
            None => i18n::label(&self.label, "No tone target preview"),
        }
        self.area.queue_draw();
    }
}

struct StyleguideMsg {
    outcome: Result<Vec<crate::styleguide::StyleguideRule>, String>,
    generation: u64,
    target: TabTarget,
    pair: crate::styleguide::StyleguidePair,
    resolved: model_routing::ResolvedRequestSnapshot,
}

#[derive(Clone)]
struct StyleguidePreviewUi {
    before: gtk::TextView,
    after: gtk::TextView,
    suggestions: gtk::Box,
    status: gtk::Label,
    rules: Rc<RefCell<Vec<crate::styleguide::StyleguideRule>>>,
    state: Rc<RefCell<crate::styleguide::StyleguideState>>,
    updating: Rc<Cell<bool>>,
}

impl StyleguidePreviewUi {
    fn confirmed_pair(&self) -> Result<crate::styleguide::StyleguidePair, String> {
        let pair = self.state.borrow().pair()?;
        if buffer_text(&self.before.buffer()) != pair.before.replacement
            || buffer_text(&self.after.buffer()) != pair.after.text
        {
            return Err("The before/after pair changed — confirm it again".to_string());
        }
        Ok(pair)
    }

    fn sync_from_state(&self) {
        let rules = {
            let state = self.state.borrow();
            if state.suggestions_current() {
                state.suggestions.clone()
            } else {
                Vec::new()
            }
        };
        *self.rules.borrow_mut() = rules;
        self.render();
    }

    fn clear(&self) {
        self.updating.set(true);
        self.before.buffer().set_text("");
        self.after.buffer().set_text("");
        self.updating.set(false);
        self.state.borrow_mut().clear_suggestions();
        self.rules.borrow_mut().clear();
        self.render();
    }

    fn render(&self) {
        while let Some(old) = self.suggestions.first_child() {
            self.suggestions.remove(&old);
        }
        let rules = self.rules.borrow().clone();
        if rules.is_empty() {
            let empty = gtk::Label::new(None);
            i18n::label(&empty, "No styleguide suggestions yet.");
            empty.set_wrap(true);
            empty.set_xalign(0.0);
            empty.add_css_class("dim-label");
            self.suggestions.append(&empty);
            return;
        }
        for rule in rules {
            let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let description = gtk::Label::new(None);
            description.set_wrap(true);
            description.set_xalign(0.0);
            let apply = gtk::Button::new();
            match &rule {
                crate::styleguide::StyleguideRule::Tone { instruction } => {
                    i18n::label_fmt(
                        &description,
                        "Tone suggestion: {instruction}",
                        [("instruction".to_string(), instruction.clone())],
                    );
                    i18n::button(&apply, "Add tone suggestion");
                }
                crate::styleguide::StyleguideRule::Taboo {
                    word,
                    reason,
                    replacement,
                } => {
                    i18n::label_fmt(
                        &description,
                        "Taboo suggestion: {word}",
                        [("word".to_string(), word.clone())],
                    );
                    if let Some(reason) = reason {
                        let detail = gtk::Label::new(Some(reason));
                        detail.set_wrap(true);
                        detail.set_xalign(0.0);
                        detail.add_css_class("dim-label");
                        row.append(&detail);
                    }
                    if let Some(replacement) = replacement {
                        let detail = gtk::Label::new(Some(replacement));
                        detail.set_wrap(true);
                        detail.set_xalign(0.0);
                        detail.add_css_class("dim-label");
                        row.append(&detail);
                    }
                    i18n::button(&apply, "Add taboo suggestion");
                }
            }
            row.append(&description);
            let apply_ui = self.clone();
            apply.connect_clicked(move |_| {
                let current = {
                    let state = apply_ui.state.borrow();
                    state.current_suggestion(&rule)
                        && state.pair().is_ok_and(|pair| {
                            pair.before.replacement == buffer_text(&apply_ui.before.buffer())
                                && pair.after.text == buffer_text(&apply_ui.after.buffer())
                        })
                };
                if !current {
                    i18n::label(
                        &apply_ui.status,
                        "The before/after pair changed — suggestions must be requested again",
                    );
                    apply_ui.sync_from_state();
                    return;
                }
                let result = match &rule {
                    crate::styleguide::StyleguideRule::Tone { instruction } => {
                        profiles::add_tone_profile(instruction)
                    }
                    crate::styleguide::StyleguideRule::Taboo {
                        word,
                        reason,
                        replacement,
                    } => profiles::add_taboo(
                        word,
                        reason.as_deref().unwrap_or(""),
                        replacement.as_deref().unwrap_or(""),
                    ),
                };
                match result {
                    Ok(_) => {
                        apply_ui.state.borrow_mut().clear_suggestions();
                        apply_ui.sync_from_state();
                        i18n::label(&apply_ui.status, "Suggestion added to the style profiles");
                    }
                    Err(error) => {
                        apply_ui.status.set_text(&error);
                        apply_ui.status.add_css_class("error");
                    }
                }
            });
            row.append(&apply);
            self.suggestions.append(&row);
        }
    }
}

/// A recipe step crosses the same tokio-to-GTK bridge as the other editor
/// rounds. The original and projected sources are kept separate: exclusions
/// may change the model input without changing the range that Accept later
/// validates against the real buffer.
#[derive(Debug)]
enum RecipeStepOutput {
    Report(String),
    Proposal(ai::EditProposal),
}

/// The exact inputs of one recipe request. The editor validates this snapshot
/// again when the result arrives; a late answer cannot complete a step after
/// the document, selection, writing controls or model have changed.
struct RecipeRequestSnapshot {
    document: String,
    original_source: String,
    source: String,
    start: usize,
    end: usize,
    before: String,
    after: String,
    freeze: Vec<String>,
    protected_passages: Vec<String>,
    selections: PromptSelections,
    role: Option<critique::CritiqueRole>,
    model: String,
}

struct RecipeMsg {
    outcome: Result<RecipeStepOutput, String>,
    run_id: String,
    step_id: String,
    generation: u64,
    target: TabTarget,
    snapshot: RecipeRequestSnapshot,
    instruction: String,
}

#[derive(Clone)]
struct RecipeSource {
    document: String,
    start: usize,
    end: usize,
    explicit_selection: bool,
}

#[derive(Clone)]
struct RecipeSession {
    recipe: Recipe,
    run: RecipeRun,
    target: TabTarget,
    source: RecipeSource,
}

#[derive(Clone)]
struct RecipeProposal {
    run_id: String,
    step_id: String,
    tab_id: u64,
    protected_passages: Vec<String>,
}

/// The captured inputs needed to turn one recipe model result into the
/// ordinary pending-proposal surface. Keeping them together also makes the
/// source/range/identity bundle explicit at the GTK boundary.
struct RecipeProposalContext {
    step_id: String,
    proposal: ai::EditProposal,
    snapshot: RecipeRequestSnapshot,
    instruction: String,
}

/// A variant round keeps its source snapshot and parent identity with the
/// result. The branch book is per tab, so a late answer cannot branch the
/// document that happens to be visible when it arrives.
struct VariantMsg {
    outcome: Result<Vec<variants::GeneratedVariant>, String>,
    generation: u64,
    target: TabTarget,
    instruction: String,
    model: String,
    mode: VariantMode,
    parent_id: Option<u64>,
    source_text: String,
    /// The complete document snapshot, distinct from a selection source.
    document_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TournamentRequestKind {
    Generate,
    Recombine,
}

/// A tournament AI result carries its source snapshot and stable tab target.
/// The snapshot is data for the panel only; it never writes the buffer.
struct TournamentMsg {
    kind: TournamentRequestKind,
    outcome: Result<Vec<VariantDraft>, String>,
    generation: u64,
    target: TabTarget,
    start: usize,
    end: usize,
    source: String,
    /// Full document snapshot used for the graph root; `source` may be a
    /// selection and must not be mistaken for the whole document.
    document_text: String,
    scope: history::Scope,
    /// The resolved model for this generation/recombination request.
    model: String,
}

#[derive(Clone)]
struct TournamentSession {
    /// Distinct tournaments in one tab must not share r1v1/r2v1 node ids.
    graph_session: String,
    target: TabTarget,
    start: usize,
    end: usize,
    source: String,
    document_text: String,
    scope: history::Scope,
    tournament: Tournament,
    scores: BTreeMap<String, Scores>,
    /// Model ids are retained per variant id, not read from the current
    /// global selector when the user later chooses a continuation.
    models: BTreeMap<String, String>,
}

/// The typing burst boundary for the snapshot stack: an edit
/// that comes this long after the previous one starts a new undo step —
/// typing folds in per burst, not per character.
const TYPING_BURST_MS: u128 = 750;

/// The per-tab snapshot stack ("undo at gate events"). Every
/// PROGRAMMATIC change (AI accept, plan apply, load-over) pushes the
/// exact pre-change text as a gate snapshot; manual typing joins the
/// stack at burst boundaries (GtkTextView has no native undo — measured:
/// the textarea's native undo has no GTK twin, so this stack IS
/// the undo for both, per tab). A fresh gate CLEARS the redo branch —
/// the text forked, the redo states of the old branch no longer apply.
#[derive(Default)]
struct SnapshotStack {
    undo: Vec<String>,
    redo: Vec<String>,
}

/// Bounded history — an editor, not a time machine.
const SNAPSHOT_CAP: usize = 200;

impl SnapshotStack {
    fn gate(&mut self, before: String) {
        self.redo.clear();
        self.undo.push(before);
        while self.undo.len() > SNAPSHOT_CAP {
            self.undo.remove(0);
        }
    }

    fn undo(&mut self, current: String) -> Option<String> {
        let prev = self.undo.pop()?;
        self.redo.push(current);
        Some(prev)
    }

    fn redo(&mut self, current: String) -> Option<String> {
        let next = self.redo.pop()?;
        self.undo.push(current);
        Some(next)
    }
}

/// A pending edit proposal: the proposal itself (the replacement + its
/// diff hunks) and THE RANGE IT WAS MADE FOR — captured at propose
/// time as gtk text-buffer offsets. Accept splices exactly this range
/// (the `proposalRange` contract: a later selection must not redirect
/// it); any document edit drops the proposal instead of splicing into
/// shifted text ("anchors never guess"). The instruction + model +
/// thread key (UX-07) let the resolved turn be recorded on the
/// document the proposal was made for, whatever happens to it.
#[derive(Clone)]
struct PendingProposal {
    id: String,
    proposal: ai::EditProposal,
    /// The exact request-time contract, including dynamic compression values.
    contract: Option<contracts::Contract>,
    /// Character-level review state for the captured source/replacement pair.
    /// It is session-local until the user resolves the proposal.
    review: diff_review::DiffReview,
    start: usize,
    end: usize,
    /// Raw buffer text at `start..end`, before context projection.
    original_source: String,
    /// Session-local recipe approval identity. It is not a second document
    /// or a persisted proposal; history keeps the proposal itself.
    recipe: Option<RecipeProposal>,
    instruction: String,
    model: String,
    thread_key: String,
    scope: history::Scope,
    /// Stable graph parents captured with the proposal. The document is not
    /// changed until Accept; a rejected proposal therefore creates no
    /// revision node.
    graph_parents: Vec<String>,
}

/// The search state (search & replace): the query, the case flag, the
/// non-overlapping matches of the CURRENT buffer (character offsets — the
/// gtk domain) and the current match's index. Window-level like the plan
/// surface (a tab switch drops it — it belonged to the document it was
/// computed against); the PROPOSAL is the exception (UX-F3): per tab,
/// it survives the switch.
#[derive(Default)]
struct SearchState {
    query: String,
    case_sensitive: bool,
    matches: Vec<(usize, usize)>,
    current: usize,
}

/// The search tag names — the TextBuffer tag layer the format tags
/// (the markdown highlighting step) will share. Per buffer: created with
/// the tab, styled from the theme's accent color on every refresh (the
/// dark/light switch re-paints without a restart).
const SEARCH_HIT_TAG: &str = "re-gestalt-search-hit";
const SEARCH_CURRENT_TAG: &str = "re-gestalt-search-current";

/// The alpha pair of the search layer: every match at the low alpha,
/// the CURRENT match at the higher one (theme accent, resolved through
/// the StyleContext — no painted constant; the fallback only fires when
/// the theme resolves no accent at all).
const SEARCH_HIT_ALPHA: f32 = 0.22;
const SEARCH_CURRENT_ALPHA: f32 = 0.5;

/// The search layer's tag priority — the format tags (NR-41) sit BELOW
/// it (the roadmap's tag-layer discipline: an active match always paints
/// over a format background, e.g. a hit inside inline code).
const SEARCH_TAG_PRIORITY: i32 = 10;

/// The case-insensitive fold of one char (UX-03; audit F09): full
/// case-folding semantics for the German surface — eszett -> "ss"
/// (Rust's `to_lowercase` does NOT do this: it returns eszett
/// unchanged, measured 2026-12-17), long-s -> "s", everything else via
/// `to_lowercase` (A-umlaut -> a-umlaut). Accents are NOT stripped —
/// "A" does not meet "a-umlaut" (the accent-sensitivity is correct:
/// folding lowercases, it does not diacritic-strip). Hand-rolled: no
/// new dependency (rule 2; full ICU folding is overkill for note-sized
/// documents).
fn push_folded(out: &mut Vec<char>, c: char) {
    match c {
        '\u{00df}' => {
            // eszett -> ss (full case folding: "Strasse"/"STRASSE" meet).
            out.push('s');
            out.push('s');
        }
        '\u{017f}' => out.push('s'), // long-s (old German texts) -> s
        c => out.extend(c.to_lowercase()),
    }
}

/// The case-insensitive fold of a string (UX-03) — the needle side; the
/// haystack side rides `push_folded` with the offset map (below).
fn fold_str(s: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(s.chars().count());
    for c in s.chars() {
        push_folded(&mut out, c);
    }
    out
}

/// All non-overlapping matches of `needle` in `text`, as
/// (start, end) CHARACTER offsets (the gtk text-buffer domain — never
/// bytes), scanning left to right so a match never overlaps the next.
/// An empty needle matches nothing (the contract: search needs a query).
///
/// The case-SENSITIVE path compares raw chars — the fold never runs
/// here. The case-INSENSITIVE path folds with full case-folding
/// semantics (UX-03): eszett -> ss EXPANDS, so the folded haystack is
/// longer than the original — the scanner runs on the folded forms and
/// maps each match back through the offset table (every folded char
/// records the original char index it came from), so the matches stay
/// in the character domain (the gtk contract).
fn find_matches(text: &str, needle: &str, case_sensitive: bool) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let hay: Vec<char> = text.chars().collect();
    let ndl: Vec<char> = needle.chars().collect();

    if case_sensitive {
        // The raw scan (unchanged): char-by-char equality, the offsets
        // are the original indices.
        if ndl.len() > hay.len() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        let mut i = 0;
        while i + ndl.len() <= hay.len() {
            let mut hit = true;
            for j in 0..ndl.len() {
                if hay[i + j] != ndl[j] {
                    hit = false;
                    break;
                }
            }
            if hit {
                matches.push((i, i + ndl.len()));
                i += ndl.len();
            } else {
                i += 1;
            }
        }
        return matches;
    }

    // The folded scan (UX-03). The haystack folds with the offset map;
    // the needle folds to chars. A match in folded space maps back
    // through the table: the start is the source index of the first
    // folded char, the end consumes the LAST folded char's source char
    // fully (every source char is exactly one char), so a match ending
    // mid-eszett-expansion still maps to the whole eszett.
    let mut hay_folded: Vec<(char, usize)> = Vec::with_capacity(hay.len());
    {
        let mut buf: Vec<char> = Vec::with_capacity(2);
        for (idx, &c) in hay.iter().enumerate() {
            buf.clear();
            push_folded(&mut buf, c);
            for &f in &buf {
                hay_folded.push((f, idx));
            }
        }
    }
    let ndl_folded = fold_str(needle);
    if ndl_folded.is_empty() || ndl_folded.len() > hay_folded.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut i = 0;
    while i + ndl_folded.len() <= hay_folded.len() {
        let mut hit = true;
        for j in 0..ndl_folded.len() {
            if hay_folded[i + j].0 != ndl_folded[j] {
                hit = false;
                break;
            }
        }
        if hit {
            let start = hay_folded[i].1;
            let end = hay_folded[i + ndl_folded.len() - 1].1 + 1;
            matches.push((start, end));
            // Advance past the matched folded chars AND past any folded
            // char still inside the matched original range: an eszett
            // expansion split across the match boundary must not
            // re-match (the non-overlap contract, in the char domain).
            i += ndl_folded.len();
            while i < hay_folded.len() && hay_folded[i].1 < end {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    matches
}

/// Replace every match of `needle` with `replacement`: the new text plus
/// the replacement count. Spliced ascending over the char domain (the
/// offsets stay valid because the matches never overlap).
fn replace_all(
    text: &str,
    needle: &str,
    replacement: &str,
    case_sensitive: bool,
) -> (String, usize) {
    let matches = find_matches(text, needle, case_sensitive);
    if matches.is_empty() {
        return (text.to_string(), 0);
    }
    let chars: Vec<char> = text.chars().collect();
    let repl: Vec<char> = replacement.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut prev = 0;
    for &(s, e) in &matches {
        out.extend_from_slice(&chars[prev..s]);
        out.extend_from_slice(&repl);
        prev = e;
    }
    out.extend_from_slice(&chars[prev..]);
    (out.into_iter().collect(), matches.len())
}

/// Splice `replacement` into the CHARACTER-offset range (the gtk domain —
/// byte indexing would split multibyte characters).
fn splice_at_chars(text: &str, start: usize, end: usize, replacement: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let repl: Vec<char> = replacement.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len() - (end - start) + repl.len());
    out.extend_from_slice(&chars[..start]);
    out.extend_from_slice(&repl);
    out.extend_from_slice(&chars[end..]);
    out.into_iter().collect()
}

/// The next/previous match index with wrap (F3 / Shift+F3); total 0 stays
/// 0 (nothing to navigate).
fn next_current(current: usize, total: usize, forward: bool) -> usize {
    if total == 0 {
        return 0;
    }
    if forward {
        (current + 1) % total
    } else {
        (current + total - 1) % total
    }
}

/// The first match starting at or after `pos` (the caret lands on the
/// next occurrence after a replace); None when the tail holds none.
fn first_match_at_or_after(matches: &[(usize, usize)], pos: usize) -> Option<usize> {
    matches.iter().position(|&(s, _)| s >= pos)
}

// ---------------------------------------------------------------------------
// Markdown source highlighting (NR-41) — the pure core
// ---------------------------------------------------------------------------

/// The format kinds the source view tags. pulldown-cmark is the TAGGER
/// (no HTML surface — DEC-0047 intact); the format tags and the search
/// hit tags (NR-40) share ONE tag registry per buffer, the hit layer
/// carrying the higher priority so an active match always paints over a
/// format background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MdKind {
    Heading,
    Bold,
    Italic,
    Code,
    CodeBlock,
    LinkText,
    LinkUrl,
    ListMarker,
    Strike,
}

/// Every kind, in tag-registry order (the iterate order of ensure_md_tags
/// and the remove pass — one list, no drift).
const MD_KINDS: [MdKind; 9] = [
    MdKind::Heading,
    MdKind::Bold,
    MdKind::Italic,
    MdKind::Code,
    MdKind::CodeBlock,
    MdKind::LinkText,
    MdKind::LinkUrl,
    MdKind::ListMarker,
    MdKind::Strike,
];

/// The format tag name of a kind — the shared registry's keys.
fn md_tag_name(kind: MdKind) -> &'static str {
    match kind {
        MdKind::Heading => "re-gestalt-md-heading",
        MdKind::Bold => "re-gestalt-md-bold",
        MdKind::Italic => "re-gestalt-md-italic",
        MdKind::Code => "re-gestalt-md-code",
        MdKind::CodeBlock => "re-gestalt-md-codeblock",
        MdKind::LinkText => "re-gestalt-md-linktext",
        MdKind::LinkUrl => "re-gestalt-md-linkurl",
        MdKind::ListMarker => "re-gestalt-md-listmarker",
        MdKind::Strike => "re-gestalt-md-strike",
    }
}

/// The list marker of the item starting at `item_start` (CHARACTER
/// offsets): the item's first line's marker — `-`/`*`/`+` followed by a
/// space for unordered lists, the digits plus `.`/`)` for ordered ones.
/// None when the line holds no marker (the scan is honest about what
/// markdown allows — a paragraph that merely starts with a dash is not
/// a list item, and the parser never routes it here).
fn list_marker_span(chars: &[char], item_start: usize) -> Option<(usize, usize)> {
    let mut i = item_start;
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    // Ordered: the digits, then the '.' or ')' and its space.
    if chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if chars.get(j).is_some_and(|c| *c == '.' || *c == ')')
            && chars.get(j + 1).is_some_and(|c| *c == ' ')
        {
            return Some((i, j + 1));
        }
        return None;
    }
    // Unordered: the single marker character.
    if let Some(&c) = chars.get(i)
        && matches!(c, '-' | '*' | '+')
        && chars.get(i + 1).is_some_and(|n| *n == ' ')
    {
        return Some((i, i + 1));
    }
    None
}

/// The markdown source parsed into tagged spans — (start, end) CHARACTER
/// offsets (the gtk text-buffer domain — never bytes; one walk converts
/// the parser's byte offsets) plus the kind. Non-empty ranges only, in
/// source order; nested constructs (bold inside italic) yield nested
/// spans and the paint layer applies both.
fn markdown_spans(text: &str) -> Vec<(usize, usize, MdKind)> {
    use pulldown_cmark::{Event, Tag};

    // The parser reports BYTE offsets; the buffer domain is CHARACTERS.
    // One walk builds the byte→char table (note-sized documents — the
    // editor card, not a file viewer).
    let mut byte_to_char = vec![0usize; text.len() + 1];
    for (char_idx, (byte, ch)) in text.char_indices().enumerate() {
        let end = byte + ch.len_utf8();
        byte_to_char[byte..end].fill(char_idx);
    }
    let to_char = |b: usize| byte_to_char[b.min(text.len())];

    let chars: Vec<char> = text.chars().collect();
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS;
    let mut spans = Vec::new();
    for (event, range) in pulldown_cmark::Parser::new_ext(text, options).into_offset_iter() {
        let (s, e) = (to_char(range.start), to_char(range.end));
        match &event {
            Event::Start(Tag::Heading { .. }) => {
                // The heading range covers the whole line INCLUDING the
                // trailing newline; the tag stops before it (a scale tag
                // over a newline would stretch the line gap).
                let e = if e > 0 && chars[e - 1] == '\n' {
                    e - 1
                } else {
                    e
                };
                if e > s {
                    spans.push((s, e, MdKind::Heading));
                }
            }
            Event::Start(Tag::Strong) => spans.push((s, e, MdKind::Bold)),
            Event::Start(Tag::Emphasis) => spans.push((s, e, MdKind::Italic)),
            Event::Start(Tag::Strikethrough) => spans.push((s, e, MdKind::Strike)),
            Event::Start(Tag::CodeBlock(_)) => spans.push((s, e, MdKind::CodeBlock)),
            Event::Code(_) => spans.push((s, e, MdKind::Code)),
            Event::Start(Tag::Link { .. }) => {
                // The link TEXT is the bracketed run — a bracket-aware
                // scan (a '(' or ']' inside the text must not shift it);
                // the URL is the parenthesised tail when one follows the
                // closing bracket (reference-style links carry none).
                let mut depth = 1i32;
                let mut i = s + 1;
                while depth > 0 && i < chars.len() {
                    match chars[i] {
                        '[' => depth += 1,
                        ']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                // i sits just past the closing ']'; text_end IS that
                // ']' position (the exclusive end of the text span).
                let text_end = i - 1;
                if text_end > s + 1 && chars.get(text_end) == Some(&']') {
                    spans.push((s + 1, text_end, MdKind::LinkText));
                }
                if chars.get(text_end + 1) == Some(&'(') {
                    let url_s = text_end + 2;
                    let url_e = if e > 0 && chars[e - 1] == ')' {
                        e - 1
                    } else {
                        e
                    };
                    if url_e > url_s {
                        spans.push((url_s, url_e, MdKind::LinkUrl));
                    }
                }
            }
            Event::Start(Tag::Item) => {
                if let Some((ms, me)) = list_marker_span(&chars, s) {
                    spans.push((ms, me, MdKind::ListMarker));
                }
            }
            _ => {}
        }
    }
    spans.retain(|(s, e, _)| e > s);
    spans
}

// ---------------------------------------------------------------------------
// Recent files + drag & drop (NR-42) — the pure core
// ---------------------------------------------------------------------------

/// The recent-files cap (GNOME convention: ten entries).
const RECENT_CAP: usize = 10;

// NOTE (measured, GTK 4.24 source — gdk/gdkcontentdeserializer.c):
// `text/uri-list` carries two registered deserializers — G_TYPE_FILE
// (keeps only the FIRST URI) and GDK_TYPE_FILE_LIST (every URI, via
// glib's canonical `g_uri_list_extract_uris`). The drop target below
// uses the file list, so the editor never hand-parses URIs; a non-file
// drag never enters at all (the enter stage filters on the target
// type).

/// The recent-list bookkeeping: `path` moves to the front (an existing
/// entry is removed first — the list never carries a duplicate) and the
/// list caps at `cap` (the oldest tail falls off). A pure list transform
/// — the store write is the caller's.
fn recent_add(recent: &[String], path: &str, cap: usize) -> Vec<String> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::with_capacity(cap.min(recent.len() + 1));
    out.push(path.to_string());
    for entry in recent {
        if entry != path && out.len() < cap {
            out.push(entry.clone());
        }
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// The three document presentations. Inline and Source share the very same
/// TextBuffer; Rendered is the existing static preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorView {
    Source,
    Rendered,
    Inline,
}

impl EditorView {
    fn next(self) -> Self {
        match self {
            Self::Source => Self::Rendered,
            Self::Rendered => Self::Inline,
            Self::Inline => Self::Source,
        }
    }
}

/// The live document behind the editor window — a TAB HOST:
/// each open document is a `Tab` (its own buffer + save state) in a
/// GtkNotebook inside the source page — one window, many documents.
pub struct EditorDoc {
    window: adw::ApplicationWindow,
    toast: adw::ToastOverlay,
    /// Source ↔ Rendered: the two surfaces swap without ever
    /// touching the buffer (the toggle only switches the surface).
    stack: gtk::Stack,
    rendered: gtk::Box,
    view_mode: Rc<Cell<EditorView>>,
    /// The document tabs: the notebook page order is the `tabs`
    /// order (add/remove always touch both).
    notebook: gtk::Notebook,
    tabs: Rc<RefCell<Vec<Rc<Tab>>>>,
    /// The Undo/Redo pair: sensitivity follows the CURRENT tab's
    /// snapshot stack.
    undo_button: gtk::Button,
    redo_button: gtk::Button,
    // --- The AI panel (UX-05; audit F02): a right column beside the
    // document that does not squeeze it; it collapses when AI use is
    // not happening ---
    /// The split view: the document keeps its height, the AI surfaces
    /// live in its sidebar.
    split: adw::OverlaySplitView,
    /// The panel header's scope chip: what the next turn acts on.
    chip: gtk::Label,
    /// The header's panel toggle: flips the split view's sidebar.
    panel_toggle: gtk::ToggleButton,
    /// AW-11: the exact pre-request JSON view and its read-only surface.
    inspector_toggle: gtk::ToggleButton,
    inspector_panel: gtk::Box,
    inspector_empty: gtk::Label,
    inspector_scroller: gtk::ScrolledWindow,
    inspector_text: gtk::TextView,
    inspector_status: gtk::Label,
    inspector_actions: gtk::Box,
    inspector_send: gtk::Button,
    inspector_cancel: gtk::Button,
    inspector_note: gtk::Label,
    /// The editor-owned snapshot sink. Each round receives a clone; no
    /// process-global request registry is involved.
    request_tx: std::sync::mpsc::Sender<ai::RequestSnapshot>,
    // --- Instruct → diff → accept/reject ---
    instruct_bar: gtk::Box,
    /// The selection-only intent menu. Its visibility and sensitivity are
    /// refreshed with the current tab's selection and edit/question mode.
    intent_button: gtk::MenuButton,
    instruct_entry: gtk::Entry,
    instruct_status: gtk::Label,
    /// The LIVE suggestion view — the model's streamed text while
    /// it writes (both edit and plan rounds paint their own preview).
    instruct_preview: PreviewView,
    plan_preview: PreviewView,
    propose_button: gtk::Button,
    diff_panel: gtk::Box,
    diff_rows: gtk::Box,
    diff_apply_approved: gtk::Button,
    diff_review_status: gtk::Label,
    /// True while accept splices the buffer — the buffer's changed handler
    /// must not drop the very proposal being applied (or mark it stale).
    applying: Rc<Cell<bool>>,
    /// One request in flight (the `proposing` guard: no re-entry
    /// while the AI round-trip runs).
    inflight: Rc<Cell<bool>>,
    /// Identity of the round owning `inflight`; stale results cannot clear it.
    instruct_round: Rc<Cell<Option<RequestRound>>>,
    /// The thinking controls' state (AW-04): the rounds read it when
    /// they build their `PromptSelections`.
    thinking: Rc<RefCell<ThinkingUiState>>,
    /// The five bipolar rhetorical dimensions (AW-B08). Session state:
    /// each round reads a copy when it builds its `PromptSelections`.
    rhetorical: Rc<RefCell<crate::rhetoric::RhetoricalControls>>,
    /// AW-B10 radar state. Only `approved_target` reaches subsequent request
    /// selections; the visible target remains a separate preview.
    tone_preview_state: Rc<RefCell<crate::tone::TonePreviewState>>,
    tone_preview_ui: Rc<RefCell<Option<TonePreviewUi>>>,
    styleguide_state: Rc<RefCell<crate::styleguide::StyleguideState>>,
    styleguide_ui: Rc<RefCell<Option<StyleguidePreviewUi>>>,
    tone_detect: gtk::Button,
    styleguide_suggest: gtk::Button,
    /// The sampling preset index (AW-05): index into
    /// `sampling::SAMPLING_PRESETS` (0 = `Default` = no overrides).
    /// The rounds read it with the thinking state at send time.
    sampling: Rc<Cell<usize>>,
    /// The presentation preset index (AW-06): index into
    /// `presentation::PRESENTATION_PRESETS` (0 = `None` = no preset).
    /// The rounds read it with the thinking state at send time.
    presentation: Rc<Cell<usize>>,
    /// The textart profile index (AW-07): 0 = "None" = no instruction;
    /// 1.. map onto the store's sorted textart list. The rounds read it
    /// at send time (`profiles::round_style`).
    textart: Rc<Cell<usize>>,
    /// The tone profile index (AW-07): 0 = "None" = no instruction;
    /// 1.. map onto the store's sorted tone list. The Style button's
    /// label carries the ACTIVE target (1–2 words, handoff §2A).
    tone: Rc<Cell<usize>>,
    /// The transformation contract index (AW-08): 0 = None; 1 = the
    /// shorten contract. Later intent actions use the same contract list.
    contract: Rc<Cell<usize>>,
    /// The semantic change budget index (AW-09): 0 = Minimal, 1 = Moderate,
    /// 2 = Radical. It is applied only when a contract is selected.
    budget: Rc<Cell<usize>>,
    /// AW-B10 compression remaining percent. `None` means the selected
    /// contract is used; 100 is the explicit no-compression position.
    compression: Rc<Cell<Option<u8>>>,
    // --- Plan mode: whole-document edits with anchored
    // resolution; the checklist re-resolves after every apply, stale
    // anchors stay unclear. ---
    plan_mode: Rc<Cell<bool>>,
    /// The header Plan toggle: a field so the keyboard can flip
    /// it — `set_active` runs the same toggled handler the click does.
    plan_toggle: gtk::ToggleButton,
    plan_bar: gtk::Box,
    plan_input: gtk::Entry,
    plan_run: gtk::Button,
    plan_status: gtk::Label,
    plan_panel: gtk::Box,
    plan_items: gtk::Box,
    /// Apply buttons that are sensitive when no AI flow is active. Keeping
    /// these handles lets a recipe busy-state change disable existing rows
    /// without rebuilding the checklist.
    plan_apply_buttons: Rc<RefCell<Vec<gtk::Button>>>,
    plan_apply_all: gtk::Button,
    plan_edits: Rc<RefCell<Vec<ai::ResolvedEdit>>>,
    plan_busy: Rc<Cell<bool>>,
    /// Identity of the round owning `plan_busy`.
    plan_round: Rc<Cell<Option<RequestRound>>>,
    // --- Variant Tournament (AW-B05): a window-level panel whose session
    // belongs to the tab and source range captured when generation started.
    tournament_toggle: gtk::ToggleButton,
    tournament_ui: TournamentUi,
    tournament_state: Rc<RefCell<Option<TournamentSession>>>,
    tournament_busy: Rc<Cell<bool>>,
    tournament_round: Rc<Cell<Option<RequestRound>>>,
    // --- The AI thread (UX-07, DEC-0057): one thread per document,
    // keyed by its history key. The cache is the in-session copy (no
    // re-read per round); the disk file is the durable record. ---
    threads: RefCell<HashMap<String, history::Thread>>,
    // --- The thread UI (UX-08): the conversation lives in the panel.
    /// The question override (the "?" toggle): the next turn is a
    /// Question turn (read-only chat) whatever the selection says —
    /// the scope router's override leg (DEC-0057 §4.2).
    question_toggle: gtk::ToggleButton,
    /// AW-B02 context marks. The tags live on each tab's TextBuffer; this
    /// shared panel only operates on the CURRENT tab.
    context_ui: ContextUi,
    /// AW-B03 read-only critique. Role and report state belong to the current
    /// tab; the round itself uses the shared single-round `inflight` guard.
    critique_ui: CritiqueUi,
    critique_role: Rc<Cell<usize>>,
    /// AW-B09: one active recipe run per editor window. A new run may replace
    /// only a finished/stopped run; a running or approval-pending run must be
    /// resolved first. The recipe library is durable, the run is session-local.
    recipe_ui: RecipeUi,
    recipe_library: Rc<RefCell<recipes::RecipeLibrary>>,
    recipe_library_ready: Rc<Cell<bool>>,
    recipe_session: Rc<RefCell<Option<RecipeSession>>>,
    recipe_tx: std::sync::mpsc::Sender<RecipeMsg>,
    /// The thread section: the title row (+ Clear history), the turn
    /// list, and the re-show area.
    thread_section: gtk::Box,
    /// The turn rows (oldest first; the list repaints on every record).
    thread_list: gtk::Box,
    /// The empty state: a thread with no turns yet.
    thread_empty: gtk::Label,
    /// The Clear history button (the confirm dialog guards it).
    thread_clear: gtk::Button,
    /// The re-show area: a click on a turn fills it (viewing only —
    /// no accept/reject ever rides a recorded turn).
    thread_detail: gtk::Box,
    /// The answer re-show text (selectable — the user copies it; it is
    /// never applied to the document, DEC-0057 §7).
    thread_answer_text: gtk::TextView,
    /// AW-B01: the Variants panel owns its widgets; each tab owns the actual
    /// branch book below, so switching documents cannot mix branch histories.
    variant_ui: VariantUi,
    /// AW-B11: read-only rationale inspection and explicit revision/rollback
    /// actions for the current document's persisted revision nodes.
    rationale_ui: RationaleUi,
    // --- Search & replace (window-level like the AI surfaces: a tab
    // switch drops the state, the tags live per buffer) ---
    search_bar: gtk::Box,
    search_entry: gtk::Entry,
    replace_entry: gtk::Entry,
    replace_button: gtk::Button,
    replace_all_button: gtk::Button,
    case_toggle: gtk::ToggleButton,
    search_counter: gtk::Label,
    search_state: Rc<RefCell<SearchState>>,
    // --- Markdown highlighting (NR-41): the re-tag debounces through
    // one timer per typing burst (tags live per buffer, the timer
    // retags the tab whose buffer changed) ---
    retag_scheduled: Rc<Cell<bool>>,
    // --- Crash-recovery autosave (NR-43): one write per typing burst;
    // the session-unique tab sequence keys untitled snapshots and routes
    // in-flight round results; the recovery offer runs once per window ---
    tab_seq: Cell<u64>,
    autosave_scheduled: Rc<Cell<bool>>,
    recovery_offered: Rc<Cell<bool>>,
}

/// One open document: the per-tab surface and save state. The
/// dirty marker and the save-target memory are PER TAB — switching tabs
/// never loses them, closing a tab runs its own discard guard.
struct Tab {
    buffer: gtk::TextBuffer,
    /// The tab's text surface (the scroll target for search matches —
    /// the buffer alone cannot scroll).
    view: gtk::TextView,
    /// The notebook page child (the look-up key for the tab index).
    page: gtk::ScrolledWindow,
    title_label: gtk::Label,
    placeholder: gtk::Label,
    path: RefCell<Option<String>>,
    dirty: Cell<bool>,
    /// This document's undo/redo history (gate snapshots +
    /// typing bursts) and when the typing burst last fired.
    snapshots: RefCell<SnapshotStack>,
    last_edit: RefCell<std::time::Instant>,
    /// The pending proposal (UX-F3): the proposal object belongs to
    /// the tab it was made for — a tab switch no longer abandons it;
    /// the incoming tab's proposal re-shows (the thread already
    /// survived the switch — UX-07/08 — this is the object itself).
    proposal: Rc<RefCell<Option<PendingProposal>>>,
    /// Session-unique id for in-flight result routing and, for untitled
    /// tabs, the recovery key (a path tab's key comes from its path).
    id: u64,
    /// A per-open-session identity prevents variant ids restarting at one
    /// from colliding with persisted graph nodes from an earlier session.
    graph_session: String,
    /// True when the buffer has changed since the last recorded graph
    /// revision. Content equality alone is not enough: an undo can restore
    /// the same text after an unrecorded edit, so rollback must remain closed.
    graph_stale: Cell<bool>,
    /// The latest prepared request body for this tab (AW-11). Keeping the
    /// snapshot here makes tab switches render this document's request,
    /// never the outgoing document's request.
    request_snapshot: Rc<RefCell<Option<ai::RequestSnapshot>>>,
    /// Incremented for every new round. Delayed fallback snapshots from an
    /// older round can never replace this tab's current preview.
    request_generation: Cell<u64>,
    /// The decision channel and confirmation state for the current round.
    pending_request: RefCell<Option<PendingRequest>>,
    request_cancelled: Cell<bool>,
    /// Immutable variant nodes and semantic stash for this document. These are
    /// session branch history, not a second document buffer and not a proposal.
    variant_book: RefCell<variants::VariantBook>,
    selected_variant: Cell<Option<u64>>,
    /// Unsaved text in the shared variant editor, keyed by its variant. It is
    /// restored when returning to this tab instead of being lost on a switch.
    variant_draft: RefCell<Option<(u64, String)>>,
    /// AW-B03 report state is per document. Findings use absolute character
    /// offsets in this tab's buffer and are invalidated by any buffer edit.
    critique_findings: RefCell<Vec<critique::Finding>>,
    critique_answer: RefCell<String>,
    critique_scan_done: Cell<bool>,
    critique_request: RefCell<Option<critique::CritiqueRequestSnapshot>>,
}

/// The UI half of one inspector round. The AI task owns the matching
/// receiver; this sender is retained here so Send/Cancel can decide the
/// exact prepared attempt, including a later fallback attempt.
struct PendingRequest {
    generation: u64,
    sequence: u64,
    confirmed: bool,
    decision: tokio::sync::mpsc::Sender<ai::RequestDecision>,
    cancellation: ai::RequestCancellation,
}

/// Widgets for AW-B01. The branch book lives on `Tab`; this struct only owns
/// the shared panel and remembers which variant is currently in its editable
/// text view. That distinction prevents a list repaint from overwriting an
/// unsaved manual edit.
struct VariantUi {
    toggle: gtk::ToggleButton,
    section: gtk::Box,
    notes: gtk::Entry,
    dialectical: gtk::ToggleButton,
    generate: gtk::Button,
    branch: gtk::Button,
    list: gtk::Box,
    editor: gtk::TextView,
    editor_scroll: gtk::ScrolledWindow,
    save_edit: gtk::Button,
    copy: gtk::Button,
    discard: gtk::Button,
    stash_fragment: gtk::Button,
    stash_list: gtk::Box,
    status: gtk::Label,
    editor_variant: Cell<Option<(u64, u64)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RationaleSelection {
    tab_id: u64,
    document_key: String,
    node_id: String,
}

struct RationaleUi {
    toggle: gtk::ToggleButton,
    section: gtk::Box,
    list: gtk::Box,
    empty: gtk::Label,
    detail: gtk::Box,
    controls: gtk::Box,
    context: gtk::Entry,
    rollback_reason: gtk::Entry,
    revise: gtk::Button,
    rollback: gtk::Button,
    status: gtk::Label,
    /// A row belongs to both a stable tab id and its document identity.
    /// A replacement load can keep the tab id while changing the graph key.
    selected: Rc<RefCell<Option<RationaleSelection>>>,
}

impl RationaleUi {
    fn new() -> Self {
        Self {
            toggle: gtk::ToggleButton::new(),
            section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            list: gtk::Box::new(gtk::Orientation::Vertical, 2),
            empty: gtk::Label::new(None),
            detail: gtk::Box::new(gtk::Orientation::Vertical, 6),
            controls: gtk::Box::new(gtk::Orientation::Vertical, 6),
            context: gtk::Entry::new(),
            rollback_reason: gtk::Entry::new(),
            revise: gtk::Button::new(),
            rollback: gtk::Button::new(),
            status: gtk::Label::new(None),
            selected: Rc::new(RefCell::new(None)),
        }
    }
}

impl VariantUi {
    fn new() -> Self {
        let editor = gtk::TextView::new();
        editor.set_editable(true);
        editor.set_wrap_mode(gtk::WrapMode::WordChar);
        editor.set_left_margin(8);
        editor.set_right_margin(8);
        editor.set_top_margin(6);
        editor.set_bottom_margin(6);
        let editor_scroll = gtk::ScrolledWindow::new();
        editor_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        editor_scroll.set_min_content_height(100);
        editor_scroll.set_max_content_height(240);
        editor_scroll.set_child(Some(&editor));
        Self {
            toggle: gtk::ToggleButton::new(),
            section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            notes: gtk::Entry::new(),
            dialectical: gtk::ToggleButton::new(),
            generate: gtk::Button::new(),
            branch: gtk::Button::new(),
            list: gtk::Box::new(gtk::Orientation::Vertical, 2),
            editor,
            editor_scroll,
            save_edit: gtk::Button::new(),
            copy: gtk::Button::new(),
            discard: gtk::Button::new(),
            stash_fragment: gtk::Button::new(),
            stash_list: gtk::Box::new(gtk::Orientation::Vertical, 4),
            status: gtk::Label::new(None),
            editor_variant: Cell::new(None),
        }
    }
}

/// The CURRENT tab (the notebook's page, the shared bars operate on it).
fn current_tab(doc: &EditorDoc) -> Option<Rc<Tab>> {
    let num = doc.notebook.current_page()? as usize;
    doc.tabs.borrow().get(num).cloned()
}

/// Resolve a notebook `switch-page` signal by PAGE IDENTITY, not by the
/// signal's index. During `remove_page`, the old `doc.tabs` vector can still
/// contain the closed tab while the notebook already names the incoming page.
fn tab_for_page(doc: &EditorDoc, page: &gtk::Widget) -> Option<Rc<Tab>> {
    doc.tabs
        .borrow()
        .iter()
        .find(|tab| tab.page == *page)
        .cloned()
}

/// Find an item by its stable id, not by its reusable vector position.
/// Keeping this pure lets the close/index-shift regression test exercise
/// the same lookup rule without constructing GTK widgets.
fn position_by_id<T>(items: &[T], id: u64, id_of: impl Fn(&T) -> u64) -> Option<usize> {
    items.iter().position(|item| id_of(item) == id)
}

/// Resolve an in-flight round's source tab by its session-unique id.
fn tab_by_id(doc: &EditorDoc, id: u64) -> Option<Rc<Tab>> {
    let tabs = doc.tabs.borrow();
    let index = position_by_id(tabs.as_slice(), id, |tab| tab.id)?;
    tabs.get(index).cloned()
}

/// A result may land only while its original tab is still current. A
/// different id at the same notebook index is a different document.
fn target_matches_current_id(target_id: u64, current_id: Option<u64>) -> bool {
    current_id == Some(target_id)
}

fn tab_target_is_current(doc: &EditorDoc, target: &TabTarget) -> bool {
    target_matches_current_id(target.id, current_tab(doc).map(|tab| tab.id))
}

/// Resolve the source tab only when it both exists and is current. The
/// caller uses `None` to record an unlanded result, never to land it on a
/// different tab.
fn current_target_tab(doc: &EditorDoc, target: &TabTarget) -> Option<Rc<Tab>> {
    if !tab_target_is_current(doc, target) {
        return None;
    }
    tab_by_id(doc, target.id)
}

fn set_inspector_status(doc: &EditorDoc, msgid: Option<&str>) {
    if let Some(msgid) = msgid {
        i18n::label(&doc.inspector_status, msgid);
        doc.inspector_status.set_visible(true);
    } else {
        doc.inspector_status.set_visible(false);
    }
}

/// Paint the inspector from an explicitly resolved tab. The text is the
/// exact serialized body, not a gettext msgid and not a pretty-printed
/// reconstruction; it therefore survives a live language switch unchanged.
fn render_inspector_for_tab(doc: &EditorDoc, tab: Option<&Tab>) {
    let visible = doc.inspector_toggle.is_active();
    doc.inspector_panel.set_visible(visible);
    if !visible {
        return;
    }
    let snapshot = tab.and_then(|tab| tab.request_snapshot.borrow().clone());
    let pending = tab.and_then(|tab| {
        let pending = tab.pending_request.borrow();
        pending
            .as_ref()
            .map(|pending| (pending.generation, pending.sequence, pending.confirmed))
    });
    let cancelled = tab.is_some_and(|tab| tab.request_cancelled.get());
    let pending_attempt = snapshot.as_ref().is_some_and(|snapshot| {
        pending.is_some_and(|(generation, sequence, _)| {
            generation == snapshot.generation && sequence == snapshot.sequence
        })
    });
    let awaiting = snapshot.as_ref().is_some_and(|snapshot| {
        pending.is_some_and(|(generation, sequence, confirmed)| {
            !confirmed && generation == snapshot.generation && sequence == snapshot.sequence
        })
    });
    match snapshot {
        Some(snapshot) => {
            doc.inspector_empty.set_visible(false);
            doc.inspector_scroller.set_visible(true);
            doc.inspector_text.set_visible(true);
            doc.inspector_text.buffer().set_text(snapshot.as_str());
            // Send is a one-shot choice; Cancel stays available while the
            // confirmed attempt or its fallback is still in flight.
            doc.inspector_actions.set_visible(pending_attempt);
            doc.inspector_send.set_visible(awaiting);
            doc.inspector_cancel.set_visible(pending_attempt);
            set_inspector_status(
                doc,
                if awaiting {
                    Some(i18n::msgid("Review the exact request before sending."))
                } else if pending.is_some() {
                    Some(i18n::msgid("Request sent. Waiting for the provider…"))
                } else {
                    None
                },
            );
        }
        None => {
            doc.inspector_empty.set_visible(!cancelled);
            doc.inspector_scroller.set_visible(false);
            doc.inspector_text.set_visible(false);
            doc.inspector_text.buffer().set_text("");
            doc.inspector_actions.set_visible(false);
            set_inspector_status(
                doc,
                cancelled.then_some(i18n::msgid("Request cancelled before sending.")),
            );
        }
    }
}

fn render_current_inspector(doc: &EditorDoc) {
    let tab = current_tab(doc);
    render_inspector_for_tab(doc, tab.as_deref());
}

/// A snapshot is eligible only for the same stable tab and round generation,
/// and only when its per-round attempt sequence advances. This pure guard is
/// also the delayed-fallback regression test's contract.
fn snapshot_is_current(
    snapshot: &ai::RequestSnapshot,
    tab_id: u64,
    generation: u64,
    previous_sequence: u64,
) -> bool {
    snapshot.tab_id == Some(tab_id)
        && snapshot.generation == generation
        && snapshot.sequence > previous_sequence
}

/// Route an asynchronous snapshot to its stable source tab and current
/// round. Assistant snapshots (`tab_id = None`), closed tabs, cancelled
/// rounds and delayed fallback snapshots from an older generation are ignored.
fn record_request_snapshot(doc: &EditorDoc, snapshot: ai::RequestSnapshot) {
    let Some(tab_id) = snapshot.tab_id else {
        return;
    };
    let Some(tab) = tab_by_id(doc, tab_id) else {
        return;
    };
    if tab.request_generation.get() != snapshot.generation {
        return;
    }
    let mut pending = tab.pending_request.borrow_mut();
    let Some(current) = pending.as_mut() else {
        return;
    };
    if !snapshot_is_current(&snapshot, tab_id, current.generation, current.sequence) {
        return;
    }
    current.sequence = snapshot.sequence;
    // A fallback is a new attempt and requires a new explicit decision.
    current.confirmed = false;
    drop(pending);
    *tab.request_snapshot.borrow_mut() = Some(snapshot);
    if current_tab(doc).is_some_and(|current| current.id == tab_id) {
        render_inspector_for_tab(doc, Some(&tab));
    }
}

/// Cancel the unconfirmed transport attempt belonging to a tab. The decision
/// is queued even if the AI task is between attempts, so a later fallback
/// cannot wait forever for a UI that no longer exists.
fn cancel_pending_request(doc: &EditorDoc, tab: &Tab) {
    let pending = tab.pending_request.borrow_mut().take();
    if let Some(pending) = pending {
        // Cancellation is terminal even if a Confirm is already queued in
        // the decision channel. The transport checks this handle again just
        // before reqwest starts the POST.
        pending.cancellation.cancel();
        let _ = pending.decision.try_send(ai::RequestDecision::Cancel);
    }
    tab.request_snapshot.borrow_mut().take();
    tab.request_cancelled.set(true);
    render_inspector_for_tab(doc, Some(tab));
}

/// Start a new round and return its optional inspector. Starting a round
/// always invalidates the previous round, even when the inspector is off.
fn begin_request_round(doc: &EditorDoc, tab: &Tab) -> Option<ai::RequestInspector> {
    cancel_pending_request(doc, tab);
    let generation = tab.request_generation.get().wrapping_add(1);
    tab.request_generation.set(generation);
    tab.request_snapshot.borrow_mut().take();
    tab.request_cancelled.set(false);
    if !doc.inspector_toggle.is_active() {
        render_inspector_for_tab(doc, Some(tab));
        return None;
    }
    let (decision_tx, decision_rx) = tokio::sync::mpsc::channel(1);
    let inspector = ai::RequestInspector::new(generation, doc.request_tx.clone(), decision_rx);
    *tab.pending_request.borrow_mut() = Some(PendingRequest {
        generation,
        sequence: 0,
        confirmed: false,
        decision: decision_tx,
        cancellation: inspector.cancellation(),
    });
    render_inspector_for_tab(doc, Some(tab));
    Some(inspector)
}

fn request_decision_is_duplicate(confirmed: bool, decision: ai::RequestDecision) -> bool {
    confirmed && decision == ai::RequestDecision::Confirm
}

/// Apply the explicit Send/Cancel choice to the current prepared attempt.
fn decide_request(doc: &EditorDoc, tab: &Tab, decision: ai::RequestDecision) {
    let (sender, cancellation) = {
        let mut pending = tab.pending_request.borrow_mut();
        let Some(current) = pending.as_mut() else {
            return;
        };
        // A duplicate Confirm is harmless, but Cancel must remain terminal
        // even after Confirm was queued or the attempt has started. The
        // shared cancellation handle closes the pre-transport race.
        if request_decision_is_duplicate(current.confirmed, decision) {
            return;
        }
        if decision == ai::RequestDecision::Confirm {
            current.confirmed = true;
        }
        (current.decision.clone(), current.cancellation.clone())
    };
    if decision == ai::RequestDecision::Cancel {
        cancellation.cancel();
        tab.pending_request.borrow_mut().take();
        tab.request_snapshot.borrow_mut().take();
        tab.request_cancelled.set(true);
    }
    let _ = sender.try_send(decision);
    render_inspector_for_tab(doc, Some(tab));
}

/// Whether a result owns the busy flag's active round. Both the stable tab
/// identity and the generation must match; a closed tab can still finish its
/// own busy flag, but its result cannot land on another document.
fn request_round_matches(
    current: Option<RequestRound>,
    target: &TabTarget,
    generation: u64,
) -> bool {
    current == Some(RequestRound::new(target, generation))
}

/// Consume an active round exactly once. A stale result leaves the newer
/// round (and therefore its busy flag) untouched.
fn take_active_request_round(
    current: &Cell<Option<RequestRound>>,
    target: &TabTarget,
    generation: u64,
) -> bool {
    if !request_round_matches(current.get(), target, generation) {
        return false;
    }
    current.set(None);
    true
}

/// The result routing shared by the instruct, chat and plan handlers.
/// Finishing the active round is independent of painting the current tab:
/// a background tab's result finishes its own busy flag but cannot land in
/// the incoming tab's UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequestResultRoute {
    complete_round: bool,
    land_on_current_tab: bool,
}

fn route_request_result(
    active_round: &Cell<Option<RequestRound>>,
    target: &TabTarget,
    generation: u64,
    current_tab_id: Option<u64>,
) -> RequestResultRoute {
    let complete_round = take_active_request_round(active_round, target, generation);
    RequestResultRoute {
        complete_round,
        land_on_current_tab: complete_round && target_matches_current_id(target.id, current_tab_id),
    }
}

/// Complete only the pending round named by the result message. A late
/// result from an older generation must not clear a newer inspector round.
fn finish_request_round(doc: &EditorDoc, target: &TabTarget, generation: u64) {
    let Some(tab) = tab_by_id(doc, target.id) else {
        return;
    };
    let finished = {
        let mut pending = tab.pending_request.borrow_mut();
        if pending
            .as_ref()
            .is_some_and(|pending| pending.generation == generation)
        {
            pending.take();
            true
        } else {
            false
        }
    };
    if finished && current_tab(doc).is_some_and(|current| current.id == tab.id) {
        render_inspector_for_tab(doc, Some(&tab));
    }
}

/// The CURRENT tab's pending proposal (UX-F3): the diff panel, the
/// shortcuts and the panel signal all read the CURRENT tab's slot — a
/// background tab's proposal rides its tab, unseen but NOT dropped.
fn current_proposal(doc: &EditorDoc) -> Option<PendingProposal> {
    current_tab(doc).and_then(|t| t.proposal.borrow().clone())
}

/// Re-render the diff panel from the CURRENT tab's state (UX-F3): its
/// proposal re-shows (diff + the Accept/Reject pair), or the panel
/// hides. Called wherever the current tab changes or its proposal
/// changes — the panel never shows a stale tab's proposal, and the UX-05
/// signal follows the state (a proposal behind a collapsed panel
/// signals).
fn render_current_proposal(doc: &Rc<EditorDoc>) {
    match current_proposal(doc) {
        Some(pending) => {
            render_diff(doc, &pending);
            doc.diff_panel.set_visible(true);
        }
        None => doc.diff_panel.set_visible(false),
    }
    refresh_panel_signal(doc);
}

/// Any unsaved text anywhere (the window-close guard sees all tabs).
fn any_dirty(doc: &EditorDoc) -> bool {
    doc.tabs.borrow().iter().any(|t| t.dirty.get())
}

/// The tab strip label: the file name + the dirty marker (never the
/// directory — same rule as the window title). Pure + unit-tested.
#[cfg(test)] // the shipped path is `apply_tab_label` (registry + template)
fn tab_label_text(path: Option<&str>, dirty: bool) -> String {
    let name = match path {
        Some(p) => p
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(p)
            .to_string(),
        None => i18n::tr("Untitled"),
    };
    if dirty {
        i18n::t_fmt("{name} \u{2022}", &[("name", name.as_str())])
    } else {
        name
    }
}

/// The tab label as a msgid template + data arguments: the
/// "Untitled" word is a msgid, the file name is data — the live locale
/// switch re-renders one without touching the other.
fn apply_tab_label(label: &gtk::Label, path: Option<&str>, dirty: bool) {
    match (path, dirty) {
        (None, true) => i18n::label(label, "Untitled \u{2022}"),
        (None, false) => i18n::label(label, "Untitled"),
        (Some(p), true) => i18n::label_fmt(
            label,
            "{name} \u{2022}",
            vec![("name".to_string(), file_name(p))],
        ),
        (Some(p), false) => i18n::label(label, &file_name(p)),
    }
}

fn file_name(p: &str) -> String {
    p.rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(p)
        .to_string()
}

/// Sync the window title from the CURRENT tab (the title follows
/// the selected document).
fn update_title(doc: &EditorDoc) {
    match current_tab(doc) {
        Some(tab) => apply_editor_title(doc, tab.path.borrow().as_deref(), tab.dirty.get()),
        None => apply_editor_title(doc, None, false),
    }
}

/// Where an opened file lands (pure + unit-tested): a tab that
/// already shows the file is SWITCHED TO (one tab per file); else the
/// current blank tab (untitled, empty, clean) loads it IN PLACE (no tab
/// spam from the first Open); else a NEW tab opens it.
enum OpenTarget {
    Switch(usize),
    InPlace,
    New,
}

fn open_target(paths: &[Option<String>], path: &str, current_blank: bool) -> OpenTarget {
    if let Some(i) = paths.iter().position(|p| p.as_deref() == Some(path)) {
        return OpenTarget::Switch(i);
    }
    if current_blank {
        OpenTarget::InPlace
    } else {
        OpenTarget::New
    }
}

/// Save-As must not give two open tabs the same persistent graph identity,
/// even when the destination tab has not created a graph yet. The source tab
/// may keep its own identity when Save-As targets the same path.
fn save_as_destination_conflict(
    open_documents: &[(u64, String)],
    source_tab_id: u64,
    destination_key: &str,
) -> bool {
    open_documents
        .iter()
        .any(|(tab_id, document_key)| *tab_id != source_tab_id && document_key == destination_key)
}

/// Bookkeeping for the recent list (NR-42): prepend (dedupe), cap at
/// RECENT_CAP, write through. A store failure never fails the open —
/// the list is a convenience, the document is the product.
fn remember_opened(path: &str) {
    let store = crate::settings::Store::open();
    let recent = store.string_list(crate::settings::keys::RECENT_FILES);
    let updated = recent_add(&recent, path, RECENT_CAP);
    if let Err(e) = store.set_string_list(crate::settings::keys::RECENT_FILES, &updated) {
        eprintln!("[re-gestalt] editor: recent-files store: {e}");
    }
}

// ---------------------------------------------------------------------------
// Crash-recovery autosave (NR-43) — the cache-only snapshots
// ---------------------------------------------------------------------------

/// The tab's recovery key: a path tab is keyed by its path, an
/// untitled tab by its session-unique id (a save-as moves the key —
/// the caller cleans the old snapshot).
fn tab_recovery_key(tab: &Tab) -> String {
    recovery::recovery_key(tab.path.borrow().as_deref(), tab.id)
}

/// The tab's history key (UX-07): the SAME identity pattern as the
/// recovery key (DEC-0057 §5 — the thread is keyed by document, not
/// by tab; a save-as moves it, `present_save_as` carries the old one
/// along).
fn tab_history_key(tab: &Tab) -> String {
    history::history_key(tab.path.borrow().as_deref(), tab.id)
}

// ---------------------------------------------------------------------------
// AW-B07 persistent document graph bridge
// ---------------------------------------------------------------------------

/// The graph document identity follows the same path/save-as pattern as the
/// existing history and recovery keys. Untitled documents additionally carry
/// the open-session id, so two untitled tabs never share a graph.
fn tab_graph_document_key(tab: &Tab) -> String {
    match tab.path.borrow().clone() {
        Some(path) => format!("path:{path}"),
        None => format!("untitled:{}:{}", tab.id, tab.graph_session),
    }
}

fn graph_root_id_for_key(document_key: &str) -> String {
    format!("document:{document_key}:root")
}

fn tab_graph_root_id(tab: &Tab) -> String {
    graph_root_id_for_key(&tab_graph_document_key(tab))
}

/// The current accepted revision is the default parent for a new document
/// revision or a new root variant. Alternative variant/synthesis nodes do not
/// become the head merely because they were generated.
fn graph_head_id(tab: &Tab, root_id: &str) -> String {
    let document_key = tab_graph_document_key(tab);
    crate::document_graph::load()
        .ok()
        .and_then(|store| {
            store
                .graph(&document_key)
                .and_then(|graph| graph.latest_revision().map(|node| node.id.clone()))
        })
        .unwrap_or_else(|| root_id.to_string())
}

fn tab_variant_graph_id(tab: &Tab, variant_id: u64) -> String {
    format!("variant:{}:{}:{}", tab.graph_session, tab.id, variant_id)
}

fn tab_tournament_graph_id(session: &TournamentSession, variant_id: &str) -> String {
    format!(
        "tournament:{}:{}:{}",
        session.graph_session, session.target.id, variant_id
    )
}

fn save_graph_node(
    tab: &Tab,
    id: &str,
    parents: &[String],
    title: &str,
    content: &str,
    kind: crate::document_graph::DocumentNodeKind,
) -> Result<(), String> {
    save_graph_node_with_rationale(tab, id, parents, title, content, kind, None)
}

fn save_graph_node_with_rationale(
    tab: &Tab,
    id: &str,
    parents: &[String],
    title: &str,
    content: &str,
    kind: crate::document_graph::DocumentNodeKind,
    rationale: Option<crate::rationale::Rationale>,
) -> Result<(), String> {
    crate::document_graph::add_identified_node_with_rationale(
        &tab_graph_document_key(tab),
        id,
        parents,
        title,
        content,
        kind,
        rationale,
    )
    .map(|_| ())
}

/// The root is a real graph node, not an implicit parent. It is created on
/// the first explicit variant/revision action and is idempotent thereafter.
fn ensure_graph_root(tab: &Tab, root_content: &str) -> String {
    let id = tab_graph_root_id(tab);
    if let Err(error) = save_graph_node(
        tab,
        &id,
        &[],
        "Document root",
        root_content,
        crate::document_graph::DocumentNodeKind::Revision,
    ) {
        eprintln!("[re-gestalt] editor: document graph root: {error}");
    }
    id
}

fn record_variant_graph(
    tab: &Tab,
    variant_id: u64,
    parent_id: Option<u64>,
    title: &str,
    content: &str,
    root_content: &str,
) {
    let root = ensure_graph_root(tab, root_content);
    let parent = parent_id
        .map(|parent| tab_variant_graph_id(tab, parent))
        .unwrap_or_else(|| graph_head_id(tab, &root));
    let parents = vec![parent];
    let id = tab_variant_graph_id(tab, variant_id);
    if let Err(error) = save_graph_node(
        tab,
        &id,
        &parents,
        title,
        content,
        crate::document_graph::DocumentNodeKind::Variant,
    ) {
        eprintln!("[re-gestalt] editor: document graph variant: {error}");
    }
}

/// Persist every tournament round after a validated state transition. The
/// tournament's own parent ids become graph edges; a recombination with two
/// parents is a synthesis rather than a linear revision.
fn record_tournament_graph(doc: &Rc<EditorDoc>, tab_id: u64) {
    let Some(tab) = tab_by_id(doc, tab_id) else {
        return;
    };
    let Some(session) = doc.tournament_state.borrow().clone() else {
        return;
    };
    let root = ensure_graph_root(&tab, &session.document_text);
    let head = graph_head_id(&tab, &root);
    for variant in session.tournament.rounds().iter().flatten() {
        let parents = if variant.parents.is_empty() {
            vec![head.clone()]
        } else {
            variant
                .parents
                .iter()
                .map(|parent| tab_tournament_graph_id(&session, parent))
                .collect()
        };
        let kind = if parents.len() > 1 {
            crate::document_graph::DocumentNodeKind::Synthesis
        } else {
            crate::document_graph::DocumentNodeKind::Variant
        };
        let id = tab_tournament_graph_id(&session, &variant.id);
        let title = format!("{} — {}", variant.name, variant.intended_effect);
        if let Err(error) = save_graph_node(&tab, &id, &parents, &title, &variant.text, kind) {
            eprintln!("[re-gestalt] editor: document graph tournament: {error}");
        }
    }
}

/// Record a revision only after the explicit accept/apply path has changed
/// the buffer. `root_content` is the pre-change document; `content` is the
/// resulting source text. No proposal or rejected result reaches this hook.
fn record_graph_revision(
    tab: &Tab,
    parents: Vec<String>,
    title: &str,
    root_content: &str,
    content: &str,
    rationale: crate::rationale::Rationale,
) -> Result<(), String> {
    if rationale.before != root_content {
        return Err("The rationale before snapshot does not match the write origin".to_string());
    }
    if buffer_text(&tab.buffer) != content {
        return Err(
            "The document buffer changed before its rationale could be recorded".to_string(),
        );
    }
    let root = ensure_graph_root(tab, root_content);
    let parents = if parents.is_empty() {
        vec![graph_head_id(tab, &root)]
    } else {
        parents
    };
    let id = format!("revision:{}:{}", tab.graph_session, uuid::Uuid::new_v4());
    let result = save_graph_node_with_rationale(
        tab,
        &id,
        &parents,
        title,
        content,
        crate::document_graph::DocumentNodeKind::Revision,
        Some(rationale),
    );
    if result.is_ok() {
        // The buffer and its durable rationale now describe the same head.
        // Until this succeeds, any earlier unrecorded edit remains visible to
        // the rollback guard.
        tab.graph_stale.set(false);
    }
    result
}

/// The recovery cleanup: the tab's snapshot goes when the document is
/// saved or closed cleanly — the disk (or the user's discard) is the
/// source of truth again.
fn clear_recovery(tab: &Tab) {
    if let Some(dir) = recovery::recovery_dir() {
        recovery::delete_recovery(&dir, &tab_recovery_key(tab));
    }
}

/// One debounced autosave write: the dirty tab's snapshot into the
/// recovery dir. The switch reads LIVE (the settings dialog applies
/// immediately — one read per typing burst); a clean tab writes
/// nothing (the save path already cleared its snapshot). The write
/// never touches the document's own path (the explicit-save contract
/// — the measured guard test lives in the recovery module).
fn autosave_tab(tab: &Rc<Tab>) {
    if !tab.dirty.get() {
        return;
    }
    if !crate::settings::Store::open()
        .bool(crate::settings::keys::EDITOR_AUTOSAVE)
        .unwrap_or(true)
    {
        return;
    }
    let Some(dir) = recovery::recovery_dir() else {
        return;
    };
    if let Err(e) = recovery::write_recovery(
        &dir,
        &tab_recovery_key(tab),
        tab.path.borrow().as_deref(),
        &buffer_text(&tab.buffer),
    ) {
        eprintln!("[re-gestalt] editor: autosave: {e}");
    }
}

/// The crash-recovery offer (NR-43): the snapshots of the last
/// unexpected exit, offered as ONE dialog (NR-16 shape). Restore
/// lands each through the decision table (the first rides the blank
/// tab in place, the rest open as tabs); Discard deletes them —
/// either way the snapshots are consumed, no third state. A damaged
/// snapshot is logged and skipped (one bad file never blocks the
/// rest). The dialog deliberately carries NO close response: a
/// destructive choice asks for an explicit click (Escape leaves the
/// snapshots for the next start).
fn offer_recovery(doc: &Rc<EditorDoc>) {
    let Some(dir) = recovery::recovery_dir() else {
        return;
    };
    let files = recovery::list_recovery_files(&dir);
    if files.is_empty() {
        return;
    }
    eprintln!(
        "[re-gestalt] editor: recovery: {} snapshot(s) offered",
        files.len()
    );
    let dlg = adw::AlertDialog::new(None, None);
    i18n::dialog_heading(
        &dlg,
        "Recovered documents",
        &[
            i18n::resp("restore", "Restore"),
            i18n::resp("discard", "Discard"),
        ],
    );
    i18n::dialog_body(
        &dlg,
        "re-gestalt closed unexpectedly — unsaved documents were recovered. Restore them as tabs, or discard the snapshots?",
    );
    dlg.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    dlg.set_default_response(Some("restore"));
    // The signal handler is an Fn — the one-shot decision rides a Cell
    // (take = exactly one outcome, the chooser/confirm_discard pattern).
    let decision = Cell::new(Some((doc.clone(), dir, files)));
    dlg.connect_response(None, move |_dlg, response| {
        let Some((doc, dir, files)) = decision.take() else {
            return;
        };
        if response == "restore" {
            for (name, _) in &files {
                match recovery::read_recovery(&dir, name) {
                    Some(snapshot) => match snapshot.path {
                        Some(path) => land_opened(
                            &doc,
                            editor::OpenedFile {
                                path,
                                content: snapshot.content,
                            },
                        ),
                        None => {
                            add_tab(&doc, None, &snapshot.content);
                        }
                    },
                    None => {
                        eprintln!("[re-gestalt] editor: recovery: damaged snapshot {name} skipped");
                    }
                }
                let _ = std::fs::remove_file(dir.join(name));
            }
            eprintln!("[re-gestalt] editor: recovery: restored");
        } else {
            for (name, _) in &files {
                let _ = std::fs::remove_file(dir.join(name));
            }
            eprintln!(
                "[re-gestalt] editor: recovery: {} snapshot(s) discarded",
                files.len()
            );
        }
    });
    dlg.present(Some(&doc.window));
}

// ---------------------------------------------------------------------------
// Assistant handoff (NR-44) — the editor→assistant bridge
// ---------------------------------------------------------------------------

/// The handoff closure's shape (the alias keeps the thread_local
/// declaration readable — clippy's complexity lint).
type HandoffFn = Rc<dyn Fn(String)>;

thread_local! {
    /// The registered handoff closure: the assistant component wires
    /// it at init (it owns the ComponentSender). The editor is a lib
    /// module — it cannot see the bin's Msg, so the bridge is ONE
    /// registered closure (the only editor→assistant path; DEC-0054).
    static ASK_ASSISTANT: RefCell<Option<HandoffFn>> = RefCell::new(None);
}

/// Register the assistant handoff (the component's init, at startup —
/// before any editor window exists).
pub fn set_ask_assistant(f: impl Fn(String) + 'static) {
    let g: HandoffFn = Rc::new(f);
    ASK_ASSISTANT.with(|slot| *slot.borrow_mut() = Some(g));
}

/// Hand the payload to the assistant. The closure is cloned out of the
/// slot BEFORE the call (a re-entrant registration never deadlocks the
/// borrow). No registration: an honest probe — the native app always
/// registers at init; the probe serves the lib's own tests.
fn ask_assistant(text: String) {
    let f = ASK_ASSISTANT.with(|slot| slot.borrow().clone());
    match f {
        Some(f) => f(text),
        None => eprintln!("[re-gestalt] editor: handoff: no assistant registered"),
    }
}

/// The handoff payload decision (pure): a selection that spans text
/// wins; no selection — or a collapsed one — hands off the whole
/// document (the edge the tests pin).
fn handoff_choice(selection: Option<&str>, whole: &str) -> String {
    match selection {
        Some(sel) if !sel.is_empty() => sel.to_string(),
        _ => whole.to_string(),
    }
}

/// The instruct gate (UX-02; audit F04; pure): a selection counts only
/// when it SPANS text — a collapsed one (or none) is the no-selection
/// case, and the bar says so instead of dying silently. The offsets are
/// gtk buffer iteration offsets (the character domain); the gate decides
/// reach, the caller cuts the window.
fn instruct_gate(selection: Option<(i32, i32)>) -> Option<(usize, usize)> {
    selection
        .filter(|&(start, end)| end > start)
        .map(|(start, end)| (start as usize, end as usize))
}

/// The AI-panel reveal decision (UX-05; pure): a flow surface becoming
/// visible makes the panel reachable — the panel reveals itself so the
/// surface is never hidden behind a collapsed panel (the instruct bar
/// and the plan surfaces are the flows; a pending proposal signals
/// instead — see `proposal_waits`).
fn panel_reveals(has_instruct: bool, has_plan: bool) -> bool {
    has_instruct || has_plan
}

/// The pending-proposal signal (UX-05 edge; pure): a proposal that
/// arrives while the panel is collapsed must not be silent — the toggle
/// carries the signal (the user opens the panel to act on it). A proposal
/// with the panel OPEN needs no signal (the diff review is right there).
fn proposal_waits(panel_open: bool, proposal_arrived: bool) -> bool {
    proposal_arrived && !panel_open
}

/// The assistant handoff (NR-44): the current selection — or the whole
/// document without one — rides to the assistant window as an explicit
/// text source. NO clipboard round-trip (DEC-0054: the freshness rule
/// governs captures; there is none here); the answer still lands in
/// the clipboard as shipped — the paste stays the user's act. An empty
/// document with no selection hands off nothing: an honest probe, no
/// assistant round (the refusal paths only ever fire on real captures).
fn handoff_to_assistant(doc: &EditorDoc) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let selection = match tab.buffer.selection_bounds() {
        Some((s, e)) if e.offset() > s.offset() => Some(tab.buffer.text(&s, &e, true).to_string()),
        _ => None,
    };
    let payload = handoff_choice(selection.as_deref(), &buffer_text(&tab.buffer));
    if payload.is_empty() {
        eprintln!("[re-gestalt] editor: handoff: empty document — nothing to send");
        return;
    }
    eprintln!(
        "[re-gestalt] editor: handoff: {} character(s) to the assistant",
        payload.chars().count()
    );
    ask_assistant(payload);
}

/// Land a loaded file through the decision table — the single landing
/// path (chooser, recents and drops all arrive here): switch to the
/// already-open tab, load the blank current tab in place, or open a
/// new tab. Then the recent bookkeeping. No discard guard is needed —
/// a dirty document is never overwritten (the confirmDiscard contract
/// survives as the tab close + window close guards).
fn land_opened(doc: &Rc<EditorDoc>, file: editor::OpenedFile) {
    eprintln!(
        "[re-gestalt] editor: opened {} ({} characters)",
        file.path,
        file.content.chars().count()
    );
    remember_opened(&file.path);
    let paths: Vec<Option<String>> = doc
        .tabs
        .borrow()
        .iter()
        .map(|t| t.path.borrow().clone())
        .collect();
    // Untitled + clean means empty (a load always carries
    // a path, typing always marks dirty).
    let current_blank =
        current_tab(doc).is_some_and(|t| t.path.borrow().is_none() && !t.dirty.get());
    match open_target(&paths, &file.path, current_blank) {
        OpenTarget::Switch(index) => {
            doc.notebook.set_current_page(Some(index as u32));
        }
        OpenTarget::InPlace => {
            if let Some(tab) = current_tab(doc) {
                set_document(doc, &tab, Some(file.path), &file.content, false);
                render_rationale(doc);
            }
        }
        OpenTarget::New => {
            add_tab(doc, Some(file.path), &file.content);
        }
    }
}

/// The single guarded entry for every non-dialog open (NR-42): the
/// recent list and drag & drop route through here, so the editor.rs
/// guards (extension, size, UTF-8) and the decision table run
/// identically everywhere. A refusal is the honest alert (NR-16
/// shape) — never a silent drop.
fn open_path(doc: &Rc<EditorDoc>, path: &str) {
    match editor::load_markdown_path(path) {
        Ok(file) => land_opened(doc, file),
        Err(e) => present_error(&doc.window, "Could not open", &e),
    }
}

/// Rebuild the recent-files popover from the store (NR-42): the
/// popover never caches — every show reads the truth. Entries are
/// basenames (the tooltip carries the full path); activation routes
/// through open_path — the same guarded open as every surface.
fn rebuild_recent_popover(popover: &gtk::Popover, list: &gtk::Box, doc: &Rc<EditorDoc>) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    let recents = crate::settings::Store::open().string_list(crate::settings::keys::RECENT_FILES);
    if recents.is_empty() {
        let empty = gtk::Label::new(None);
        i18n::label(&empty, "No recent files");
        empty.add_css_class("dim-label");
        list.append(&empty);
        return;
    }
    for path in &recents {
        let entry = gtk::Button::with_label(&file_name(path));
        entry.add_css_class("flat");
        entry.set_tooltip_text(Some(path));
        let doc_for_entry = doc.clone();
        let path_for_entry = path.clone();
        let popover_for_entry = popover.clone();
        entry.connect_clicked(move |_| {
            popover_for_entry.popdown();
            open_path(&doc_for_entry, &path_for_entry);
        });
        list.append(&entry);
    }
}

/// The line context window around a selection (the `contextAround`
/// with CONTEXT_LINES=10, ported line-for-line): whole lines around
/// the lines the selection touches, at most CONTEXT_LINES per side. The
/// backend contract wants surrounding TEXT, never raw offsets. The offsets
/// are gtk text-buffer offsets — those count UTF-8 CHARACTERS, not bytes
/// (measured 2026-12-16), so the function works in the char domain.
fn context_around(content: &str, start: usize, end: usize) -> (String, String) {
    const CONTEXT_LINES: usize = 10;
    let chars: Vec<char> = content.chars().collect();
    // The line the selection starts on: after the last '\n' BEFORE start.
    let line_start = chars[..start]
        .iter()
        .rposition(|c| *c == '\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    // The line the selection ends on: up to the next '\n' at/after end.
    let line_end = chars[end..]
        .iter()
        .position(|c| *c == '\n')
        .map(|i| end + i)
        .unwrap_or(chars.len());
    let lines = |range: &[char], strip_trailing_newline: bool| -> Vec<String> {
        if range.is_empty() {
            return Vec::new();
        }
        // The BEFORE window drops the '\n' that ends its last line (the
        // original `slice(0, -1)`); the AFTER window keeps its shape — a
        // trailing '\n' yields the trailing empty piece of JS `split`, so
        // the joined text ends in a newline, exactly like the original.
        let body = if strip_trailing_newline && range.last() == Some(&'\n') {
            &range[..range.len() - 1]
        } else {
            range
        };
        let mut out: Vec<String> = vec![String::new()];
        for c in body {
            if *c == '\n' {
                out.push(String::new());
            } else {
                out.last_mut().unwrap().push(*c);
            }
        }
        out
    };
    let before_lines = lines(&chars[..line_start], true);
    let after_lines = if line_end < chars.len() {
        lines(&chars[line_end + 1..], false)
    } else {
        Vec::new()
    };
    let before = before_lines[before_lines.len().saturating_sub(CONTEXT_LINES)..].join("\n");
    let after = after_lines[..CONTEXT_LINES.min(after_lines.len())].join("\n");
    (before, after)
}

/// Compress a character mask into non-empty character spans. The mask is
/// built from GTK's own tag state, so offsets follow subsequent buffer edits.
fn spans_from_mask(marked: &[bool]) -> Vec<crate::context::TextSpan> {
    let mut spans = Vec::new();
    let mut start = None;
    for (index, marked) in marked.iter().copied().enumerate() {
        match (start, marked) {
            (None, true) => start = Some(index),
            (Some(begin), false) => {
                spans.push(crate::context::TextSpan::new(begin, index));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        spans.push(crate::context::TextSpan::new(begin, marked.len()));
    }
    spans
}

/// Read only the two AW-B02 tags from the buffer. Other tag layers (search,
/// Markdown) are deliberately ignored. `TextIter::tags` uses character
/// offsets, matching `ContextTags` and the request projection.
fn context_tags_from_buffer(buffer: &gtk::TextBuffer) -> crate::context::ContextTags {
    let char_len = buffer_text(buffer).chars().count();
    let mut excluded = vec![false; char_len];
    let mut frozen = vec![false; char_len];
    for index in 0..char_len {
        let iter = buffer.iter_at_offset(index as i32);
        for tag in iter.tags() {
            match tag.name().as_deref() {
                Some(CONTEXT_EXCLUDED_TAG) => excluded[index] = true,
                Some(CONTEXT_FROZEN_TAG) => frozen[index] = true,
                _ => {}
            }
        }
    }
    crate::context::ContextTags {
        excluded: spans_from_mask(&excluded),
        frozen: spans_from_mask(&frozen),
    }
}

/// Create the two visual mark tags once per buffer. Their colors come from
/// the current theme accent, like the existing search/markdown tag layers.
fn ensure_context_tags(doc: &EditorDoc, tab: &Tab) {
    let table = tab.buffer.tag_table();
    let accent = search_accent(doc);
    for (name, alpha, priority) in [
        (CONTEXT_EXCLUDED_TAG, 0.18, 5),
        (CONTEXT_FROZEN_TAG, 0.28, 6),
    ] {
        if table.lookup(name).is_none() {
            let tag = gtk::TextTag::builder()
                .name(name)
                .background_rgba(&accent.with_alpha(alpha))
                .build();
            tag.set_priority(priority);
            table.add(&tag);
        }
    }
}

fn clear_context_tags(tab: &Tab) {
    let start = tab.buffer.start_iter();
    let end = tab.buffer.end_iter();
    tab.buffer
        .remove_tag_by_name(CONTEXT_EXCLUDED_TAG, &start, &end);
    tab.buffer
        .remove_tag_by_name(CONTEXT_FROZEN_TAG, &start, &end);
}

fn set_context_status(doc: &EditorDoc, text: &str, error: bool) {
    let status = &doc.context_ui.status;
    status.set_text(text);
    status.set_visible(!text.is_empty());
    if error {
        status.add_css_class("error");
    } else {
        status.remove_css_class("error");
    }
}

/// Mark the current selection without touching the document text. Applying a
/// mark replaces the other mark on that selection, so the two request modes
/// cannot silently conflict.
fn mark_context_selection(doc: &Rc<EditorDoc>, tab: &Tab, frozen: bool) {
    let Some((start, end)) = tab.buffer.selection_bounds() else {
        set_context_status(doc, &i18n::msg("Select text first"), true);
        return;
    };
    if end.offset() <= start.offset() {
        set_context_status(doc, &i18n::msg("Select text first"), true);
        return;
    }
    ensure_context_tags(doc, tab);
    tab.buffer
        .remove_tag_by_name(CONTEXT_EXCLUDED_TAG, &start, &end);
    tab.buffer
        .remove_tag_by_name(CONTEXT_FROZEN_TAG, &start, &end);
    let tag = if frozen {
        CONTEXT_FROZEN_TAG
    } else {
        CONTEXT_EXCLUDED_TAG
    };
    tab.buffer.apply_tag_by_name(tag, &start, &end);
    let message = if frozen {
        i18n::msg("Marked as frozen in AI requests")
    } else {
        i18n::msg("Marked as excluded from AI context")
    };
    set_context_status(doc, &message, false);
}

/// Build the AW-B02 mark controls. All document writes remain in the existing
/// explicit proposal/plan/insert paths; these tags only affect request text.
fn build_context_ui(doc: &Rc<EditorDoc>) {
    let ui = &doc.context_ui;
    i18n::toggle(&ui.toggle, "Context");
    i18n::tooltip(
        &ui.toggle,
        "Mark passages to exclude or freeze in AI requests",
    );
    i18n::button(&ui.exclude, "Exclude from context");
    i18n::button(&ui.freeze, "Freeze passage");
    i18n::button(&ui.clear, "Clear context marks");
    ui.status.set_wrap(true);
    ui.status.set_xalign(0.0);
    ui.status.add_css_class("dim-label");
    ui.section.set_margin_start(12);
    ui.section.set_margin_end(12);
    ui.section.set_margin_bottom(8);
    ui.section.append(&ui.exclude);
    ui.section.append(&ui.freeze);
    ui.section.append(&ui.clear);
    ui.section.append(&ui.status);
    ui.section.set_visible(false);

    {
        let doc_for_exclude = doc.clone();
        ui.exclude.connect_clicked(move |_| {
            if let Some(tab) = current_tab(&doc_for_exclude) {
                mark_context_selection(&doc_for_exclude, &tab, false);
            }
        });
    }
    {
        let doc_for_freeze = doc.clone();
        ui.freeze.connect_clicked(move |_| {
            if let Some(tab) = current_tab(&doc_for_freeze) {
                mark_context_selection(&doc_for_freeze, &tab, true);
            }
        });
    }
    {
        let doc_for_clear = doc.clone();
        ui.clear.connect_clicked(move |_| {
            if let Some(tab) = current_tab(&doc_for_clear) {
                clear_context_tags(&tab);
                set_context_status(&doc_for_clear, &i18n::msg("Context marks cleared"), false);
            }
        });
    }
    {
        let doc_for_toggle = doc.clone();
        ui.toggle.connect_toggled(move |toggle| {
            doc_for_toggle
                .context_ui
                .section
                .set_visible(toggle.is_active());
            if toggle.is_active() {
                reveal_panel(&doc_for_toggle);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// AW-B09 — reusable workflow recipes
// ---------------------------------------------------------------------------

fn recipe_session_active(doc: &EditorDoc) -> bool {
    doc.recipe_session.borrow().as_ref().is_some_and(|session| {
        matches!(
            session.run.status,
            RecipeRunStatus::Running | RecipeRunStatus::AwaitingApproval
        )
    })
}

fn refresh_recipe_controls(doc: &EditorDoc) {
    let active = recipe_session_active(doc);
    doc.recipe_ui
        .run
        .set_sensitive(doc.recipe_library_ready.get() && !active && !editor_flow_busy(doc));
    doc.recipe_ui.stop.set_sensitive(active);
}

fn recipe_status_msgid(status: RecipeRunStatus) -> &'static str {
    match status {
        RecipeRunStatus::Running => i18n::msgid("Recipe running"),
        RecipeRunStatus::AwaitingApproval => i18n::msgid("Recipe waiting for approval"),
        RecipeRunStatus::Complete => i18n::msgid("Recipe complete"),
        RecipeRunStatus::Stopped => i18n::msgid("Recipe stopped"),
        RecipeRunStatus::Failed => i18n::msgid("Recipe failed"),
    }
}

fn render_recipe_for_session(doc: &Rc<EditorDoc>, session: &RecipeSession) {
    i18n::label(
        &doc.recipe_ui.status,
        recipe_status_msgid(session.run.status),
    );
    let mut report = String::new();
    for entry in &session.run.reports {
        if !report.is_empty() {
            report.push_str("\n\n");
        }
        report.push_str(&format!("{}: {}", entry.step_id, entry.text));
    }
    doc.recipe_ui.report.buffer().set_text(&report);
}

fn render_recipe(doc: &Rc<EditorDoc>) {
    let session = doc.recipe_session.borrow().clone();
    if let Some(session) = session {
        render_recipe_for_session(doc, &session);
    } else {
        i18n::label(&doc.recipe_ui.status, "Recipes");
        doc.recipe_ui.report.buffer().set_text("");
    }
    refresh_ai_controls(doc);
}

fn render_recipe_library(doc: &Rc<EditorDoc>) {
    match recipes::load() {
        Ok(library) => {
            let names: Vec<&str> = library
                .recipes
                .iter()
                .map(|recipe| recipe.name.as_str())
                .collect();
            *doc.recipe_library.borrow_mut() = library.clone();
            doc.recipe_library_ready.set(true);
            doc.recipe_ui
                .picker
                .set_model(Some(&gtk::StringList::new(&names)));
            if !library.recipes.is_empty() {
                doc.recipe_ui.picker.set_selected(0);
            }
            render_recipe(doc);
        }
        Err(error) => {
            // Keep the damaged file untouched and make the stale in-memory
            // library unusable. The next save also fails closed instead of
            // overwriting it.
            doc.recipe_library_ready.set(false);
            *doc.recipe_library.borrow_mut() = recipes::RecipeLibrary::default();
            doc.recipe_ui
                .picker
                .set_model(Some(&gtk::StringList::new(&[])));
            refresh_recipe_controls(doc);
            doc.recipe_ui.status.set_text(&error);
        }
    }
}

fn build_recipe_ui(doc: &Rc<EditorDoc>) {
    let ui = &doc.recipe_ui;
    i18n::toggle(&ui.toggle, "Recipes");
    i18n::tooltip(
        &ui.toggle,
        "Compose and run reusable writing workflow recipes",
    );
    ui.section.set_visible(false);
    ui.section.set_margin_start(12);
    ui.section.set_margin_end(12);
    ui.section.set_margin_bottom(8);
    i18n::placeholder(&ui.name, "Recipe name");
    i18n::placeholder(&ui.instruction, "Recipe instruction");
    i18n::button(&ui.run, "Run recipe");
    i18n::button(&ui.stop, "Stop recipe");
    i18n::button(&ui.save, "Save recipe");
    ui.picker.set_hexpand(true);
    ui.name.set_hexpand(true);
    ui.instruction.set_hexpand(true);
    ui.status.set_xalign(0.0);
    ui.status.set_wrap(true);
    ui.status.add_css_class("dim-label");
    ui.report.set_editable(false);
    ui.report.set_wrap_mode(gtk::WrapMode::WordChar);
    ui.report.set_left_margin(8);
    ui.report.set_right_margin(8);
    ui.report.set_top_margin(6);
    ui.report.set_bottom_margin(6);
    let report_scroll = gtk::ScrolledWindow::new();
    report_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    report_scroll.set_min_content_height(70);
    report_scroll.set_max_content_height(180);
    report_scroll.set_child(Some(&ui.report));
    ui.section.append(&ui.picker);
    ui.section.append(&ui.name);
    ui.section.append(&ui.instruction);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.append(&ui.save);
    actions.append(&ui.run);
    actions.append(&ui.stop);
    ui.section.append(&actions);
    ui.section.append(&ui.status);
    ui.section.append(&report_scroll);

    {
        let doc = doc.clone();
        ui.toggle.connect_toggled(move |toggle| {
            doc.recipe_ui.section.set_visible(toggle.is_active());
            if toggle.is_active() {
                reveal_panel(&doc);
                render_recipe_library(&doc);
            }
        });
    }
    {
        let doc = doc.clone();
        ui.run.connect_clicked(move |_| start_recipe(&doc));
    }
    {
        let doc = doc.clone();
        ui.stop.connect_clicked(move |_| stop_recipe(&doc));
    }
    {
        let doc = doc.clone();
        ui.save
            .connect_clicked(move |_| save_recipe_from_editor(&doc));
    }
    render_recipe_library(doc);
}

fn save_recipe_from_editor(doc: &Rc<EditorDoc>) {
    let name = doc.recipe_ui.name.text().trim().to_string();
    if name.is_empty() {
        doc.recipe_ui.status.set_text("Recipe name is required");
        return;
    }
    let instruction = {
        let entered = doc.recipe_ui.instruction.text().trim().to_string();
        if entered.is_empty() {
            doc.instruct_entry.text().trim().to_string()
        } else {
            entered
        }
    };
    if instruction.is_empty() {
        doc.recipe_ui
            .status
            .set_text("Recipe instruction is required");
        return;
    }
    let Some(contract) = contracts::contract_at(doc.contract.get()) else {
        doc.recipe_ui
            .status
            .set_text("Select a transformation contract");
        return;
    };
    match recipes::custom_recipe(&name, &instruction, &contract.id).and_then(recipes::upsert) {
        Ok(recipe) => {
            doc.recipe_ui.name.set_text("");
            doc.recipe_ui.instruction.set_text("");
            render_recipe_library(doc);
            if let Some(index) = doc
                .recipe_library
                .borrow()
                .recipes
                .iter()
                .position(|item| item.id == recipe.id)
            {
                doc.recipe_ui.picker.set_selected(index as u32);
            }
            i18n::label(&doc.recipe_ui.status, "Recipe saved");
        }
        Err(error) => doc.recipe_ui.status.set_text(&error),
    }
}

struct RecipeCapture {
    document: String,
    original_source: String,
    source: String,
    start: usize,
    end: usize,
    before: String,
    after: String,
    freeze: Vec<String>,
    protected_passages: Vec<String>,
    explicit_selection: bool,
}

fn recipe_selection(tab: &Tab) -> Option<(usize, usize)> {
    tab.buffer
        .selection_bounds()
        .map(|(start, end)| (start.offset() as usize, end.offset() as usize))
        .filter(|(start, end)| end > start)
}

fn recipe_selection_matches(tab: &Tab, source: &RecipeSource) -> bool {
    let current = recipe_selection(tab);
    if source.explicit_selection {
        if source.start == source.end {
            // An accepted deletion leaves an empty logical range. GTK has no
            // empty selection, so the caret is the explicit range identity.
            current.is_none() && tab.buffer.cursor_position() as usize == source.start
        } else {
            current == Some((source.start, source.end))
        }
    } else {
        current.is_none()
    }
}

fn recipe_source_empty(source: &RecipeSource) -> bool {
    source.start == source.end
}

fn ensure_nonempty_recipe_source(source: &str) -> Result<(), String> {
    if source.trim().is_empty() {
        Err("The recipe source is empty — select non-empty text".to_string())
    } else {
        Ok(())
    }
}

/// Capture one fixed source snapshot in GTK's character domain. A
/// whole-document transformation with exclusions is rejected: replacing the
/// raw whole range with a projected string would delete excluded text. An
/// accepted deletion has no model source; the run stops explicitly instead of
/// substituting either an empty request or the whole document.
fn recipe_capture_range(
    tab: &Tab,
    source: &RecipeSource,
    transform: bool,
) -> Result<RecipeCapture, String> {
    let document = buffer_text(&tab.buffer);
    if document != source.document {
        return Err("The recipe source changed — try again".to_string());
    }
    let chars: Vec<char> = document.chars().collect();
    let start = source.start;
    let end = source.end;
    if start > end || end > chars.len() {
        return Err("The recipe source range is outside the document".to_string());
    }
    if recipe_source_empty(source) {
        return Err("The recipe source is empty — select non-empty text".to_string());
    }
    let tags = context_tags_from_buffer(&tab.buffer);
    let whole = start == 0 && end == chars.len();
    if whole && transform && !tags.excluded.is_empty() {
        return Err(
            "A whole-document recipe transformation overlaps an excluded passage".to_string(),
        );
    }
    let (projected_source, before, after, freeze) = if whole {
        let projected = tags.project(&document)?;
        (
            projected.text,
            String::new(),
            String::new(),
            projected.freeze,
        )
    } else {
        let projected =
            tags.project_selection(&document, crate::context::TextSpan::new(start, end))?;
        let (before, after) = context_around(&projected.document, projected.start, projected.end);
        (projected.selection, before, after, projected.freeze)
    };
    ensure_nonempty_recipe_source(&projected_source)?;
    let protected_passages = if transform {
        let mut passages = Vec::new();
        for span in &tags.frozen {
            if span.start < start || span.end > end {
                if span.start < end && span.end > start {
                    return Err(
                        "A frozen passage crosses the recipe transformation boundary".to_string(),
                    );
                }
                continue;
            }
            passages.push(chars[span.start..span.end].iter().collect::<String>());
        }
        passages
    } else {
        Vec::new()
    };
    Ok(RecipeCapture {
        original_source: chars[start..end].iter().collect(),
        document,
        source: projected_source,
        start,
        end,
        before,
        after,
        freeze,
        protected_passages,
        explicit_selection: source.explicit_selection,
    })
}

/// Capture the current selection once. Subsequent steps use the session's
/// fixed `RecipeSource`, never a collapsed selection or a newly chosen range.
fn recipe_capture(tab: &Tab, transform: bool) -> Result<RecipeCapture, String> {
    let document = buffer_text(&tab.buffer);
    let chars: Vec<char> = document.chars().collect();
    let selection = recipe_selection(tab);
    let (start, end) = selection.unwrap_or((0, chars.len()));
    let source = RecipeSource {
        document,
        start,
        end,
        explicit_selection: selection.is_some(),
    };
    recipe_capture_range(tab, &source, transform)
}

fn recipe_capture_for_session(
    tab: &Tab,
    session: &RecipeSession,
    transform: bool,
) -> Result<RecipeCapture, String> {
    if !recipe_selection_matches(tab, &session.source) {
        return Err("The recipe selection changed — try again".to_string());
    }
    recipe_capture_range(tab, &session.source, transform)
}

fn recipe_step_passages(step: &RecipeStep, capture: &RecipeCapture) -> Vec<String> {
    let source = if step.passages.is_empty() {
        capture.protected_passages.clone()
    } else {
        step.passages.clone()
    };
    let mut seen = BTreeSet::new();
    source
        .into_iter()
        .filter(|passage| seen.insert(passage.clone()))
        .collect()
}

fn recipe_session_for_result(
    doc: &EditorDoc,
    run_id: &str,
    step_id: &str,
) -> Option<RecipeSession> {
    let session = doc.recipe_session.borrow().clone()?;
    if session.run.id == run_id
        && session.run.status == RecipeRunStatus::Running
        && session
            .run
            .current_step(&session.recipe)
            .is_some_and(|step| step.id == step_id)
    {
        Some(session)
    } else {
        None
    }
}

fn start_recipe(doc: &Rc<EditorDoc>) {
    if recipe_session_active(doc) {
        i18n::label(
            &doc.recipe_ui.status,
            "Finish or stop the current recipe first",
        );
        return;
    }
    if editor_flow_busy(doc) || doc.instruct_round.get().is_some() {
        return;
    }
    // Reload and validate on every run. A previously cached library must
    // never make a damaged durable file executable.
    let library = match recipes::load() {
        Ok(library) => library,
        Err(error) => {
            doc.recipe_library_ready.set(false);
            *doc.recipe_library.borrow_mut() = recipes::RecipeLibrary::default();
            doc.recipe_ui
                .picker
                .set_model(Some(&gtk::StringList::new(&[])));
            refresh_recipe_controls(doc);
            doc.recipe_ui.status.set_text(&error);
            return;
        }
    };
    *doc.recipe_library.borrow_mut() = library.clone();
    doc.recipe_library_ready.set(true);
    let selected = doc.recipe_ui.picker.selected() as usize;
    let names: Vec<&str> = library
        .recipes
        .iter()
        .map(|recipe| recipe.name.as_str())
        .collect();
    doc.recipe_ui
        .picker
        .set_model(Some(&gtk::StringList::new(&names)));
    if !library.recipes.is_empty() {
        doc.recipe_ui
            .picker
            .set_selected(selected.min(library.recipes.len() - 1) as u32);
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let index = doc.recipe_ui.picker.selected() as usize;
    let Some(recipe) = library.recipes.get(index).cloned() else {
        i18n::label(&doc.recipe_ui.status, "No recipe selected");
        return;
    };
    let has_transform = recipe
        .steps
        .iter()
        .any(|step| step.kind == RecipeStepKind::Transform);
    let capture = match recipe_capture(&tab, has_transform) {
        Ok(capture) => capture,
        Err(error) => {
            doc.recipe_ui.status.set_text(&error);
            return;
        }
    };
    let source = RecipeSource {
        document: capture.document.clone(),
        start: capture.start,
        end: capture.end,
        explicit_selection: capture.explicit_selection,
    };
    let run = match RecipeRun::start(&recipe) {
        Ok(run) => run,
        Err(error) => {
            doc.recipe_ui.status.set_text(&error);
            return;
        }
    };
    let session = RecipeSession {
        recipe,
        run,
        target: TabTarget::new(&tab),
        source,
    };
    let run_id = session.run.id.clone();
    *doc.recipe_session.borrow_mut() = Some(session);
    render_recipe(doc);
    start_recipe_step(doc, &run_id);
}

fn stop_recipe(doc: &Rc<EditorDoc>) {
    let Some(session) = doc.recipe_session.borrow().clone() else {
        return;
    };
    if !matches!(
        session.run.status,
        RecipeRunStatus::Running | RecipeRunStatus::AwaitingApproval
    ) {
        return;
    }
    if let Some(tab) = tab_by_id(doc, session.target.id) {
        cancel_pending_request(doc, &tab);
        let recipe_proposal = tab.proposal.borrow().as_ref().and_then(|pending| {
            pending
                .recipe
                .as_ref()
                .and_then(|recipe| (recipe.run_id == session.run.id).then(|| recipe.clone()))
        });
        if recipe_proposal.is_some() {
            drop_proposal(doc, &tab, Outcome::Rejected);
        }
    }
    if let Some(current) = doc.recipe_session.borrow_mut().as_mut()
        && current.run.id == session.run.id
    {
        if current.run.status == RecipeRunStatus::AwaitingApproval {
            let _ = current.run.reject();
        } else {
            let _ = current.run.fail();
        }
        current.run.status = RecipeRunStatus::Stopped;
    }
    render_recipe(doc);
}

fn recipe_rule_summary(report: &contracts::ContractReport) -> String {
    report
        .rules
        .iter()
        .map(|rule| {
            let args: Vec<(&str, &str)> = rule
                .detail_args
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            format!("{}: {}", rule.label, i18n::t_fmt(&rule.detail, &args))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fail_recipe(doc: &Rc<EditorDoc>, run_id: &str, error: &str) {
    if let Some(session) = doc.recipe_session.borrow_mut().as_mut()
        && session.run.id == run_id
    {
        let _ = session.run.fail();
    }
    render_recipe(doc);
    doc.recipe_ui.status.set_text(error);
}

fn complete_recipe_read_only(doc: &Rc<EditorDoc>, run_id: &str, step_id: &str, text: String) {
    let next = {
        let mut slot = doc.recipe_session.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return;
        };
        if session.run.id != run_id || session.run.status != RecipeRunStatus::Running {
            return;
        }
        match session
            .run
            .complete_read_only(&session.recipe, step_id, text)
        {
            Ok(next) => next,
            Err(error) => {
                let _ = session.run.fail();
                drop(slot);
                render_recipe(doc);
                doc.recipe_ui.status.set_text(&error);
                return;
            }
        }
    };
    render_recipe(doc);
    if next.is_some() {
        start_recipe_step(doc, run_id);
    }
}

fn recipe_role_for_step(step: &RecipeStep) -> Result<Option<CritiqueRole>, String> {
    match step.kind {
        RecipeStepKind::Critique | RecipeStepKind::Structure => step.role().map(Some),
        _ => Ok(None),
    }
}

fn recipe_selections_for_step(
    doc: &EditorDoc,
    tab: &Tab,
    step: &RecipeStep,
    freeze: Vec<String>,
) -> Result<PromptSelections, String> {
    let mut selections = round_selections(doc, tab.id);
    selections.freeze = freeze;
    if step.kind == RecipeStepKind::Transform {
        let contract = step.contract()?;
        selections.contract =
            Some(contract.with_budget(contracts::change_budget_at(doc.budget.get())));
    }
    Ok(selections)
}

fn recipe_request_snapshot(
    capture: RecipeCapture,
    selections: PromptSelections,
    role: Option<CritiqueRole>,
    model: String,
) -> RecipeRequestSnapshot {
    let RecipeCapture {
        document,
        original_source,
        source,
        start,
        end,
        before,
        after,
        freeze,
        protected_passages,
        explicit_selection: _,
    } = capture;
    RecipeRequestSnapshot {
        document,
        original_source,
        source,
        start,
        end,
        before,
        after,
        freeze,
        protected_passages,
        selections,
        role,
        model,
    }
}

/// Re-read the current editor state and require the complete request identity,
/// not just the full document text. This is the recipe counterpart of the
/// AW-B03 critique snapshot guard and also covers transformation contracts.
fn recipe_snapshot_matches(
    doc: &EditorDoc,
    tab: &Tab,
    session: &RecipeSession,
    step: &RecipeStep,
    snapshot: &RecipeRequestSnapshot,
) -> bool {
    let content = buffer_text(&tab.buffer);
    let Ok(current_config) = config_for_recipe_step(step) else {
        return false;
    };
    if snapshot.document != content || snapshot.model != current_config.model {
        return false;
    }
    let expected_role = match recipe_role_for_step(step) {
        Ok(role) => role,
        Err(_) => return false,
    };
    if snapshot.role != expected_role {
        return false;
    }
    let Ok(capture) =
        recipe_capture_for_session(tab, session, step.kind == RecipeStepKind::Transform)
    else {
        return false;
    };
    if capture.document != snapshot.document
        || capture.original_source != snapshot.original_source
        || capture.source != snapshot.source
        || capture.start != snapshot.start
        || capture.end != snapshot.end
        || capture.before != snapshot.before
        || capture.after != snapshot.after
        || capture.freeze != snapshot.freeze
        || capture.protected_passages != snapshot.protected_passages
    {
        return false;
    }
    let Ok(current_selections) = recipe_selections_for_step(doc, tab, step, capture.freeze.clone())
    else {
        return false;
    };
    snapshot.selections == current_selections
}

fn launch_recipe_critique(
    doc: &Rc<EditorDoc>,
    session: RecipeSession,
    step: RecipeStep,
    tab: &Rc<Tab>,
) {
    let capture = match recipe_capture_for_session(tab, &session, false) {
        Ok(capture) => capture,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let role = match recipe_role_for_step(&step) {
        Ok(Some(role)) => role,
        Ok(None) => {
            fail_recipe(doc, &session.run.id, "The recipe critique step has no role");
            return;
        }
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let selections = match recipe_selections_for_step(doc, tab, &step, capture.freeze.clone()) {
        Ok(selections) => selections,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let config = match config_for_recipe_step(&step) {
        Ok(config) => config,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let model = config.model.clone();
    let source = capture.source.clone();
    let snapshot = recipe_request_snapshot(capture, selections.clone(), Some(role), model);
    let instruction = format!("Recipe critique — {}", step.id);
    let target = session.target.clone();
    let run_id = session.run.id.clone();
    let step_id = step.id.clone();
    doc.inflight.set(true);
    doc.propose_button.set_sensitive(false);
    refresh_ai_controls(doc);
    let inspector = begin_request_round(doc, tab);
    let generation = tab.request_generation.get();
    doc.instruct_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    let tx = doc.recipe_tx.clone();
    relm4::spawn(async move {
        let outcome =
            ai::send_critique_with_inspector(&config, &selections, role, &source, inspector)
                .await
                .map(RecipeStepOutput::Report);
        let _ = tx.send(RecipeMsg {
            outcome,
            run_id,
            step_id,
            generation,
            target,
            snapshot,
            instruction,
        });
    });
}

fn launch_recipe_transform(
    doc: &Rc<EditorDoc>,
    session: RecipeSession,
    step: RecipeStep,
    tab: &Rc<Tab>,
) {
    let capture = match recipe_capture_for_session(tab, &session, true) {
        Ok(capture) => capture,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let selections = match recipe_selections_for_step(doc, tab, &step, capture.freeze.clone()) {
        Ok(selections) => selections,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let config = match config_for_recipe_step(&step) {
        Ok(config) => config,
        Err(error) => {
            fail_recipe(doc, &session.run.id, &error);
            return;
        }
    };
    let model = config.model.clone();
    let instruction = step.instruction.clone();
    let source = capture.source.clone();
    let before = capture.before.clone();
    let after = capture.after.clone();
    let snapshot = recipe_request_snapshot(capture, selections.clone(), None, model);
    let target = session.target.clone();
    let run_id = session.run.id.clone();
    let step_id = step.id.clone();
    doc.inflight.set(true);
    doc.propose_button.set_sensitive(false);
    refresh_ai_controls(doc);
    let inspector = begin_request_round(doc, tab);
    let generation = tab.request_generation.get();
    doc.instruct_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    let tx = doc.recipe_tx.clone();
    relm4::spawn(async move {
        let outcome = ai::propose_edit_stream_with_inspector(
            &config,
            &selections,
            ai::EditRound::new(&source, &before, &after, &instruction),
            None,
            inspector,
        )
        .await
        .map(RecipeStepOutput::Proposal);
        let _ = tx.send(RecipeMsg {
            outcome,
            run_id,
            step_id,
            generation,
            target,
            snapshot,
            instruction,
        });
    });
}

fn start_recipe_step(doc: &Rc<EditorDoc>, run_id: &str) {
    let Some(session) = doc.recipe_session.borrow().clone() else {
        return;
    };
    if session.run.id != run_id || session.run.status != RecipeRunStatus::Running {
        return;
    }
    if editor_flow_busy(doc) || doc.instruct_round.get().is_some() {
        fail_recipe(doc, run_id, "Another AI flow is active");
        return;
    }
    let Some(step) = session.run.current_step(&session.recipe).cloned() else {
        return;
    };
    let Some(tab) = tab_by_id(doc, session.target.id) else {
        fail_recipe(doc, run_id, "The recipe source tab is closed");
        return;
    };
    match step.kind {
        RecipeStepKind::Critique | RecipeStepKind::Structure => {
            launch_recipe_critique(doc, session, step, &tab);
        }
        RecipeStepKind::Transform => launch_recipe_transform(doc, session, step, &tab),
        RecipeStepKind::ProtectedSpans => {
            let capture = match recipe_capture_for_session(
                &tab,
                &session,
                session
                    .recipe
                    .steps
                    .iter()
                    .any(|step| step.kind == RecipeStepKind::Transform),
            ) {
                Ok(capture) => capture,
                Err(error) => {
                    fail_recipe(doc, run_id, &error);
                    return;
                }
            };
            let passages = recipe_step_passages(&step, &capture);
            match recipes::validate_protected_passages(
                &step.id,
                &capture.original_source,
                &capture.original_source,
                &passages,
            ) {
                Ok(report) => {
                    complete_recipe_read_only(doc, run_id, &step.id, recipe_rule_summary(&report))
                }
                Err(error) => fail_recipe(doc, run_id, &error),
            }
        }
        RecipeStepKind::DiffReport => complete_recipe_read_only(
            doc,
            run_id,
            &step.id,
            i18n::msgid("No proposal pending").to_string(),
        ),
    }
}

fn handle_recipe_proposal(
    doc: &Rc<EditorDoc>,
    tab: &Rc<Tab>,
    mut session: RecipeSession,
    context: RecipeProposalContext,
) {
    let RecipeProposalContext {
        step_id,
        mut proposal,
        snapshot,
        instruction,
    } = context;
    let contract = snapshot.selections.contract.clone();
    let RecipeRequestSnapshot {
        document,
        original_source,
        source,
        start,
        end,
        protected_passages,
        model,
        ..
    } = snapshot;
    if buffer_text(&tab.buffer) != document {
        fail_recipe(
            doc,
            &session.run.id,
            "The recipe source changed — try again",
        );
        return;
    }
    let followups = recipes::proposal_followups(&session.recipe, session.run.step_index);
    let mut reports = Vec::new();
    for followup in followups {
        match followup.kind {
            RecipeStepKind::ProtectedSpans => {
                let passages = if followup.passages.is_empty() {
                    protected_passages.clone()
                } else {
                    followup.passages.clone()
                };
                let protected = match recipes::validate_protected_passages(
                    &followup.id,
                    &original_source,
                    &proposal.replacement,
                    &passages,
                ) {
                    Ok(report) => report,
                    Err(error) => {
                        fail_recipe(doc, &session.run.id, &error);
                        return;
                    }
                };
                let summary = recipe_rule_summary(&protected);
                if let Some(existing) = proposal.contract_report.as_mut() {
                    existing.rules.extend(protected.rules);
                } else {
                    proposal.contract_report = Some(protected);
                }
                reports.push(recipes::RecipeReport {
                    step_id: followup.id,
                    kind: followup.kind,
                    text: summary,
                });
            }
            RecipeStepKind::DiffReport => reports.push(recipes::RecipeReport {
                step_id: followup.id,
                kind: followup.kind,
                text: i18n::msgid("Diff and validation report ready for review").to_string(),
            }),
            _ => {}
        }
    }
    if let Err(error) = session
        .run
        .await_proposal(&session.recipe, &step_id, reports)
    {
        fail_recipe(doc, &session.run.id, &error);
        return;
    }
    let review = diff_review::DiffReview::new(&source, &proposal.replacement);
    let pending = PendingProposal {
        id: uuid::Uuid::new_v4().to_string(),
        contract,
        proposal,
        review,
        start,
        end,
        original_source,
        recipe: Some(RecipeProposal {
            run_id: session.run.id.clone(),
            step_id,
            tab_id: tab.id,
            protected_passages,
        }),
        instruction,
        model,
        thread_key: tab_history_key(tab),
        scope: history::Scope::Selection,
        graph_parents: Vec::new(),
    };
    if let Some(old) = tab.proposal.borrow_mut().take() {
        record_pending(doc, &old, Outcome::Unanswered);
    }
    *doc.recipe_session.borrow_mut() = Some(session.clone());
    *tab.proposal.borrow_mut() = Some(pending.clone());
    if current_tab(doc).is_some_and(|current| current.id == tab.id) {
        render_diff(doc, &pending);
        doc.diff_panel.set_visible(true);
        refresh_panel_signal(doc);
    }
    render_recipe(doc);
}

fn handle_recipe_result(doc: &Rc<EditorDoc>, msg: RecipeMsg) {
    let RecipeMsg {
        outcome,
        run_id,
        step_id,
        generation,
        target,
        snapshot,
        instruction,
    } = msg;
    let route = route_request_result(
        &doc.instruct_round,
        &target,
        generation,
        current_tab(doc).map(|tab| tab.id),
    );
    let current_round = route.complete_round;
    finish_request_round(doc, &target, generation);
    if current_round {
        doc.inflight.set(false);
        doc.propose_button.set_sensitive(true);
        refresh_current_instruct_bar_state(doc);
        refresh_ai_controls(doc);
    }
    if !current_round {
        fail_recipe(doc, &run_id, "The recipe step is stale");
        return;
    }
    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
        fail_recipe(doc, &run_id, "Request cancelled before sending.");
        return;
    }
    let Some(tab) = tab_by_id(doc, target.id) else {
        fail_recipe(doc, &run_id, "The recipe source tab is closed");
        return;
    };
    let Some(session) = recipe_session_for_result(doc, &run_id, &step_id) else {
        return;
    };
    let Some(step) = session.run.current_step(&session.recipe).cloned() else {
        fail_recipe(doc, &run_id, "The recipe step is already complete");
        return;
    };
    if !recipe_snapshot_matches(doc, &tab, &session, &step, &snapshot) {
        fail_recipe(
            doc,
            &run_id,
            "The recipe request snapshot changed — try again",
        );
        return;
    }
    let model = snapshot.model.clone();
    match outcome {
        Ok(RecipeStepOutput::Report(text)) => {
            complete_recipe_read_only(doc, &run_id, &step_id, text);
        }
        Ok(RecipeStepOutput::Proposal(proposal)) => handle_recipe_proposal(
            doc,
            &tab,
            session,
            RecipeProposalContext {
                step_id,
                proposal,
                snapshot,
                instruction,
            },
        ),
        Err(error) => {
            fail_recipe(doc, &run_id, &error);
            let mut turn = history::pending_turn(history::Scope::Selection, &instruction, &model);
            history::set_error(&mut turn, &error);
            record_turn(doc, &tab_history_key(&tab), turn);
        }
    }
}

/// Called by the common proposal-resolution funnel. A whole Accept and a
/// validated granular Apply both advance the recipe; rejection, cancellation
/// and staleness stop it instead of continuing with a later model step.
fn finish_recipe_proposal(
    doc: &Rc<EditorDoc>,
    pending: &PendingProposal,
    outcome: Outcome,
    applied: Option<&ai::EditProposal>,
) {
    let Some(proposal) = pending.recipe.as_ref() else {
        return;
    };
    let (next, run_id) = {
        let mut slot = doc.recipe_session.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return;
        };
        if !recipe_approval_matches(&session.run, &session.target, proposal) {
            return;
        }
        let recipe = session.recipe.clone();
        let next = match outcome {
            Outcome::Accepted => session.run.approve(&recipe),
            Outcome::PartiallyAccepted => (|| {
                let applied = applied
                    .ok_or_else(|| "A partial recipe Apply has no applied proposal".to_string())?;
                let followups = recipes::proposal_followups(&recipe, session.run.step_index);
                let (_report, reports) = recipes::validate_approved_subset(
                    pending.contract.as_ref(),
                    &pending.review.old,
                    &applied.replacement,
                    &followups,
                    &proposal.protected_passages,
                )?;
                session
                    .run
                    .replace_proposal_reports(&recipe, &proposal.step_id, reports)?;
                session.run.approve(&recipe)
            })(),
            _ => {
                let _ = session.run.reject();
                Ok(None)
            }
        };
        let next = match next {
            Ok(next) => next,
            Err(error) => {
                let _ = session.run.fail();
                drop(slot);
                render_recipe(doc);
                doc.recipe_ui.status.set_text(&error);
                return;
            }
        };
        (next, session.run.id.clone())
    };
    render_recipe(doc);
    if next.is_some() {
        start_recipe_step(doc, &run_id);
    }
}

// ---------------------------------------------------------------------------
// AW-B03 — read-only multi-role critique and deterministic findings
// ---------------------------------------------------------------------------

fn critique_kind_msgid(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::UnsupportedClaim => i18n::msgid("Unsupported claim (heuristic)"),
        FindingKind::Cliche => i18n::msgid("Cliché (heuristic)"),
        FindingKind::Taboo => i18n::msgid("Configured taboo phrase (heuristic)"),
        FindingKind::PassiveEvasion => i18n::msgid("Passive evasion (heuristic)"),
    }
}

fn critique_reason_msgid(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::UnsupportedClaim => i18n::msgid(
            "Heuristic: an unspecified authority or asserted proof without identified evidence.",
        ),
        FindingKind::Cliche => {
            i18n::msgid("Heuristic: a fixed cliché phrase; consider more concrete wording.")
        }
        FindingKind::Taboo => i18n::msgid("Heuristic: configured taboo phrase."),
        FindingKind::PassiveEvasion => i18n::msgid(
            "Heuristic: an agentless or passive construction may obscure responsibility.",
        ),
    }
}

fn critique_suggestion_msgid(kind: FindingKind) -> Option<&'static str> {
    match kind {
        FindingKind::UnsupportedClaim => {
            Some(i18n::msgid("Identify the evidence or qualify the claim."))
        }
        FindingKind::Cliche => Some(i18n::msgid(
            "Replace the phrase with a specific observation.",
        )),
        FindingKind::PassiveEvasion => Some(i18n::msgid(
            "Name the agent and prefer an active construction when accurate.",
        )),
        FindingKind::Taboo => None,
    }
}

fn set_critique_status(doc: &EditorDoc, msgid: &str, error: bool) {
    let status = &doc.critique_ui.status;
    i18n::label(status, msgid);
    status.set_visible(!msgid.is_empty());
    status.remove_css_class("error");
    if error {
        status.add_css_class("error");
    }
}

fn clear_critique_tags(tab: &Tab) {
    let start = tab.buffer.start_iter();
    let end = tab.buffer.end_iter();
    for kind in CRITIQUE_TAGS {
        tab.buffer
            .remove_tag_by_name(critique_tag_name(kind), &start, &end);
    }
}

fn ensure_critique_tags(doc: &EditorDoc, tab: &Tab) {
    let table = tab.buffer.tag_table();
    let accent = search_accent(doc);
    for kind in CRITIQUE_TAGS {
        let name = critique_tag_name(kind);
        if table.lookup(name).is_none() {
            let tag = gtk::TextTag::builder()
                .name(name)
                .background_rgba(&accent.with_alpha(0.2))
                .build();
            tag.set_priority(7);
            table.add(&tag);
        }
    }
}

fn apply_critique_tags(doc: &EditorDoc, tab: &Tab, findings: &[critique::Finding]) {
    ensure_critique_tags(doc, tab);
    clear_critique_tags(tab);
    let char_len = tab.buffer.end_iter().offset() as usize;
    for finding in findings {
        if finding.start >= finding.end || finding.end > char_len {
            continue;
        }
        let start = tab.buffer.iter_at_offset(finding.start as i32);
        let end = tab.buffer.iter_at_offset(finding.end as i32);
        tab.buffer
            .apply_tag_by_name(critique_tag_name(finding.kind), &start, &end);
    }
}

fn critique_report_text(tab: &Tab) -> String {
    let findings = tab.critique_findings.borrow();
    let answer = tab.critique_answer.borrow();
    let mut parts = Vec::new();
    if !findings.is_empty() {
        parts.push(i18n::msg("Heuristic findings"));
        for finding in findings.iter() {
            parts.push(format!(
                "[{}] {}",
                i18n::tr(critique_kind_msgid(finding.kind)),
                finding.excerpt
            ));
            parts.push(i18n::tr(critique_reason_msgid(finding.kind)));
            if let Some(reason) = &finding.configured_reason {
                parts.push(i18n::t_fmt(
                    "Configured reason: {reason}",
                    &[("reason", reason.as_str())],
                ));
            }
            if let Some(msgid) = critique_suggestion_msgid(finding.kind) {
                parts.push(i18n::tr(msgid));
            } else if let Some(replacement) = &finding.suggestion {
                parts.push(i18n::t_fmt(
                    "Suggested replacement: {replacement}",
                    &[("replacement", replacement.as_str())],
                ));
            }
        }
    }
    if !answer.trim().is_empty() {
        parts.push(i18n::msg("Model critique"));
        parts.push(answer.clone());
    }
    if parts.is_empty() {
        if tab.critique_scan_done.get() {
            i18n::msg("No heuristic findings")
        } else {
            i18n::msg("No critique report yet.")
        }
    } else {
        parts.join("\n")
    }
}

fn render_critique_for_tab(doc: &EditorDoc, tab: Option<&Tab>) {
    let Some(tab) = tab else {
        doc.critique_ui.report.buffer().set_text("");
        return;
    };
    doc.critique_ui
        .report
        .buffer()
        .set_text(&critique_report_text(tab));
}

fn critique_state_present(tab: &Tab) -> bool {
    !tab.critique_findings.borrow().is_empty()
        || !tab.critique_answer.borrow().is_empty()
        || tab.critique_scan_done.get()
        || tab.critique_request.borrow().is_some()
}

fn clear_critique_state(doc: &Rc<EditorDoc>, tab: &Tab) {
    clear_critique_tags(tab);
    tab.critique_findings.borrow_mut().clear();
    tab.critique_answer.borrow_mut().clear();
    tab.critique_scan_done.set(false);
    tab.critique_request.borrow_mut().take();
    if current_tab(doc).is_some_and(|current| current.id == tab.id) {
        render_critique_for_tab(doc, Some(tab));
    }
}

fn editor_flow_busy(doc: &EditorDoc) -> bool {
    doc.inflight.get() || doc.plan_busy.get() || doc.tournament_busy.get()
}

fn editor_ai_busy(doc: &EditorDoc) -> bool {
    editor_flow_busy(doc) || recipe_session_active(doc)
}

fn refresh_critique_controls(doc: &EditorDoc) {
    let busy = editor_ai_busy(doc);
    doc.critique_ui.scan.set_sensitive(!busy);
    doc.critique_ui.ask.set_sensitive(!busy);
}

/// Every editor AI flow shares one busy state. Refresh all surfaces together
/// so a tournament or plan round cannot leave Critique/variants clickable.
fn refresh_ai_controls(doc: &EditorDoc) {
    let busy = editor_ai_busy(doc);
    doc.replace_button.set_sensitive(!busy);
    doc.replace_all_button.set_sensitive(!busy);
    doc.tone_detect.set_sensitive(!busy);
    doc.styleguide_suggest.set_sensitive(!busy);
    refresh_critique_controls(doc);
    refresh_variant_busy_state(doc);
    refresh_tournament_controls(doc);
    refresh_plan_busy_controls(doc);
    refresh_recipe_controls(doc);
    refresh_rationale_controls(doc);
}

/// The source is a spanning selection when one exists, otherwise the whole
/// document. Offsets remain in GTK's character domain until the report is
/// painted; the deterministic scan uses the raw source so excluded passages
/// cannot hide a local finding.
fn critique_source_range(tab: &Tab) -> Option<(usize, usize, String)> {
    let content = buffer_text(&tab.buffer);
    let chars: Vec<char> = content.chars().collect();
    let (start, end) = tab
        .buffer
        .selection_bounds()
        .map(|(start, end)| (start.offset() as usize, end.offset() as usize))
        .filter(|(start, end)| end > start)
        .unwrap_or((0, chars.len()));
    if end > chars.len() || start > end {
        return None;
    }
    Some((start, end, chars[start..end].iter().collect()))
}

fn run_critique_scan(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some((base, _, source)) = critique_source_range(&tab) else {
        set_critique_status(doc, "The source changed — scan again", true);
        return;
    };
    let taboo = match profiles::list_taboo() {
        Ok(entries) => entries,
        Err(error) => {
            set_critique_status(doc, &error, true);
            return;
        }
    };
    let mut findings = critique::finding_report(&source, &taboo);
    for finding in &mut findings {
        finding.start += base;
        finding.end += base;
    }
    tab.critique_answer.borrow_mut().clear();
    tab.critique_scan_done.set(true);
    *tab.critique_findings.borrow_mut() = findings.clone();
    apply_critique_tags(doc, &tab, &findings);
    render_critique_for_tab(doc, Some(&tab));
    if findings.is_empty() {
        set_critique_status(doc, "No heuristic findings", false);
    } else {
        set_critique_status(doc, "Findings marked in the editor", false);
    }
}

fn current_critique_role(doc: &EditorDoc) -> CritiqueRole {
    CritiqueRole::ALL
        .get(doc.critique_role.get())
        .copied()
        .unwrap_or(CritiqueRole::SkepticalReader)
}

fn critique_request_context(
    doc: &EditorDoc,
    tab: &Tab,
    start: usize,
    end: usize,
    content: &str,
) -> Result<(String, PromptSelections), String> {
    let tags = context_tags_from_buffer(&tab.buffer);
    let (source, freeze) = if start == 0 && end == content.chars().count() {
        let projected = tags.project(content)?;
        (projected.text, projected.freeze)
    } else {
        let projected =
            tags.project_selection(content, crate::context::TextSpan::new(start, end))?;
        (projected.selection, projected.freeze)
    };
    let mut selections = round_selections(doc, tab.id);
    selections.freeze = freeze;
    Ok((source, selections))
}

fn run_critique_request(doc: &Rc<EditorDoc>, tx: &std::sync::mpsc::Sender<CritiqueMsg>) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some((start, end, _)) = critique_source_range(&tab) else {
        set_critique_status(doc, "The source changed — try again", true);
        return;
    };
    let content = buffer_text(&tab.buffer);
    let (source, selections) = match critique_request_context(doc, &tab, start, end, &content) {
        Ok(context) => context,
        Err(error) => {
            set_critique_status(doc, &error, true);
            return;
        }
    };
    let role = current_critique_role(doc);
    let instruction = format!("Critique — {}", role.name());
    let config = match config_for_step(WorkflowStep::Critique) {
        Ok(config) => config,
        Err(error) => {
            set_critique_status(doc, &error, true);
            return;
        }
    };
    let model = config.model.clone();
    let target = TabTarget::new(&tab);
    clear_critique_state(doc, &tab);
    *tab.critique_request.borrow_mut() = Some(critique::CritiqueRequestSnapshot {
        document: content.clone(),
        start,
        end,
        role,
        selections: selections.clone(),
        model: model.clone(),
    });
    doc.inflight.set(true);
    refresh_ai_controls(doc);
    set_critique_status(doc, "Asking the critic…", false);
    let inspector = begin_request_round(doc, &tab);
    let generation = tab.request_generation.get();
    doc.instruct_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    let tx = tx.clone();
    relm4::spawn(async move {
        let outcome =
            ai::send_critique_with_inspector(&config, &selections, role, &source, inspector).await;
        let _ = tx.send(CritiqueMsg {
            outcome,
            generation,
            target,
            instruction,
            model,
        });
    });
}

fn handle_critique_result(doc: &Rc<EditorDoc>, msg: CritiqueMsg) {
    let CritiqueMsg {
        outcome,
        generation,
        target,
        instruction,
        model,
    } = msg;
    let route = route_request_result(
        &doc.instruct_round,
        &target,
        generation,
        current_tab(doc).map(|tab| tab.id),
    );
    let current_round = route.complete_round;
    let current_target = route.land_on_current_tab;
    finish_request_round(doc, &target, generation);
    if current_round {
        doc.inflight.set(false);
        doc.propose_button.set_sensitive(true);
        refresh_current_instruct_bar_state(doc);
        refresh_ai_controls(doc);
    }
    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
        if current_round && current_target {
            set_critique_status(doc, "Request cancelled before sending.", false);
        }
        return;
    }
    if !current_round {
        eprintln!("[re-gestalt] editor: stale critique result for {instruction} ({model})");
        return;
    }
    let Some(tab) = tab_by_id(doc, target.id) else {
        eprintln!("[re-gestalt] editor: critique result for a closed tab");
        return;
    };
    let snapshot = tab.critique_request.borrow().clone();
    let snapshot_matches = snapshot.as_ref().is_some_and(|snapshot| {
        let content = buffer_text(&tab.buffer);
        if snapshot.document != content
            || !critique_source_range(&tab)
                .is_some_and(|(start, end, _)| start == snapshot.start && end == snapshot.end)
        {
            return false;
        }
        let current_role = current_critique_role(doc);
        let Ok(current_config) = config_for_step(WorkflowStep::Critique) else {
            return false;
        };
        let current_model = current_config.model;
        match critique_request_context(doc, &tab, snapshot.start, snapshot.end, &content) {
            Ok((_, current_selections)) => snapshot.matches(
                &content,
                snapshot.start,
                snapshot.end,
                current_role,
                &current_selections,
                &current_model,
            ),
            Err(_) => false,
        }
    });
    tab.critique_request.borrow_mut().take();
    if !snapshot_matches {
        if current_target {
            set_critique_status(doc, "The request snapshot changed — try again", true);
        }
        return;
    }
    match outcome {
        Ok(answer) => {
            *tab.critique_answer.borrow_mut() = answer;
            if current_target {
                render_critique_for_tab(doc, Some(&tab));
                set_critique_status(doc, "Critique report ready", false);
            }
        }
        Err(error) => {
            eprintln!("[re-gestalt] editor: critique failed: {error}");
            if current_target {
                set_critique_status(doc, &error, true);
            }
        }
    }
}

/// Register the bundled Lucide icons with GTK's icon theme. The boolean is
/// false when the resource bundle or a display is unavailable.
fn register_lucide_icons() -> bool {
    static RESOURCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let available = *RESOURCE
        .get_or_init(|| gtk::gio::resources_register_include!("re-gestalt.gresource").is_ok());
    if !available {
        return false;
    }

    static ICON_PATH: std::sync::Once = std::sync::Once::new();
    let Some(display) = gtk::gdk::Display::default() else {
        return false;
    };
    ICON_PATH.call_once(|| {
        gtk::IconTheme::for_display(&display).add_resource_path("/com/gestalt/re/icons");
    });
    true
}

fn build_critique_ui(doc: &Rc<EditorDoc>) {
    let ui = &doc.critique_ui;
    i18n::toggle(&ui.toggle, "Critique");
    i18n::tooltip(&ui.toggle, "Read-only role critique and heuristic findings");
    ui.section.set_margin_start(12);
    ui.section.set_margin_end(12);
    ui.section.set_margin_bottom(8);
    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Critique role");
    heading.set_xalign(0.0);
    heading.add_css_class("heading");
    ui.section.append(&heading);
    let role_msgs: Vec<&'static str> = CritiqueRole::ALL.iter().map(|role| role.name()).collect();
    let role_state = doc.critique_role.clone();
    let pick = Rc::new(move |index: usize| role_state.set(index)) as Rc<dyn Fn(usize)>;
    add_toggle_group(&ui.section, &role_msgs, doc.critique_role.get(), pick);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let (scan_icon, ask_icon, clear_icon) = if register_lucide_icons() {
        (
            "re-gestalt-scan-search-symbolic",
            "re-gestalt-message-square-text-symbolic",
            "re-gestalt-eraser-symbolic",
        )
    } else {
        (
            "system-search-symbolic",
            "chat-message-new-symbolic",
            "edit-clear-symbolic",
        )
    };
    ui.scan.set_icon_name(scan_icon);
    ui.ask.set_icon_name(ask_icon);
    ui.clear.set_icon_name(clear_icon);
    i18n::tooltip(&ui.scan, "Scan for findings");
    i18n::tooltip(&ui.ask, "Ask critic");
    i18n::tooltip(&ui.clear, "Clear critique report");
    actions.append(&ui.scan);
    actions.append(&ui.ask);
    actions.append(&ui.clear);
    ui.status.set_wrap(true);
    ui.status.set_xalign(0.0);
    ui.status.add_css_class("dim-label");
    ui.status.set_visible(false);
    ui.section.append(&ui.status);
    ui.report.set_editable(false);
    ui.report.set_cursor_visible(false);
    ui.report.set_wrap_mode(gtk::WrapMode::WordChar);
    ui.report.set_left_margin(8);
    ui.report.set_right_margin(8);
    ui.report.set_top_margin(8);
    ui.report.set_bottom_margin(8);
    ui.report_scroll
        .set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    ui.report_scroll.set_min_content_height(80);
    ui.report_scroll.set_max_content_height(240);
    ui.report_scroll.set_child(Some(&ui.report));
    ui.section.append(&ui.report_scroll);
    ui.section.append(&actions);
    ui.section.set_visible(false);

    {
        let doc_for_scan = doc.clone();
        ui.scan
            .connect_clicked(move |_| run_critique_scan(&doc_for_scan));
    }
    {
        let doc_for_clear = doc.clone();
        ui.clear.connect_clicked(move |_| {
            if let Some(tab) = current_tab(&doc_for_clear) {
                clear_critique_state(&doc_for_clear, &tab);
                set_critique_status(&doc_for_clear, "", false);
            }
        });
    }
    {
        let doc_for_toggle = doc.clone();
        ui.toggle.connect_toggled(move |toggle| {
            doc_for_toggle
                .critique_ui
                .section
                .set_visible(toggle.is_active());
            if toggle.is_active() {
                reveal_panel(&doc_for_toggle);
                render_critique_for_tab(&doc_for_toggle, current_tab(&doc_for_toggle).as_deref());
            }
        });
    }
    refresh_critique_controls(doc);
}

/// The window title: the file name (never the directory) + the dirty
/// marker, "Untitled" without a target. Pure + unit-tested — the title is
/// the dirty marker's visible surface.
#[cfg(test)] // the shipped path is `apply_editor_title` (registry + template)
fn editor_title(path: Option<&str>, dirty: bool) -> String {
    let name = match path {
        Some(p) => file_name(p),
        None => i18n::tr("Untitled"),
    };
    if dirty {
        i18n::t_fmt(
            "{name} \u{2022} \u{2014} re.gestalt Editor",
            &[("name", name.as_str())],
        )
    } else {
        i18n::t_fmt(
            "{name} \u{2014} re.gestalt Editor",
            &[("name", name.as_str())],
        )
    }
}

/// The window title registered as a msgid template: the file name
/// is data, the "Untitled"/suffix words translate and re-render live.
fn apply_editor_title(doc: &EditorDoc, path: Option<&str>, dirty: bool) {
    match (path, dirty) {
        (None, true) => {
            i18n::window_title(
                &doc.window,
                "Untitled \u{2022} \u{2014} re.gestalt Editor",
                &[],
            );
        }
        (None, false) => {
            i18n::window_title(&doc.window, "Untitled \u{2014} re.gestalt Editor", &[]);
        }
        (Some(p), true) => i18n::window_title(
            &doc.window,
            "{name} \u{2022} \u{2014} re.gestalt Editor",
            &[("name", file_name(p).as_str())],
        ),
        (Some(p), false) => i18n::window_title(
            &doc.window,
            "{name} \u{2014} re.gestalt Editor",
            &[("name", file_name(p).as_str())],
        ),
    }
}

/// Save-target decision: a known path writes directly, none goes through
/// the save-as chooser (pure, unit-tested).
enum SaveTarget<'a> {
    Write(&'a str),
    SaveAs,
}

fn save_target(path: Option<&str>) -> SaveTarget<'_> {
    match path {
        Some(p) => SaveTarget::Write(p),
        None => SaveTarget::SaveAs,
    }
}

/// The discard guard (the `confirmDiscard` contract): every path
/// that would drop unsaved text asks first — "Discard unsaved changes?".
/// Cancel (and Escape via close_response) stays; Discard runs `on_yes`.
/// Clean buffers never ask.
fn confirm_discard(parent: &adw::ApplicationWindow, dirty: bool, on_yes: impl FnOnce() + 'static) {
    if !dirty {
        on_yes();
        return;
    }
    let dlg = adw::AlertDialog::new(None, None);
    i18n::dialog_heading(
        &dlg,
        "Discard unsaved changes?",
        &[
            i18n::resp("cancel", "Cancel"),
            i18n::resp("discard", "Discard"),
        ],
    );
    dlg.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    dlg.set_default_response(Some("discard"));
    dlg.set_close_response("cancel");
    // The signal handler is an Fn — the FnOnce action rides a Cell
    // (take = exactly one outcome, the chooser pattern).
    let on_yes = std::cell::Cell::new(Some(on_yes));
    dlg.connect_response(None, move |_dlg, response| {
        if response == "discard"
            && let Some(action) = on_yes.take()
        {
            action();
        }
    });
    dlg.present(Some(parent));
}

/// The honest failure surface for I/O errors (the dialog shape:
/// heading + body naming the reason — never silent).
fn present_error(parent: &adw::ApplicationWindow, heading: &str, body: &str) {
    eprintln!("[re-gestalt] editor: {heading}: {body}");
    let dlg = adw::AlertDialog::new(None, None);
    i18n::dialog(&dlg, heading, body, &[i18n::resp("ok", "OK")]);
    dlg.set_default_response(Some("ok"));
    dlg.set_close_response("ok");
    dlg.present(Some(parent));
}

fn buffer_text(buffer: &gtk::TextBuffer) -> String {
    let (start, end) = buffer.bounds();
    buffer.text(&start, &end, true).to_string()
}

/// Load a document into a tab and remember it as the save target. The
/// changed signal fires while setting the text (marking it dirty —
/// the signal cannot tell programmatic loads from typing); the explicit
/// reset afterwards is what makes a LOAD clean (the load itself is the
/// baseline).
fn set_document(
    doc: &EditorDoc,
    tab: &Tab,
    path: Option<String>,
    content: &str,
    initial_load: bool,
) {
    // The load gate: a load-over is a gate event — undo crosses
    // it back to the replaced text. applying keeps the buffer's
    // insert/delete signals from ALSO folding a burst snapshot.
    let before = buffer_text(&tab.buffer);
    let content_changed = before != content;
    let stale_before = tab.graph_stale.get();
    if content_changed {
        tab.snapshots.borrow_mut().gate(before);
    }
    doc.applying.set(true);
    tab.buffer.set_text(content);
    clear_context_tags(tab);
    clear_critique_tags(tab);
    tab.critique_findings.borrow_mut().clear();
    tab.critique_answer.borrow_mut().clear();
    tab.critique_scan_done.set(false);
    tab.critique_request.borrow_mut().take();
    set_context_status(doc, "", false);
    doc.applying.set(false);
    if !initial_load {
        // A replacement load is a new document baseline even when GTK keeps
        // the same Tab id. Never carry another document's prefill or rollback
        // reason into this load.
        *doc.rationale_ui.selected.borrow_mut() = None;
        clear_rationale_inputs(doc);
        clear_shared_instruction_inputs(doc);
    }
    *tab.path.borrow_mut() = path;
    tab.dirty.set(false);
    apply_tab_label(&tab.title_label, tab.path.borrow().as_deref(), false);
    sync_graph_stale_after_load(tab);
    if !initial_load && (stale_before || content_changed) {
        // A replacement load is an unrecorded write too. Matching head text
        // must not reopen rollback after an earlier edit or a prior stale
        // load; only a fresh tab load can establish the persisted baseline.
        tab.graph_stale.set(true);
    }
    update_title(doc);
}

/// A loaded buffer is current only when the persisted head describes the
/// same text. A missing graph is not an error: the first explicit revision
/// will create it. A damaged graph fails closed instead of enabling rollback.
fn sync_graph_stale_after_load(tab: &Tab) {
    let content = buffer_text(&tab.buffer);
    let stale = match crate::document_graph::load() {
        Ok(store) => match store.graph(&tab_graph_document_key(tab)) {
            None => false,
            Some(graph) => graph
                .latest_revision()
                .is_none_or(|head| head.content != content),
        },
        Err(_) => true,
    };
    tab.graph_stale.set(stale);
}

/// Update one tab after a successful write. Save-As resolves its source tab
/// by id: the visible tab may have changed while the native chooser was open.
fn mark_saved_for_tab(doc: &Rc<EditorDoc>, tab: &Tab) {
    tab.dirty.set(false);
    apply_tab_label(&tab.title_label, tab.path.borrow().as_deref(), false);
    // NR-43: saved = the disk is the source of truth again — the
    // tab's recovery snapshot goes.
    clear_recovery(tab);
    update_title(doc);
    doc.toast.add_toast(adw::Toast::new(&i18n::tr("Saved")));
}

/// Update title + tab label + dirty after a successful write.
fn mark_saved(doc: &Rc<EditorDoc>) {
    if let Some(tab) = current_tab(doc) {
        mark_saved_for_tab(doc, &tab);
    } else {
        update_title(doc);
        doc.toast.add_toast(adw::Toast::new(&i18n::tr("Saved")));
    }
}

/// Save to the remembered target, or route through save-as without one
/// (the Ctrl+S contract: the first Ctrl+S on an untitled document
/// opens the chooser exactly once, later ones write silently). Per-tab
/// target: every tab remembers its own file.
fn save_document(doc: &Rc<EditorDoc>) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let path = tab.path.borrow().clone();
    let content = buffer_text(&tab.buffer);
    match save_target(path.as_deref()) {
        SaveTarget::Write(p) => match editor::save_markdown_file(p, &content) {
            Ok(()) => mark_saved(doc),
            Err(e) => present_error(&doc.window, "Could not save", &e),
        },
        SaveTarget::SaveAs => {
            // The chooser is async — the content rides this snapshot
            // (typing while the chooser is open lands in the buffer and
            // marks the doc dirty again after the write; the guard on the
            // next close catches it honestly).
            present_save_as(doc, content);
        }
    }
}

/// The save-as chooser: remember the picked path as the new target (the
/// save-target-memory contract — later Ctrl+S goes there silently).
fn present_save_as(doc: &Rc<EditorDoc>, content: String) {
    let Some(source_tab) = current_tab(doc) else {
        return;
    };
    let source_tab_id = source_tab.id;
    let source_graph = tab_graph_document_key(&source_tab);
    let default_name = source_tab
        .path
        .borrow()
        .clone()
        .map(|p| p.rsplit('/').next().unwrap_or("untitled.md").to_string())
        .unwrap_or_else(|| "untitled.md".to_string());
    let doc_for_validation = doc.clone();
    let validation_graph = source_graph.clone();
    let result_graph = source_graph.clone();
    let doc_for_result = doc.clone();
    editor::present_save_chooser(
        &doc.window,
        &default_name,
        &content,
        move |path| {
            let destination_key = format!("path:{path}");
            let Some(source) = tab_by_id(&doc_for_validation, source_tab_id) else {
                return Err(i18n::msgid("The source document is no longer open").to_string());
            };
            if tab_graph_document_key(&source) != validation_graph {
                return Err(i18n::msgid(
                    "The source document identity changed before Save As completed",
                )
                .to_string());
            }
            let open_documents = doc_for_validation
                .tabs
                .borrow()
                .iter()
                .map(|tab| (tab.id, tab_graph_document_key(tab)))
                .collect::<Vec<_>>();
            if save_as_destination_conflict(&open_documents, source_tab_id, &destination_key) {
                return Err(
                    i18n::msgid("The destination is already open in another tab").to_string(),
                );
            }
            if validation_graph != destination_key {
                let store = crate::document_graph::load()?;
                if store.graph(&destination_key).is_some() {
                    return Err(
                        i18n::msgid("A document graph already exists for the destination")
                            .to_string(),
                    );
                }
            }
            Ok(())
        },
        move |outcome| {
            match outcome {
                Ok(Some(path)) => {
                    // The chooser is asynchronous. Resolve the original source
                    // tab by id rather than whatever tab happens to be current
                    // now, and never move another document's graph.
                    let Some(tab) = tab_by_id(&doc_for_result, source_tab_id) else {
                        present_error(
                            &doc_for_result.window,
                            "Could not save",
                            i18n::msgid("The source document is no longer open"),
                        );
                        return;
                    };
                    if tab_graph_document_key(&tab) != result_graph {
                        present_error(
                            &doc_for_result.window,
                            "Could not save",
                            i18n::msgid(
                                "The source document identity changed before Save As completed",
                            ),
                        );
                        return;
                    }
                    // NR-43: the save-as moves the tab's recovery key
                    // (untitled → path) — the old snapshot is stale now.
                    let old_key = tab_recovery_key(&tab);
                    // UX-07: the thread key moves with it (DEC-0057
                    // §5 — the thread follows the document, the stale
                    // file goes; the NR-43 precedent).
                    let old_history = tab_history_key(&tab);
                    let old_graph = tab_graph_document_key(&tab);
                    let old_graph_root = tab_graph_root_id(&tab);
                    let new_graph = format!("path:{path}");
                    let new_graph_root = graph_root_id_for_key(&new_graph);
                    if let Err(error) = crate::document_graph::move_graph(
                        &old_graph,
                        &new_graph,
                        &old_graph_root,
                        &new_graph_root,
                    ) {
                        eprintln!("[re-gestalt] editor: document graph key move failed: {error}");
                        // The chooser has already written the new file, but the
                        // tab must not adopt a destination graph that belongs
                        // to another document. Keep the old identity and make
                        // the unsaved state explicit instead of rendering the
                        // destination ledger.
                        tab.graph_stale.set(true);
                        tab.dirty.set(true);
                        apply_tab_label(&tab.title_label, tab.path.borrow().as_deref(), true);
                        if current_tab(&doc_for_result).is_some_and(|current| current.id == tab.id)
                        {
                            update_title(&doc_for_result);
                            refresh_rationale_controls_for_tab(&doc_for_result, Some(&tab));
                        }
                        present_error(&doc_for_result.window, "Could not save", &error);
                        return;
                    }
                    *tab.path.borrow_mut() = Some(path);
                    if let Some(dir) = recovery::recovery_dir() {
                        recovery::delete_recovery(&dir, &old_key);
                    }
                    if let Some(dir) = history::history_dir() {
                        let new_history = tab_history_key(&tab);
                        if let Err(e) = history::move_history(&dir, &old_history, &new_history) {
                            eprintln!("[re-gestalt] editor: history key move failed: {e}");
                        }
                        if let Some(thread) =
                            doc_for_result.threads.borrow_mut().remove(&old_history)
                        {
                            doc_for_result
                                .threads
                                .borrow_mut()
                                .insert(new_history, thread);
                        }
                    }
                    mark_saved_for_tab(&doc_for_result, &tab);
                    if current_tab(&doc_for_result).is_some_and(|current| current.id == tab.id) {
                        render_rationale(&doc_for_result);
                    }
                }
                Ok(None) => {} // the user stepped back — the document stays as it is
                Err(e) => present_error(&doc_for_result.window, "Could not save", &e),
            }
        },
    );
}

/// The current tab's text (the shared bars always operate on the
/// selected document).
fn current_text(doc: &EditorDoc) -> Option<String> {
    current_tab(doc).map(|tab| buffer_text(&tab.buffer))
}

/// Open a document as a NEW tab: its own TextView/buffer surface
/// with the placeholder overlay (the `editor.placeholder` idiom),
/// a tab-strip label (name + dirty dot + close button) and its own
/// changed/selection wiring. Notebook pages and `doc.tabs` move in
/// lockstep — here and only in close_tab_now.
fn add_tab(doc: &Rc<EditorDoc>, path: Option<String>, content: &str) -> Rc<Tab> {
    let text_view = gtk::TextView::new();
    text_view.set_wrap_mode(gtk::WrapMode::WordChar);
    text_view.set_left_margin(12);
    text_view.set_right_margin(12);
    text_view.set_top_margin(8);
    text_view.set_bottom_margin(8);

    let placeholder = gtk::Label::new(None);
    i18n::label(&placeholder, "Open a Markdown file or start typing\u{2026}");
    placeholder.add_css_class("dim-label");
    placeholder.set_halign(gtk::Align::Start);
    placeholder.set_valign(gtk::Align::Start);
    placeholder.set_margin_start(16);
    placeholder.set_margin_top(12);

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&text_view));
    overlay.add_overlay(&placeholder);

    let page = gtk::ScrolledWindow::new();
    page.set_hexpand(true);
    page.set_vexpand(true);
    page.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    page.set_child(Some(&overlay));

    let title_label = gtk::Label::new(None);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.set_max_width_chars(24);
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    i18n::tooltip(&close_button, "Close document");
    let tab_label = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    tab_label.append(&title_label);
    tab_label.append(&close_button);

    // Every tab gets a session-unique id for in-flight result routing.
    // Untitled recovery keys use the same id; path tabs keep their path
    // key, so this does not change their persistent identity.
    let id = doc.tab_seq.get() + 1;
    doc.tab_seq.set(id);

    let tab = Rc::new(Tab {
        buffer: text_view.buffer(),
        view: text_view.clone(),
        page: page.clone(),
        title_label: title_label.clone(),
        placeholder: placeholder.clone(),
        path: RefCell::new(path),
        dirty: Cell::new(false),
        snapshots: RefCell::new(SnapshotStack::default()),
        id,
        graph_session: uuid::Uuid::new_v4().to_string(),
        graph_stale: Cell::new(false),
        proposal: Rc::new(RefCell::new(None)),
        request_snapshot: Rc::new(RefCell::new(None)),
        request_generation: Cell::new(0),
        pending_request: RefCell::new(None),
        request_cancelled: Cell::new(false),
        variant_book: RefCell::new(variants::VariantBook::default()),
        selected_variant: Cell::new(None),
        variant_draft: RefCell::new(None),
        critique_findings: RefCell::new(Vec::new()),
        critique_answer: RefCell::new(String::new()),
        critique_scan_done: Cell::new(false),
        critique_request: RefCell::new(None),
        // One burst-length in the PAST: the first typed burst after the
        // load is always a boundary, so the loaded state stays reachable
        // (an immediate start of typing would otherwise fold into a
        // burst that was never snapshotted).
        last_edit: RefCell::new(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(
                    (TYPING_BURST_MS + 10) as u64,
                ))
                .unwrap_or_else(std::time::Instant::now),
        ),
    });

    doc.notebook.append_page(&page, Some(&tab_label));
    doc.tabs.borrow_mut().push(tab.clone());
    doc.notebook
        .set_current_page(doc.notebook.n_pages().checked_sub(1));
    // Cloned BEFORE the call: set_document borrow_muts that same RefCell,
    // and an argument `borrow()` temporary lives across the whole call —
    // overlapping panics "RefCell already borrowed" (caught live 2026-12-16).
    let loaded_path = tab.path.borrow().clone();
    set_document(doc, &tab, loaded_path, content, true);
    placeholder.set_visible(content.is_empty());

    // The tab's buffer (the old single-document changed handler, per tab
    // now): typing marks the tab dirty (its strip label gets the dot),
    // the placeholder follows emptiness, and the staleness rule runs —
    // a fresh edit drops a pending proposal/plan rather than splice into
    // shifted text (the `applying` guard covers accept splices and plan
    // applies). The window title follows only the CURRENT tab.
    let doc_for_changed = doc.clone();
    let tab_for_changed = tab.clone();
    tab.buffer.connect_changed(move |_buffer| {
        tab_for_changed.dirty.set(true);
        apply_tab_label(
            &tab_for_changed.title_label,
            tab_for_changed.path.borrow().as_deref(),
            true,
        );
        tab_for_changed
            .placeholder
            .set_visible(buffer_text(&tab_for_changed.buffer).is_empty());
        let doc = &doc_for_changed;
        // Findings and the model report describe a source snapshot. Any edit
        // invalidates both; tags alone never emit `changed` or dirty the tab.
        clear_critique_state(doc, &tab_for_changed);
        invalidate_tone_for_document(doc, tab_for_changed.id);
        invalidate_styleguide_for_document(doc, tab_for_changed.id);
        if doc.tournament_state.borrow().is_some()
            && current_tab(doc).is_some_and(|current| current.id == tab_for_changed.id)
        {
            // The captured source no longer describes the buffer. Invalidate
            // the panel and any in-flight tournament request instead of
            // letting a late result recreate a stale session.
            clear_tournament(doc);
        }
        if !doc.applying.get() {
            // Any edit outside a recorded graph write makes the current
            // head unsuitable for rollback, even if a later undo restores
            // the same text. Keep the ledger inspection available, but
            // close the destructive action until a new revision is recorded.
            tab_for_changed.graph_stale.set(true);
            if current_tab(doc).is_some_and(|current| current.id == tab_for_changed.id) {
                doc.rationale_ui.rollback.set_sensitive(false);
            }
            // UX-F3: the edit abandons THIS tab's pending proposal
            // (UX-07: the turn records as never answered — not a
            // reject). The staleness rule is per document: this
            // buffer's edit cannot stale another tab's proposal.
            if tab_for_changed.proposal.borrow().is_some() {
                drop_proposal(doc, &tab_for_changed, Outcome::Unanswered);
            }
            if !doc.plan_edits.borrow().is_empty() {
                doc.plan_edits.borrow_mut().clear();
                render_plan(doc);
            }
        }
        let page_num = doc.notebook.page_num(&tab_for_changed.page);
        if page_num.is_some_and(|n| doc.notebook.current_page() == Some(n)) {
            update_title(doc);
            // The chip's selection size follows edits in the CURRENT
            // tab's selection (UX-05); a background tab's edit leaves it.
            update_panel_chip(doc);
        }
        // A burst snapshot may have just been pushed (insert/delete
        // fired first) — the Undo/Redo pair follows the stacks.
        refresh_undo_ui(doc);
        // A search in flight re-runs over the typed text (only while
        // the bar is open; a closed bar stays closed).
        if doc_for_changed.search_bar.is_visible() {
            refresh_search(&doc_for_changed, true, false);
        }
        // The markdown re-tag debounces: one timer per typing burst —
        // the format tags follow the text a moment after the last
        // keystroke. Tag application fires no `changed` (measured from
        // the GTK4 source — see ensure_md_tags), so the re-tag can
        // never feed itself; the dirty flag above is untouched by tags.
        if !doc_for_changed.retag_scheduled.get() {
            doc_for_changed.retag_scheduled.set(true);
            let doc_for_retag = doc_for_changed.clone();
            let tab_for_retag = tab_for_changed.clone();
            gtk::glib::timeout_add_local(
                std::time::Duration::from_millis(MD_RETAG_MS),
                move || {
                    doc_for_retag.retag_scheduled.set(false);
                    retag_markdown(&doc_for_retag, &tab_for_retag);
                    gtk::glib::ControlFlow::Break
                },
            );
        }
        // The autosave debounces the same way (NR-43): one timer per
        // typing burst — the snapshot follows the text a moment after
        // the last keystroke. The timer reads the switch live and
        // writes the tab's snapshot (or nothing, when the tab went
        // clean in the burst).
        if !doc_for_changed.autosave_scheduled.get() {
            doc_for_changed.autosave_scheduled.set(true);
            let tab_for_as = tab_for_changed.clone();
            let doc_for_as = doc_for_changed.clone();
            gtk::glib::timeout_add_local(
                std::time::Duration::from_millis(recovery::AUTOSAVE_DEBOUNCE_MS),
                move || {
                    doc_for_as.autosave_scheduled.set(false);
                    autosave_tab(&tab_for_as);
                    gtk::glib::ControlFlow::Break
                },
            );
        }
    });

    // The initial load ran BEFORE the handler above (set_document), so
    // its changed signal never reached the debounce — the first parse
    // applies here, once, for the loaded content.
    retag_markdown(doc, &tab);

    // Gate-event undo: the insert/delete signals fire BEFORE
    // the change and feed the burst boundary.
    let doc_for_gate = doc.clone();
    let tab_for_gate = tab.clone();
    tab.buffer
        .connect_insert_text(move |_buffer, _iter, _chars| {
            typing_boundary(&doc_for_gate, &tab_for_gate);
        });
    let doc_for_del = doc.clone();
    let tab_for_del = tab.clone();
    tab.buffer
        .connect_delete_range(move |_buffer, _start, _end| {
            typing_boundary(&doc_for_del, &tab_for_del);
        });

    // The instruct bar reveal (the hasSelection rule): the
    // buffer's HAS-SELECTION property is the exact counterpart — and
    // only the CURRENT tab's selection may show the shared bar. UX-05:
    // the chip states what the next turn acts on, and a selection is AI
    // intent — the panel reveals itself so the bar is reachable.
    let doc_for_sel = doc.clone();
    let page_for_sel = tab.page.clone();
    let tab_for_sel = tab.clone();
    tab.buffer.connect_has_selection_notify(move |buffer| {
        if critique_state_present(&tab_for_sel) {
            clear_critique_state(&doc_for_sel, &tab_for_sel);
            let page_num = doc_for_sel.notebook.page_num(&tab_for_sel.page);
            if page_num == doc_for_sel.notebook.current_page() {
                set_critique_status(&doc_for_sel, "The selection changed — scan again", true);
            }
        }
        let has = buffer
            .selection_bounds()
            .is_some_and(|(s, e)| e.offset() > s.offset());
        let page_num = doc_for_sel.notebook.page_num(&page_for_sel);
        let is_current = page_num == doc_for_sel.notebook.current_page();
        let shows_instruct = has && is_current;
        if is_current {
            refresh_instruct_bar_state(&doc_for_sel, has);
        }
        update_panel_chip(&doc_for_sel);
        if panel_reveals(shows_instruct, doc_for_sel.plan_bar.is_visible()) {
            reveal_panel(&doc_for_sel);
        }
    });

    // `has-selection` only reports a boolean transition. `mark-set` also
    // covers moving one spanning selection to another range, which must
    // invalidate an unapproved tone estimate tied to the old source.
    let doc_for_mark = doc.clone();
    let tab_for_mark = tab.clone();
    tab.buffer.connect_mark_set(move |_, _, _| {
        invalidate_tone_for_document(&doc_for_mark, tab_for_mark.id);
    });

    // The tab close button: the per-tab dirty guard (the
    // confirmDiscard contract — unsaved text is never dropped silently).
    let doc_for_close = doc.clone();
    let tab_for_close = tab.clone();
    close_button.connect_clicked(move |_| {
        let doc = doc_for_close.clone();
        let tab = tab_for_close.clone();
        let dirty = tab.dirty.get();
        let parent = doc.window.clone();
        confirm_discard(&parent, dirty, move || {
            close_tab_now(&doc, &tab);
        });
    });

    eprintln!(
        "[re-gestalt] editor: tab opened ({} documents)",
        doc.tabs.borrow().len()
    );
    render_inspector_for_tab(doc, Some(&tab));
    render_variant_ui(doc);
    render_rationale(doc);
    tab
}

/// Tear a tab down (after its dirty guard ran): notebook page and tabs
/// list in lockstep, the window-level AI state dropped (it belonged to
/// closed text), and a fresh blank tab when the last one went — the
/// editor never shows an empty shell.
fn close_tab_now(doc: &Rc<EditorDoc>, tab: &Rc<Tab>) {
    // NR-43: the closed document is gone by user choice (clean, or
    // discarded past the guard) — its recovery snapshot goes with it.
    clear_recovery(tab);
    // A closed tab must not leave an unconfirmed request waiting for a
    // decision that can no longer be shown.
    cancel_pending_request(doc, tab);
    if doc.recipe_session.borrow().as_ref().is_some_and(|session| {
        session.target.id == tab.id
            && matches!(
                session.run.status,
                RecipeRunStatus::Running | RecipeRunStatus::AwaitingApproval
            )
    }) {
        // Closing is not a rejection. Resolve the proposal before stopping
        // the run so the common close path and history both say Unanswered.
        if let Some(pending) = tab.proposal.borrow_mut().take() {
            record_pending(doc, &pending, Outcome::Unanswered);
        }
        stop_recipe(doc);
    }
    // UX-F3: the closed tab's proposal goes with it — recorded as
    // never answered (the document is gone by user choice; the thread
    // keeps the honest record). The current-page check rides BEFORE
    // the removal (inside the notebook, a removed page has no number).
    let was_current = doc
        .notebook
        .current_page()
        .is_some_and(|n| doc.notebook.page_num(&tab.page) == Some(n));
    let index = doc.tabs.borrow().iter().position(|t| Rc::ptr_eq(t, tab));
    if let Some(index) = index {
        doc.notebook.remove_page(Some(index as u32));
        doc.tabs.borrow_mut().remove(index);
        eprintln!(
            "[re-gestalt] editor: tab closed ({} documents left)",
            doc.tabs.borrow().len()
        );
    }
    if let Some(pending) = tab.proposal.borrow_mut().take() {
        record_pending(doc, &pending, Outcome::Unanswered);
    }
    if was_current {
        render_current_proposal(doc);
    }
    doc.plan_edits.borrow_mut().clear();
    render_plan(doc);
    // The search state belonged to the closed document.
    close_search(doc);
    if doc.tabs.borrow().is_empty() {
        add_tab(doc, None, "");
    }
    // UX-F1: the re-show area belonged to the CLOSED document (the
    // Insert act must never ride a stale detail into another
    // document); the thread list follows the NEW current tab (UX-08:
    // the conversation is the tab's). A background tab's close leaves
    // both untouched — they belong to the surviving current tab.
    if was_current {
        clear_turn_detail(doc);
        render_thread_list(doc);
        // The switch-page signal can run before the tabs vector is updated.
        // Re-render after both structures changed so the Ledger cannot retain
        // the closed tab's rows or rollback controls.
        render_rationale(doc);
    }
    // `remove_page` can emit `switch-page` before the tabs vector is
    // updated. Re-read the surviving CURRENT tab after both structures have
    // changed so the instruction menu and scope chip cannot retain the
    // closed tab's selection.
    refresh_current_instruct_bar_state(doc);
    update_panel_chip(doc);
    update_title(doc);
    refresh_undo_ui(doc);
    render_current_inspector(doc);
}

// ---------------------------------------------------------------------------
// Instruct → diff → accept/reject — the widget builders
// ---------------------------------------------------------------------------

/// The selection intent menu and its action buttons. The choice index and
/// msgid travel with each button so the caller can route the action through
/// the same contract registry and edit proposer as a manual instruction.
struct IntentMenu {
    popover: gtk::Popover,
    actions: Vec<(usize, String, gtk::Button)>,
}

fn set_variant_status(doc: &EditorDoc, msgid: &str, error: bool) {
    let status = &doc.variant_ui.status;
    i18n::label(status, msgid);
    status.set_visible(!msgid.is_empty());
    status.remove_css_class("error");
    if error {
        status.add_css_class("error");
    }
}

fn selected_variant_id(doc: &EditorDoc) -> Option<u64> {
    current_tab(doc)?.selected_variant.get()
}

fn refresh_variant_busy_state(doc: &EditorDoc) {
    let busy = editor_ai_busy(doc);
    doc.variant_ui.generate.set_sensitive(!busy);
    doc.variant_ui
        .branch
        .set_sensitive(!busy && selected_variant_id(doc).is_some());
    refresh_critique_controls(doc);
}

/// The selection is in GTK character offsets, just like the existing edit
/// proposer. A collapsed or invalid selection is not a source.
fn selected_buffer_text(tab: &Tab) -> Option<String> {
    let (start, end) = tab.buffer.selection_bounds()?;
    if end.offset() <= start.offset() {
        return None;
    }
    let chars: Vec<char> = buffer_text(&tab.buffer).chars().collect();
    let start = start.offset() as usize;
    let end = end.offset() as usize;
    if end > chars.len() {
        return None;
    }
    Some(chars[start..end].iter().collect())
}

/// Preserve the shared editor's current text under its (tab, variant) key
/// before a selection or tab switch changes what the view will display.
fn preserve_variant_editor_draft(doc: &EditorDoc) {
    let Some((tab_id, variant_id)) = doc.variant_ui.editor_variant.get() else {
        return;
    };
    let text = buffer_text(&doc.variant_ui.editor.buffer());
    if let Some(tab) = tab_by_id(doc, tab_id) {
        *tab.variant_draft.borrow_mut() = Some((variant_id, text));
    }
}

/// Paint the current tab's branch book. Rebuilding the list never resets the
/// editable text when the same variant remains selected.
fn render_variant_ui(doc: &Rc<EditorDoc>) {
    let tab = current_tab(doc);
    render_variant_ui_for_tab(doc, tab.as_deref());
}

fn render_variant_ui_for_tab(doc: &Rc<EditorDoc>, tab: Option<&Tab>) {
    let Some(tab) = tab else {
        return;
    };
    preserve_variant_editor_draft(doc);
    let (variant_rows, stash_rows, selected_id) = {
        let book = tab.variant_book.borrow();
        (
            book.variants().to_vec(),
            book.stash().to_vec(),
            tab.selected_variant.get(),
        )
    };
    let selected_id = selected_id.filter(|id| variant_rows.iter().any(|variant| variant.id == *id));
    tab.selected_variant.set(selected_id);

    while let Some(child) = doc.variant_ui.list.first_child() {
        doc.variant_ui.list.remove(&child);
    }
    if variant_rows.is_empty() {
        let empty = gtk::Label::new(None);
        i18n::label(&empty, "No variants yet");
        empty.add_css_class("dim-label");
        doc.variant_ui.list.append(&empty);
    } else {
        for variant in &variant_rows {
            let row = gtk::Button::new();
            row.set_halign(gtk::Align::Start);
            row.add_css_class("flat");
            let mut label = format!("#{} {}", variant.id, variant.label);
            if let Some(pole) = variant.pole {
                let pole = match pole {
                    variants::Pole::Thesis => i18n::tr("Thesis"),
                    variants::Pole::Antithesis => i18n::tr("Antithesis"),
                };
                label.push_str(&format!(" \u{00B7} {pole}"));
            }
            if variant.discarded {
                label.push_str(&format!(" \u{00B7} {}", i18n::tr("discarded")));
            }
            row.set_label(&label);
            if selected_id == Some(variant.id) {
                row.add_css_class("suggested-action");
            }
            let doc_for_row = doc.clone();
            let id = variant.id;
            row.connect_clicked(move |_| {
                if let Some(tab) = current_tab(&doc_for_row) {
                    tab.selected_variant.set(Some(id));
                }
                render_variant_ui(&doc_for_row);
            });
            doc.variant_ui.list.append(&row);
        }
    }

    let selected = selected_id.and_then(|id| {
        variant_rows
            .iter()
            .find(|variant| variant.id == id)
            .cloned()
    });
    let editor_key = selected_id.map(|id| (tab.id, id));
    if doc.variant_ui.editor_variant.get() != editor_key {
        let draft = tab.variant_draft.borrow().clone();
        let text = draft
            .filter(|(id, _)| Some(*id) == selected_id)
            .map(|(_, text)| text)
            .or_else(|| selected.as_ref().map(|variant| variant.text.clone()))
            .unwrap_or_default();
        // Set the key first: the editor's changed handler, if connected, must
        // associate this programmatic load with the newly selected variant.
        doc.variant_ui.editor_variant.set(editor_key);
        doc.variant_ui.editor.buffer().set_text(&text);
    }
    let has_selection = selected_id.is_some();
    doc.variant_ui.save_edit.set_sensitive(has_selection);
    doc.variant_ui.copy.set_sensitive(has_selection);
    doc.variant_ui.discard.set_sensitive(has_selection);
    doc.variant_ui.stash_fragment.set_sensitive(has_selection);
    refresh_variant_busy_state(doc);
    // During switch-page the notebook still names the outgoing page; use the
    // explicitly resolved tab for the branch button's selection state too.
    let busy = doc.inflight.get() || doc.plan_busy.get();
    doc.variant_ui
        .branch
        .set_sensitive(!busy && selected_id.is_some());

    while let Some(child) = doc.variant_ui.stash_list.first_child() {
        doc.variant_ui.stash_list.remove(&child);
    }
    if stash_rows.is_empty() {
        let empty = gtk::Label::new(None);
        i18n::label(&empty, "No stashed fragments");
        empty.add_css_class("dim-label");
        doc.variant_ui.stash_list.append(&empty);
    } else {
        for entry in stash_rows {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            let text = gtk::Label::new(Some(&entry.text));
            text.set_wrap(true);
            text.set_xalign(0.0);
            text.set_selectable(true);
            text.set_hexpand(true);
            row.append(&text);
            let insert = gtk::Button::new();
            i18n::button(&insert, "Insert at caret");
            let doc_for_insert = doc.clone();
            let tab_id = tab.id;
            let entry_id = entry.id;
            insert.connect_clicked(move |_| {
                insert_stash_at_caret(&doc_for_insert, tab_id, entry_id);
            });
            row.append(&insert);
            doc.variant_ui.stash_list.append(&row);
        }
    }
}

/// Build the collapsible Variants section. Generation buttons are connected
/// with the AI channel in `open_editor`; editing, discard, copy and stash are
/// local explicit acts and never touch the proposal slot.
fn build_variant_ui(doc: &Rc<EditorDoc>) {
    i18n::toggle(&doc.variant_ui.toggle, "Variants");
    i18n::tooltip(
        &doc.variant_ui.toggle,
        "Generate, edit and branch non-destructive text variants",
    );
    i18n::placeholder(&doc.variant_ui.notes, "Notes or instruction (optional)");
    doc.variant_ui.notes.set_hexpand(true);
    i18n::toggle(
        &doc.variant_ui.dialectical,
        "Dialectical (thesis + antithesis)",
    );
    i18n::button(&doc.variant_ui.generate, "Generate variants");
    i18n::button(&doc.variant_ui.branch, "Branch selected");
    i18n::button(&doc.variant_ui.save_edit, "Save");
    i18n::button(&doc.variant_ui.copy, "Copy");
    i18n::button(&doc.variant_ui.discard, "Discard");
    i18n::button(&doc.variant_ui.stash_fragment, "Stash selected fragment");
    i18n::tooltip(
        &doc.variant_ui.save_edit,
        "Save the edited text as a new child; the parent remains unchanged",
    );
    i18n::tooltip(
        &doc.variant_ui.copy,
        "Copy the variant without changing the draft",
    );
    i18n::tooltip(
        &doc.variant_ui.discard,
        "Discard without deleting; fragments can be stashed",
    );
    i18n::tooltip(
        &doc.variant_ui.stash_fragment,
        "Discard the selected variant, then stash an exact selected fragment",
    );

    let ui = &doc.variant_ui;
    ui.section.set_margin_start(12);
    ui.section.set_margin_end(12);
    ui.section.set_margin_bottom(8);
    ui.section.append(&ui.notes);
    ui.section.append(&ui.dialectical);
    let generate_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    generate_row.append(&ui.generate);
    generate_row.append(&ui.branch);
    ui.section.append(&generate_row);

    let list_scroll = gtk::ScrolledWindow::new();
    list_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    list_scroll.set_max_content_height(160);
    list_scroll.set_child(Some(&ui.list));
    ui.section.append(&list_scroll);
    ui.section.append(&ui.editor_scroll);
    let edit_actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    edit_actions.append(&ui.save_edit);
    edit_actions.append(&ui.copy);
    edit_actions.append(&ui.discard);
    ui.section.append(&edit_actions);

    let stash_heading = gtk::Label::new(None);
    i18n::label(&stash_heading, "Stash");
    stash_heading.add_css_class("heading");
    stash_heading.set_halign(gtk::Align::Start);
    ui.section.append(&stash_heading);
    ui.section.append(&ui.stash_fragment);
    let stash_scroll = gtk::ScrolledWindow::new();
    stash_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    stash_scroll.set_max_content_height(140);
    stash_scroll.set_child(Some(&ui.stash_list));
    ui.section.append(&stash_scroll);
    ui.status.set_wrap(true);
    ui.status.set_xalign(0.0);
    ui.status.add_css_class("dim-label");
    ui.section.append(&ui.status);
    ui.section.set_visible(false);

    {
        let doc_for_toggle = doc.clone();
        ui.toggle.connect_toggled(move |toggle| {
            doc_for_toggle
                .variant_ui
                .section
                .set_visible(toggle.is_active());
            if toggle.is_active() {
                reveal_panel(&doc_for_toggle);
                render_variant_ui(&doc_for_toggle);
            }
        });
    }
    {
        let doc_for_edit = doc.clone();
        ui.editor.buffer().connect_changed(move |buffer| {
            let Some((tab_id, variant_id)) = doc_for_edit.variant_ui.editor_variant.get() else {
                return;
            };
            if let Some(tab) = tab_by_id(&doc_for_edit, tab_id) {
                *tab.variant_draft.borrow_mut() = Some((variant_id, buffer_text(buffer)));
            }
        });
    }
    {
        let doc_for_save = doc.clone();
        ui.save_edit.connect_clicked(move |_| {
            let Some(tab) = current_tab(&doc_for_save) else {
                return;
            };
            let Some(parent_id) = tab.selected_variant.get() else {
                return;
            };
            let text = buffer_text(&doc_for_save.variant_ui.editor.buffer());
            let result =
                tab.variant_book
                    .borrow_mut()
                    .edit_variant(parent_id, &text, "Edited variant");
            match result {
                Ok(id) => {
                    record_variant_graph(
                        &tab,
                        id,
                        Some(parent_id),
                        "Edited variant",
                        &text,
                        &buffer_text(&tab.buffer),
                    );
                    tab.selected_variant.set(Some(id));
                    render_variant_ui(&doc_for_save);
                    set_variant_status(&doc_for_save, "Saved", false);
                }
                Err(error) => set_variant_status(&doc_for_save, &error, true),
            }
        });
    }
    {
        let doc_for_copy = doc.clone();
        ui.copy.connect_clicked(move |_| {
            let text = buffer_text(&doc_for_copy.variant_ui.editor.buffer());
            if text.trim().is_empty() {
                return;
            }
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&text);
                set_variant_status(&doc_for_copy, "Copied to clipboard", false);
            }
        });
    }
    {
        let doc_for_discard = doc.clone();
        ui.discard.connect_clicked(move |_| {
            let Some(tab) = current_tab(&doc_for_discard) else {
                return;
            };
            let Some(id) = tab.selected_variant.get() else {
                return;
            };
            if tab.variant_book.borrow_mut().discard(id) {
                render_variant_ui(&doc_for_discard);
            }
        });
    }
    {
        let doc_for_stash = doc.clone();
        ui.stash_fragment.connect_clicked(move |_| {
            let Some(tab) = current_tab(&doc_for_stash) else {
                return;
            };
            let Some(id) = tab.selected_variant.get() else {
                return;
            };
            let buffer = doc_for_stash.variant_ui.editor.buffer();
            let Some((start, end)) = buffer.selection_bounds() else {
                set_variant_status(
                    &doc_for_stash,
                    "Select a fragment in the variant editor first.",
                    true,
                );
                return;
            };
            let fragment = buffer.text(&start, &end, true).to_string();
            let result = tab.variant_book.borrow_mut().stash_fragment(id, &fragment);
            match result {
                Ok(_) => {
                    render_variant_ui(&doc_for_stash);
                    set_variant_status(&doc_for_stash, "Stashed fragment", false);
                }
                Err(error) => set_variant_status(&doc_for_stash, &error, true),
            }
        });
    }
    render_variant_ui(doc);
}

fn tone_source_snapshot(tab: &Tab) -> Result<crate::tone::ToneSourceSnapshot, String> {
    let document = buffer_text(&tab.buffer);
    let selection = tab
        .buffer
        .selection_bounds()
        .map(|(start, end)| (start.offset() as usize, end.offset() as usize));
    let raw = crate::tone::ToneSourceSnapshot::capture(tab.id, &document, selection)?;
    let tags = context_tags_from_buffer(&tab.buffer);
    let whole = raw.start == 0 && raw.end == document.chars().count();
    let projected = if whole {
        let projected = tags.project(&document)?;
        let end = projected.text.chars().count();
        crate::context::SelectionProjection {
            selection: projected.text.clone(),
            document: projected.text,
            start: 0,
            end,
            freeze: projected.freeze,
        }
    } else {
        tags.project_analysis_selection(
            &document,
            crate::context::TextSpan::new(raw.start, raw.end),
        )?
    };
    crate::tone::ToneSourceSnapshot::capture_projected(
        tab.id,
        &projected.document,
        projected.start,
        projected.end,
    )
}

fn analysis_selections(tab_id: u64) -> PromptSelections {
    PromptSelections {
        request_tab_id: Some(tab_id),
        ..PromptSelections::default()
    }
}

fn render_tone_preview(doc: &EditorDoc) {
    if let Some(ui) = doc.tone_preview_ui.borrow().clone() {
        ui.render();
    }
}

fn invalidate_tone_for_document(doc: &EditorDoc, tab_id: u64) -> bool {
    let invalidated = doc
        .tone_preview_state
        .borrow_mut()
        .invalidate_detected_for_source(tab_id);
    if invalidated && let Some(ui) = doc.tone_preview_ui.borrow().clone() {
        ui.explanation.set_text("");
        i18n::label(&ui.status, "The tone preview changed — estimate discarded");
        ui.render();
    }
    invalidated
}

fn start_tone_detection(
    doc: &Rc<EditorDoc>,
    tx: &std::sync::mpsc::Sender<ToneMsg>,
    ui: &TonePreviewUi,
) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let snapshot = match tone_source_snapshot(&tab) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            i18n::label(&ui.status, &error);
            return;
        }
    };
    let config = match config_for_step(WorkflowStep::ToneDetection) {
        Ok(config) => config,
        Err(error) => {
            ui.status.set_text(&error);
            return;
        }
    };
    let target = TabTarget::new(&tab);
    let selections = analysis_selections(tab.id);
    let resolved = model_routing::ResolvedRequestSnapshot::new(config.clone(), selections.clone());
    let revision = doc
        .tone_preview_state
        .borrow_mut()
        .begin_detection(tab.id, &snapshot.source);
    ui.explanation.set_text("");
    ui.render();
    doc.inflight.set(true);
    doc.propose_button.set_sensitive(false);
    refresh_ai_controls(doc);
    i18n::label(&ui.status, "Detecting tone\u{2026}");
    let inspector = begin_request_round(doc, &tab);
    let generation = tab.request_generation.get();
    doc.instruct_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    let tx = tx.clone();
    relm4::spawn(async move {
        let outcome =
            ai::detect_tone_with_inspector(&config, &selections, &snapshot.source, inspector).await;
        let _ = tx.send(ToneMsg {
            outcome,
            generation,
            target,
            snapshot,
            resolved,
            revision,
        });
    });
}

fn handle_tone_result(doc: &Rc<EditorDoc>, msg: ToneMsg, ui: &TonePreviewUi) {
    let ToneMsg {
        outcome,
        generation,
        target,
        snapshot,
        resolved,
        revision,
    } = msg;
    let route = route_request_result(
        &doc.instruct_round,
        &target,
        generation,
        current_tab(doc).map(|tab| tab.id),
    );
    finish_request_round(doc, &target, generation);
    if route.complete_round {
        doc.inflight.set(false);
        doc.propose_button.set_sensitive(true);
        refresh_ai_controls(doc);
    }
    if !route.complete_round {
        return;
    }
    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
        i18n::label(&ui.status, "Request cancelled before sending.");
        return;
    }
    let Some(tab) = tab_by_id(doc, target.id) else {
        return;
    };
    let current_snapshot = tone_source_snapshot(&tab);
    let current_config = config_for_step(WorkflowStep::ToneDetection);
    let current_selections = analysis_selections(tab.id);
    let valid = current_snapshot.is_ok_and(|current| current == snapshot)
        && current_config.is_ok_and(|config| resolved.matches(&config, &current_selections));
    if !valid {
        invalidate_tone_for_document(doc, tab.id);
        if route.land_on_current_tab {
            i18n::label(
                &ui.status,
                "The request snapshot changed — tone estimate discarded",
            );
        }
        return;
    }
    if !route.land_on_current_tab {
        doc.tone_preview_state
            .borrow_mut()
            .invalidate_detected_for_tab_switch(current_tab(doc).map(|tab| tab.id));
        render_tone_preview(doc);
        return;
    }
    match outcome {
        Ok(estimate) => {
            if !doc
                .tone_preview_state
                .borrow_mut()
                .accept_estimate(revision, estimate.target)
            {
                i18n::label(&ui.status, "The tone preview changed — estimate discarded");
                return;
            }
            i18n::label_fmt(
                &ui.explanation,
                "Model explanation (not verified reasoning): {explanation}",
                [("explanation".to_string(), estimate.model_explanation)],
            );
            ui.render();
            i18n::label(&ui.status, "Tone estimate ready — preview only");
        }
        Err(error) => {
            ui.status.set_text(&error);
            ui.status.add_css_class("error");
        }
    }
}

fn start_styleguide_request(
    doc: &Rc<EditorDoc>,
    tx: &std::sync::mpsc::Sender<StyleguideMsg>,
    ui: &StyleguidePreviewUi,
) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let pair = {
        let mut state = doc.styleguide_state.borrow_mut();
        match state.begin_request() {
            Ok(pair) => pair,
            Err(error) => {
                ui.status.set_text(&error);
                ui.sync_from_state();
                return;
            }
        }
    };
    if ui.confirmed_pair().ok().as_ref() != Some(&pair) {
        i18n::label(
            &ui.status,
            "The before/after pair changed — confirm it again",
        );
        ui.sync_from_state();
        return;
    }
    let config = match config_for_step(WorkflowStep::Styleguide) {
        Ok(config) => config,
        Err(error) => {
            ui.status.set_text(&error);
            return;
        }
    };
    let target = TabTarget::new(&tab);
    let selections = analysis_selections(tab.id);
    let resolved = model_routing::ResolvedRequestSnapshot::new(config.clone(), selections.clone());
    ui.sync_from_state();
    doc.inflight.set(true);
    doc.propose_button.set_sensitive(false);
    refresh_ai_controls(doc);
    i18n::label(&ui.status, "Analyzing the before/after pair\u{2026}");
    let inspector = begin_request_round(doc, &tab);
    let generation = tab.request_generation.get();
    doc.instruct_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    let tx = tx.clone();
    let request_pair = pair.clone();
    relm4::spawn(async move {
        let outcome = ai::suggest_styleguide_with_inspector(
            &config,
            &selections,
            &request_pair.before.replacement,
            &request_pair.after.text,
            inspector,
        )
        .await;
        let _ = tx.send(StyleguideMsg {
            outcome,
            generation,
            target,
            pair,
            resolved,
        });
    });
}

fn handle_styleguide_result(doc: &Rc<EditorDoc>, msg: StyleguideMsg, ui: &StyleguidePreviewUi) {
    let StyleguideMsg {
        outcome,
        generation,
        target,
        pair,
        resolved,
    } = msg;
    let route = route_request_result(
        &doc.instruct_round,
        &target,
        generation,
        current_tab(doc).map(|tab| tab.id),
    );
    finish_request_round(doc, &target, generation);
    if route.complete_round {
        doc.inflight.set(false);
        doc.propose_button.set_sensitive(true);
        refresh_ai_controls(doc);
    }
    if !route.complete_round {
        return;
    }
    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
        i18n::label(&ui.status, "Request cancelled before sending.");
        return;
    }
    let Some(tab) = tab_by_id(doc, target.id) else {
        return;
    };
    let current_config = config_for_step(WorkflowStep::Styleguide);
    let current_selections = analysis_selections(tab.id);
    let current_pair = doc.styleguide_state.borrow().pair().ok();
    let valid = current_pair.as_ref() == Some(&pair)
        && current_config.is_ok_and(|config| resolved.matches(&config, &current_selections))
        && ui.confirmed_pair().ok().as_ref() == Some(&pair);
    if !valid {
        let invalidated = doc
            .styleguide_state
            .borrow_mut()
            .invalidate_for_document(tab.id);
        if invalidated {
            ui.clear();
        }
        if route.land_on_current_tab {
            i18n::label(
                &ui.status,
                "The request snapshot changed — suggestions discarded",
            );
        }
        return;
    }
    if !route.land_on_current_tab {
        let invalidated = doc
            .styleguide_state
            .borrow_mut()
            .invalidate_for_tab_switch(current_tab(doc).map(|tab| tab.id));
        if invalidated {
            ui.clear();
        }
        return;
    }
    match outcome {
        Ok(rules) => {
            if !doc
                .styleguide_state
                .borrow_mut()
                .accept_suggestions(pair, rules)
            {
                i18n::label(
                    &ui.status,
                    "The before/after pair changed — suggestions discarded",
                );
                ui.sync_from_state();
                return;
            }
            ui.sync_from_state();
            i18n::label(
                &ui.status,
                "Styleguide suggestions ready — review before applying",
            );
        }
        Err(error) => {
            ui.status.set_text(&error);
            ui.status.add_css_class("error");
        }
    }
}

fn capture_styleguide_ai_draft(doc: &Rc<EditorDoc>, ui: &StyleguidePreviewUi) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some(pending) = tab.proposal.borrow().clone() else {
        i18n::label(&ui.status, "Open a validated AI proposal first");
        return;
    };
    if !proposal_source_matches(&tab, &pending) {
        i18n::label(
            &ui.status,
            "The AI proposal source changed — capture it again",
        );
        return;
    }
    let snapshot = crate::styleguide::AiDraftSnapshot {
        tab_id: tab.id,
        proposal_id: pending.id,
        source: pending.original_source,
        replacement: pending.proposal.replacement,
    };
    ui.updating.set(true);
    ui.before.buffer().set_text(&snapshot.replacement);
    ui.updating.set(false);
    doc.styleguide_state.borrow_mut().confirm_ai_draft(snapshot);
    ui.sync_from_state();
    i18n::label(
        &ui.status,
        "AI draft captured — confirm the manual edit next",
    );
}

fn confirm_styleguide_manual_edit(doc: &Rc<EditorDoc>, ui: &StyleguidePreviewUi) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let text = buffer_text(&ui.after.buffer());
    if text.trim().is_empty() {
        i18n::label(&ui.status, "The manual edit cannot be empty");
        return;
    }
    doc.styleguide_state
        .borrow_mut()
        .confirm_manual_edit(crate::styleguide::ManualEditSnapshot {
            tab_id: tab.id,
            text,
        });
    ui.sync_from_state();
    i18n::label(
        &ui.status,
        "Manual edit confirmed — request suggestions when ready",
    );
}

fn invalidate_styleguide_for_document(doc: &EditorDoc, tab_id: u64) {
    let invalidated = doc
        .styleguide_state
        .borrow_mut()
        .invalidate_for_document(tab_id);
    if invalidated && let Some(ui) = doc.styleguide_ui.borrow().clone() {
        ui.clear();
    }
}

fn reset_styleguide_for_tab_switch(doc: &EditorDoc, incoming_tab_id: Option<u64>) {
    doc.styleguide_state
        .borrow_mut()
        .invalidate_for_tab_switch(incoming_tab_id);
    if let Some(ui) = doc.styleguide_ui.borrow().clone() {
        ui.clear();
    }
}

/// Build the explicit before/after reverse-styleguide surface. It never
/// infers a pair from EditRound's surrounding context and never writes a
/// profile while rendering or receiving a suggestion.
fn build_styleguide_ui(parent: &gtk::Box, doc: &Rc<EditorDoc>) {
    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Reverse styleguide");
    heading.add_css_class("heading");
    heading.set_halign(gtk::Align::Start);
    parent.append(&heading);
    let explanation = gtk::Label::new(None);
    i18n::label(
        &explanation,
        "Compare an AI draft (before) with a manual edit (after). Suggestions require your explicit Apply action.",
    );
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    explanation.add_css_class("dim-label");
    parent.append(&explanation);

    let before = gtk::TextView::new();
    before.set_editable(false);
    before.set_cursor_visible(false);
    before.set_wrap_mode(gtk::WrapMode::WordChar);
    before.set_top_margin(6);
    before.set_bottom_margin(6);
    before.set_left_margin(6);
    before.set_right_margin(6);
    let before_scroll = gtk::ScrolledWindow::new();
    before_scroll.set_min_content_height(64);
    before_scroll.set_max_content_height(110);
    before_scroll.set_child(Some(&before));
    let before_label = gtk::Label::new(None);
    i18n::label(&before_label, "AI draft (before)");
    before_label.set_xalign(0.0);
    parent.append(&before_label);
    parent.append(&before_scroll);

    let after = gtk::TextView::new();
    after.set_wrap_mode(gtk::WrapMode::WordChar);
    after.set_top_margin(6);
    after.set_bottom_margin(6);
    after.set_left_margin(6);
    after.set_right_margin(6);
    let after_scroll = gtk::ScrolledWindow::new();
    after_scroll.set_min_content_height(64);
    after_scroll.set_max_content_height(110);
    after_scroll.set_child(Some(&after));
    let after_label = gtk::Label::new(None);
    i18n::label(&after_label, "Manual edit (after)");
    after_label.set_xalign(0.0);
    parent.append(&after_label);
    parent.append(&after_scroll);

    let provenance_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let capture_draft = gtk::Button::new();
    i18n::button(&capture_draft, "Use AI draft from proposal");
    provenance_actions.append(&capture_draft);
    let confirm_edit = gtk::Button::new();
    i18n::button(&confirm_edit, "Confirm manual edit");
    provenance_actions.append(&confirm_edit);
    parent.append(&provenance_actions);

    let suggestions = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    let ui = StyleguidePreviewUi {
        before,
        after,
        suggestions: suggestions.clone(),
        status: status.clone(),
        rules: Rc::new(RefCell::new(Vec::new())),
        state: doc.styleguide_state.clone(),
        updating: Rc::new(Cell::new(false)),
    };
    *doc.styleguide_ui.borrow_mut() = Some(ui.clone());
    ui.render();
    parent.append(&suggestions);
    {
        let styleguide_ui = ui.clone();
        ui.after.buffer().connect_changed(move |_| {
            if styleguide_ui.updating.get() {
                return;
            }
            styleguide_ui.state.borrow_mut().note_manual_edit();
            styleguide_ui.sync_from_state();
            i18n::label(
                &styleguide_ui.status,
                "Manual edit changed — confirm it again",
            );
        });
    }
    {
        let styleguide_doc = doc.clone();
        let styleguide_ui = ui.clone();
        capture_draft
            .connect_clicked(move |_| capture_styleguide_ai_draft(&styleguide_doc, &styleguide_ui));
    }
    {
        let styleguide_doc = doc.clone();
        let styleguide_ui = ui.clone();
        confirm_edit.connect_clicked(move |_| {
            confirm_styleguide_manual_edit(&styleguide_doc, &styleguide_ui)
        });
    }

    let (styleguide_tx, styleguide_rx) = std::sync::mpsc::channel::<StyleguideMsg>();
    {
        let styleguide_doc = doc.clone();
        let styleguide_ui = ui.clone();
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            while let Ok(msg) = styleguide_rx.try_recv() {
                handle_styleguide_result(&styleguide_doc, msg, &styleguide_ui);
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    let suggest = doc.styleguide_suggest.clone();
    i18n::button(&suggest, "Suggest style rules");
    i18n::tooltip(
        &suggest,
        "Analyze the explicit before/after pair; no profile changes yet",
    );
    parent.append(&suggest);
    parent.append(&status);
    {
        let styleguide_doc = doc.clone();
        let styleguide_ui = ui.clone();
        let tx = styleguide_tx.clone();
        suggest.connect_clicked(move |_| {
            start_styleguide_request(&styleguide_doc, &tx, &styleguide_ui)
        });
    }
}

/// The five bipolar rhetorical controls (AW-B08). The popover owns only
/// widgets and the session values; `round_selections` remains the single
/// route by which those values reach every editor request shape.
fn build_rhetoric_ui(doc: &Rc<EditorDoc>) -> gtk::MenuButton {
    use crate::rhetoric::{RhetoricalControls, RhetoricalDimension};

    let button = gtk::MenuButton::new();
    button.set_label(&i18n::msg("Rhetoric"));
    i18n::tooltip(
        &button,
        "Rhetorical controls — five bipolar generation rules",
    );
    let popover = gtk::Popover::new();
    popover.set_has_arrow(true);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(10);
    content.set_margin_bottom(10);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Rhetorical controls");
    heading.add_css_class("heading");
    heading.set_halign(gtk::Align::Start);
    content.append(&heading);
    let explanation = gtk::Label::new(None);
    i18n::label(
        &explanation,
        "Each non-zero value becomes a generation rule; zero is neutral.",
    );
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    explanation.add_css_class("dim-label");
    content.append(&explanation);

    // These call-site literals are extraction markers. The dimension and
    // pole methods in the pure core provide the stable identifiers, while
    // xgettext still sees every user-facing msgid in editor_win.rs.
    let dimension_labels = [
        i18n::msgid("Directness"),
        i18n::msgid("Concreteness"),
        i18n::msgid("Confidence"),
        i18n::msgid("Emotionality"),
        i18n::msgid("Cooperativeness"),
    ];
    let pole_labels = [
        i18n::msgid("Indirect"),
        i18n::msgid("Direct"),
        i18n::msgid("Abstract"),
        i18n::msgid("Concrete"),
        i18n::msgid("Cautious"),
        i18n::msgid("Assertive"),
        i18n::msgid("Factual"),
        i18n::msgid("Emotional"),
        i18n::msgid("Confrontational"),
        i18n::msgid("Cooperative"),
    ];
    let scales: Rc<RefCell<Vec<(RhetoricalDimension, gtk::Scale)>>> =
        Rc::new(RefCell::new(Vec::new()));

    for (index, dimension) in RhetoricalDimension::ALL.into_iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let title = gtk::Label::new(None);
        i18n::label(&title, dimension_labels[index]);
        title.set_halign(gtk::Align::Start);
        title.set_hexpand(true);
        title_row.append(&title);
        let value = doc.rhetorical.borrow().value(dimension);
        let value_label = gtk::Label::new(Some(&value.to_string()));
        value_label.set_halign(gtk::Align::End);
        title_row.append(&value_label);
        row.append(&title_row);

        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, -100.0, 100.0, 1.0);
        scale.set_value(f64::from(value));
        scale.set_draw_value(false);
        scale.set_digits(0);
        scale.set_hexpand(true);
        i18n::tooltip(&scale, "Negative to positive rhetorical value");
        {
            let state = doc.rhetorical.clone();
            let value_label = value_label.clone();
            scale.connect_value_changed(move |scale| {
                let value = scale.value() as i32;
                state.borrow_mut().set(dimension, value);
                value_label.set_text(&value.to_string());
            });
        }
        row.append(&scale);

        let poles = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let negative = gtk::Label::new(None);
        i18n::label(&negative, pole_labels[index * 2]);
        negative.set_xalign(0.0);
        negative.set_hexpand(true);
        poles.append(&negative);
        let positive = gtk::Label::new(None);
        i18n::label(&positive, pole_labels[index * 2 + 1]);
        positive.set_xalign(1.0);
        poles.append(&positive);
        row.append(&poles);
        content.append(&row);
        scales.borrow_mut().push((dimension, scale));
    }

    let reset = gtk::Button::new();
    i18n::button(&reset, "Reset rhetorical controls");
    reset.set_halign(gtk::Align::End);
    {
        let state = doc.rhetorical.clone();
        let scales = scales.clone();
        reset.connect_clicked(move |_| {
            for (_, scale) in scales.borrow().iter() {
                scale.set_value(0.0);
            }
            *state.borrow_mut() = RhetoricalControls::default();
        });
    }
    content.append(&reset);

    // AW-B10 radar: a click or model estimate changes PREVIEW only. Apply is
    // a separate explicit action and writes only the request-selection state.
    let radar_heading = gtk::Label::new(None);
    i18n::label(&radar_heading, "Tone radar");
    radar_heading.add_css_class("heading");
    radar_heading.set_halign(gtk::Align::Start);
    content.append(&radar_heading);
    let radar_state = doc.tone_preview_state.clone();
    let radar = gtk::DrawingArea::new();
    radar.set_size_request(220, 150);
    radar.set_hexpand(true);
    i18n::tooltip(
        &radar,
        "Click to preview Abstract/Concrete and Top-Down/Bottom-Up coordinates",
    );
    {
        let radar_doc = doc.clone();
        let draw_state = radar_state.clone();
        radar.set_draw_func(move |_, cr, width, height| {
            let accent = search_accent(radar_doc.as_ref());
            cr.set_source_rgba(
                f64::from(accent.red()),
                f64::from(accent.green()),
                f64::from(accent.blue()),
                0.35,
            );
            cr.move_to(width as f64 / 2.0, 0.0);
            cr.line_to(width as f64 / 2.0, height as f64);
            cr.move_to(0.0, height as f64 / 2.0);
            cr.line_to(width as f64, height as f64 / 2.0);
            let _ = cr.stroke();
            if let Some(target) = draw_state.borrow().target {
                let x = (f64::from(target.abstract_concrete) + 100.0) / 200.0 * width as f64;
                let y = (f64::from(target.top_down_bottom_up) + 100.0) / 200.0 * height as f64;
                cr.arc(x, y, 4.0, 0.0, std::f64::consts::TAU);
                let _ = cr.fill();
            }
        });
    }
    let horizontal_axes = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let abstract_label = gtk::Label::new(None);
    i18n::label(&abstract_label, "Abstract");
    abstract_label.set_halign(gtk::Align::Start);
    abstract_label.set_hexpand(true);
    horizontal_axes.append(&abstract_label);
    let concrete_label = gtk::Label::new(None);
    i18n::label(&concrete_label, "Concrete");
    concrete_label.set_halign(gtk::Align::End);
    concrete_label.set_hexpand(true);
    horizontal_axes.append(&concrete_label);
    let vertical_axes = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let top_down = gtk::Label::new(None);
    i18n::label(&top_down, "Top-Down");
    top_down.set_valign(gtk::Align::Start);
    top_down.add_css_class("dim-label");
    vertical_axes.append(&top_down);
    let bottom_up = gtk::Label::new(None);
    i18n::label(&bottom_up, "Bottom-Up");
    bottom_up.set_valign(gtk::Align::End);
    bottom_up.add_css_class("dim-label");
    vertical_axes.append(&bottom_up);
    let preview_label = gtk::Label::new(None);
    preview_label.set_wrap(true);
    preview_label.set_xalign(0.0);
    let model_explanation = gtk::Label::new(None);
    model_explanation.set_wrap(true);
    model_explanation.set_xalign(0.0);
    model_explanation.add_css_class("dim-label");
    let tone_status = gtk::Label::new(None);
    tone_status.set_wrap(true);
    tone_status.set_xalign(0.0);
    let preview_ui = TonePreviewUi {
        state: radar_state.clone(),
        area: radar.clone(),
        label: preview_label,
        explanation: model_explanation,
        status: tone_status,
    };
    *doc.tone_preview_ui.borrow_mut() = Some(preview_ui.clone());
    preview_ui.render();
    {
        let click_ui = preview_ui.clone();
        let click_area = radar.clone();
        let gesture = gtk::GestureClick::new();
        gesture.connect_pressed(move |_, _, x, y| {
            let width = click_area.width() as f64;
            let height = click_area.height() as f64;
            if let Ok(target) = crate::tone::ToneTarget::from_pixel(x, y, width, height) {
                click_ui.state.borrow_mut().manual_preview(target);
                click_ui.explanation.set_text("");
                click_ui.render();
                i18n::label(&click_ui.status, "Tone target preview — Apply to use it");
            }
        });
        radar.add_controller(gesture);
    }
    let radar_frame = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    radar_frame.append(&vertical_axes);
    radar_frame.append(&radar);
    content.append(&radar_frame);
    content.append(&horizontal_axes);
    content.append(&preview_ui.label);
    content.append(&preview_ui.explanation);

    let (tone_tx, tone_rx) = std::sync::mpsc::channel::<ToneMsg>();
    {
        let tone_doc = doc.clone();
        let tone_ui = preview_ui.clone();
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            while let Ok(msg) = tone_rx.try_recv() {
                handle_tone_result(&tone_doc, msg, &tone_ui);
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    let radar_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let detect = doc.tone_detect.clone();
    i18n::button(&detect, "Detect tone");
    i18n::tooltip(
        &detect,
        "Estimate tone from the current source; preview only",
    );
    radar_actions.append(&detect);
    let apply = gtk::Button::new();
    i18n::button(&apply, "Apply tone target");
    i18n::tooltip(&apply, "Use the previewed target in subsequent requests");
    radar_actions.append(&apply);
    let clear = gtk::Button::new();
    i18n::button(&clear, "Clear tone target");
    radar_actions.append(&clear);
    content.append(&radar_actions);
    content.append(&preview_ui.status);
    {
        let tone_doc = doc.clone();
        let tone_ui = preview_ui.clone();
        let tx = tone_tx.clone();
        detect.connect_clicked(move |_| start_tone_detection(&tone_doc, &tx, &tone_ui));
    }
    {
        let tone_ui = preview_ui.clone();
        apply.connect_clicked(move |_| {
            if let Some(_target) = tone_ui.state.borrow_mut().apply() {
                tone_ui.render();
                i18n::label(
                    &tone_ui.status,
                    "Tone target applied to subsequent requests",
                );
            } else {
                i18n::label(&tone_ui.status, "Preview a tone target first");
            }
        });
    }
    {
        let tone_ui = preview_ui.clone();
        clear.connect_clicked(move |_| {
            tone_ui.state.borrow_mut().clear();
            tone_ui.explanation.set_text("");
            tone_ui.render();
            i18n::label(&tone_ui.status, "Tone target cleared");
        });
    }
    build_styleguide_ui(&content, doc);
    popover.set_child(Some(&content));
    button.set_popover(Some(&popover));
    button
}

/// Insert a stashed fragment into the explicit current draft at its caret.
/// The tab identity check mirrors the conversation Insert action: a stale row
/// can never redirect text into a different document.
fn insert_stash_at_caret(doc: &Rc<EditorDoc>, tab_id: u64, entry_id: u64) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    if tab.id != tab_id {
        return;
    }
    let entry = tab.variant_book.borrow().stash_entry(entry_id).cloned();
    let Some(entry) = entry else {
        return;
    };
    let document = buffer_text(&tab.buffer);
    let cursor = tab.buffer.cursor_position() as usize;
    let insertion = match variants::stash_insertion(&document, cursor, &entry.text) {
        Ok(insertion) => insertion,
        Err(error) => {
            set_variant_status(doc, &error, true);
            return;
        }
    };
    let write = DocumentWriteSnapshot::capture(&tab);
    // Force one gate snapshot exactly like the existing conversation Insert
    // action. The applying guard keeps a failed persistence write from
    // invalidating AI state that still describes the restored buffer.
    *tab.last_edit.borrow_mut() = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(
            (TYPING_BURST_MS + 10) as u64,
        ))
        .unwrap_or_else(std::time::Instant::now);
    tab.snapshots.borrow_mut().gate(document.clone());
    doc.applying.set(true);
    let mut caret = tab.buffer.iter_at_offset(tab.buffer.cursor_position());
    tab.buffer.insert(&mut caret, &insertion);
    tab.buffer.place_cursor(&caret);
    doc.applying.set(false);
    let after = buffer_text(&tab.buffer);
    if after == document {
        restore_document_write(doc, &write);
        set_variant_status(doc, "Insertion produced no document change", true);
        return;
    }
    tab.graph_stale.set(true);
    let rationale = crate::rationale::Rationale::new(
        format!("stash:{}:{}", tab.graph_session, entry_id),
        crate::rationale::RationaleSource::StashedFragment,
        "Insert stashed fragment",
        crate::rationale::RationaleDecision::Inserted,
        Vec::new(),
        document.clone(),
        after.clone(),
    );
    if let Err(error) = record_graph_revision(
        &tab,
        Vec::new(),
        "Stashed fragment",
        &document,
        &after,
        rationale,
    ) {
        restore_document_write(doc, &write);
        set_variant_status(doc, &error, true);
        render_rationale(doc);
        return;
    }
    // The changed handler was guarded during the splice. Now that the
    // durable revision exists, invalidate the AI state for this real write.
    if tab.proposal.borrow().is_some() {
        drop_proposal(doc, &tab, Outcome::Unanswered);
    }
    if !doc.plan_edits.borrow().is_empty() {
        doc.plan_edits.borrow_mut().clear();
        render_plan(doc);
    }
    set_variant_status(doc, "Inserted at caret", false);
    render_rationale_after_write(doc);
}

/// Build the AW-11 read-only pre-send inspector. The toggle lives in the AI
/// panel header; starting a round prepares an exact request and waits for
/// Send or Cancel. The body is selectable but never editable or persisted.
fn build_inspector_ui(doc: &EditorDoc) {
    i18n::toggle(&doc.inspector_toggle, "</> Raw Prompt");
    i18n::tooltip(
        &doc.inspector_toggle,
        "Prepare an exact request for review before sending",
    );
    doc.inspector_panel.set_spacing(6);
    doc.inspector_panel.set_margin_start(12);
    doc.inspector_panel.set_margin_end(12);
    doc.inspector_panel.set_margin_bottom(8);

    i18n::label(
        &doc.inspector_empty,
        "No request prepared for this document yet.",
    );
    doc.inspector_empty.add_css_class("dim-label");
    doc.inspector_empty.set_wrap(true);
    doc.inspector_empty.set_halign(gtk::Align::Start);
    doc.inspector_panel.append(&doc.inspector_empty);

    doc.inspector_text.set_editable(false);
    doc.inspector_text.set_cursor_visible(false);
    doc.inspector_text.set_wrap_mode(gtk::WrapMode::WordChar);
    doc.inspector_text.add_css_class("monospace");
    doc.inspector_text.set_left_margin(8);
    doc.inspector_text.set_right_margin(8);
    doc.inspector_text.set_top_margin(8);
    doc.inspector_text.set_bottom_margin(8);
    doc.inspector_scroller
        .set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    doc.inspector_scroller.set_min_content_height(120);
    doc.inspector_scroller.set_max_content_height(320);
    doc.inspector_scroller.set_child(Some(&doc.inspector_text));
    doc.inspector_scroller.set_visible(false);
    doc.inspector_panel.append(&doc.inspector_scroller);

    doc.inspector_status.set_wrap(true);
    doc.inspector_status.set_halign(gtk::Align::Start);
    doc.inspector_status.set_visible(false);
    doc.inspector_panel.append(&doc.inspector_status);

    i18n::button(&doc.inspector_cancel, "Cancel");
    i18n::button(&doc.inspector_send, "Send");
    doc.inspector_send.add_css_class("suggested-action");
    doc.inspector_actions.set_visible(false);
    doc.inspector_actions.append(&doc.inspector_cancel);
    doc.inspector_actions.append(&doc.inspector_send);
    doc.inspector_panel.append(&doc.inspector_actions);

    i18n::label(
        &doc.inspector_note,
        "Read-only | contains document context | not saved",
    );
    doc.inspector_note.add_css_class("dim-label");
    doc.inspector_note.set_wrap(true);
    doc.inspector_note.set_halign(gtk::Align::Start);
    doc.inspector_panel.append(&doc.inspector_note);
    doc.inspector_panel.set_visible(false);
}

/// The instruct bar (the `instruct` bar): an entry + the Propose
/// button, with the status line below. Hidden until a selection exists.
fn build_instruct_bar(doc: &EditorDoc) -> IntentMenu {
    doc.instruct_bar.set_margin_start(12);
    doc.instruct_bar.set_margin_end(12);
    doc.instruct_bar.set_margin_bottom(8);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    i18n::placeholder(&doc.instruct_entry, "Instruct the AI\u{2026}");
    i18n::tooltip(
        &doc.instruct_entry,
        "Instruction (Ctrl+I opens, Enter proposes)",
    );
    doc.instruct_entry.set_hexpand(true);
    row.append(&doc.instruct_entry);

    let intent_button = doc.intent_button.clone();
    intent_button.set_label(&i18n::tr("Intent menu"));
    i18n::tooltip(
        &intent_button,
        "Apply a pre-filled contract to the current selection",
    );
    let intent_popover = gtk::Popover::new();
    intent_popover.set_has_arrow(true);
    let intent_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    intent_box.set_margin_top(8);
    intent_box.set_margin_bottom(8);
    intent_box.set_margin_start(8);
    intent_box.set_margin_end(8);
    let intent_heading = gtk::Label::new(None);
    i18n::label(&intent_heading, "Selection actions");
    intent_heading.set_xalign(0.0);
    intent_heading.add_css_class("heading");
    intent_box.append(&intent_heading);
    let mut actions = Vec::new();
    // Contract choice 0 is None and choice 1 is the original shorten
    // contract. The registry supplies the remaining eight actions and their
    // picker indices as one tested mapping.
    for (choice_index, contract) in contracts::intent_menu_choices() {
        let action = gtk::Button::new();
        action.add_css_class("flat");
        action.set_halign(gtk::Align::Start);
        i18n::button(&action, &contract.name);
        intent_box.append(&action);
        actions.push((choice_index, contract.name, action));
    }
    intent_popover.set_child(Some(&intent_box));
    intent_button.set_popover(Some(&intent_popover));
    intent_button.set_visible(false);
    intent_button.set_sensitive(false);
    row.append(&intent_button);
    row.append(&doc.propose_button);
    doc.instruct_bar.append(&row);

    doc.instruct_status.set_xalign(0.0);
    doc.instruct_status.set_wrap(true);
    doc.instruct_status.add_css_class("dim-label");
    doc.instruct_status.set_visible(false);
    doc.instruct_bar.append(&doc.instruct_status);

    // The live suggestion view: the streamed text while the
    // model writes — dim, monospace, multi-line (UX-04); extraction
    // still happens only on completion.
    doc.instruct_bar.append(doc.instruct_preview.widget());

    doc.instruct_bar.set_visible(false);
    IntentMenu {
        popover: intent_popover,
        actions,
    }
}

fn current_has_selection(doc: &EditorDoc) -> bool {
    current_tab(doc).is_some_and(|tab| {
        tab.buffer
            .selection_bounds()
            .is_some_and(|(start, end)| end.offset() > start.offset())
    })
}

/// Keep the shared instruction surface and its selection-only menu in sync
/// with the tab that will actually receive the next round. Question mode may
/// show the instruction entry without a selection, but it never shows the
/// intent menu: that menu is an edit action and needs a spanning selection.
fn refresh_intent_menu_state(doc: &EditorDoc, has_selection: bool) {
    let question = doc.question_toggle.is_active();
    doc.intent_button.set_visible(has_selection && !question);
    doc.intent_button
        .set_sensitive(has_selection && !question && !editor_ai_busy(doc));
}

fn refresh_instruct_bar_state(doc: &EditorDoc, has_selection: bool) {
    let question = doc.question_toggle.is_active();
    doc.instruct_bar.set_visible(question || has_selection);
    refresh_intent_menu_state(doc, has_selection);
    refresh_variant_busy_state(doc);
}

fn refresh_current_instruct_bar_state(doc: &EditorDoc) {
    refresh_instruct_bar_state(doc, current_has_selection(doc));
}

/// The live streaming preview (UX-04; audit F06): a monospace TextView
/// in a ScrolledWindow. The single-line ellipsized Label clipped the
/// tail, so waiting carried no readable signal — especially on a slow
/// local model. The TextView reads across lines and FOLLOWS THE TAIL as
/// deltas arrive (unless the user scrolled up — their position is
/// respected). The ScrolledWindow + max-content-height pattern mirrors
/// the assistant's response card; the measured constraint was `Label`
/// max-lines, NOT `TextView`.
struct PreviewView {
    scroll: gtk::ScrolledWindow,
    text: gtk::TextView,
}

impl PreviewView {
    fn new() -> Self {
        let text = gtk::TextView::new();
        text.set_monospace(true);
        text.set_editable(false);
        text.set_cursor_visible(false);
        text.set_wrap_mode(gtk::WrapMode::WordChar);
        text.set_top_margin(4);
        text.set_bottom_margin(4);
        text.add_css_class("dim-label");
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_max_content_height(120);
        // Grow with the content up to the cap, then scroll (a short
        // stream does not waste space; a long one caps at 120px).
        scroll.set_propagate_natural_height(true);
        scroll.set_margin_start(12);
        scroll.set_margin_end(12);
        scroll.set_child(Some(&text));
        Self { scroll, text }
    }

    /// The widget the bar appends (the ScrolledWindow).
    fn widget(&self) -> &gtk::ScrolledWindow {
        &self.scroll
    }

    fn set_visible(&self, visible: bool) {
        self.scroll.set_visible(visible);
    }

    /// Empty the preview (each round starts clean — the rounds never
    /// mix, the existing contract).
    fn clear(&self) {
        self.text.buffer().set_text("");
    }

    /// Append a streaming delta at the tail (no scrolling here — the
    /// pump decides whether to follow the tail, once per tick).
    fn append_text(&self, delta: &str) {
        let buf = self.text.buffer();
        let mut end = buf.end_iter();
        buf.insert(&mut end, delta);
    }

    /// Whether the view sits at the bottom (the follow decision): within
    /// a small threshold — a few px of drift is fine. A view shorter than
    /// the cap (or not yet mapped) is trivially "at the bottom".
    fn is_at_bottom(&self) -> bool {
        match self.text.vadjustment() {
            Some(adj) => adj.value() + adj.page_size() >= adj.upper() - 8.0,
            None => true,
        }
    }

    /// Scroll to the tail. Deferred one main-loop iteration (0 ms) so the
    /// buffer's layout has settled and the vadjustment's `upper` reflects
    /// the new text — the robust GTK auto-scroll pattern (no display to
    /// measure here; the live feel is the designer's session leg).
    fn follow_tail(&self) {
        let text = self.text.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(0), move || {
            if let Some(adj) = text.vadjustment() {
                adj.set_value(adj.upper());
            }
        });
    }
}

fn set_instruct_status(doc: &EditorDoc, msgid: &str, error: bool) {
    i18n::label(&doc.instruct_status, msgid);
    doc.instruct_status.set_visible(!msgid.is_empty());
    doc.instruct_status.remove_css_class("error");
    if error {
        doc.instruct_status.add_css_class("error");
    }
}

// ---------------------------------------------------------------------------
// Variant Tournament (AW-B05) — editor controller
// ---------------------------------------------------------------------------

fn tournament_source(tab: &Tab) -> Option<(usize, usize, String, history::Scope)> {
    let content = buffer_text(&tab.buffer);
    let chars: Vec<char> = content.chars().collect();
    if let Some((start, end)) = tab.buffer.selection_bounds()
        && end.offset() > start.offset()
        && end.offset() as usize <= chars.len()
    {
        let start = start.offset() as usize;
        let end = end.offset() as usize;
        return Some((
            start,
            end,
            chars[start..end].iter().collect(),
            history::Scope::Selection,
        ));
    }
    if chars.is_empty() {
        return None;
    }
    Some((0, chars.len(), content, history::Scope::Document))
}

fn refresh_tournament_controls(doc: &EditorDoc) {
    let session = doc.tournament_state.borrow().clone();
    let busy = editor_ai_busy(doc);
    match session.as_ref() {
        Some(session) => doc
            .tournament_ui
            .refresh_controls(Some(&session.tournament), busy),
        None => doc.tournament_ui.refresh_controls(None, busy),
    }
}

fn render_tournament(doc: &Rc<EditorDoc>) {
    let session = doc.tournament_state.borrow().clone();
    if let Some(session) = session {
        let scope = match session.scope {
            history::Scope::Selection => i18n::msg("Selection"),
            history::Scope::Document => i18n::msg("Whole document"),
            history::Scope::Question => i18n::msg("Question"),
        };
        doc.tournament_ui
            .set_source(&scope, session.source.chars().count());
        doc.tournament_ui
            .render(&session.tournament, &session.scores);
    } else {
        doc.tournament_ui.clear();
    }
    refresh_tournament_controls(doc);
}

fn invalidate_tournament_comparison(doc: &Rc<EditorDoc>) {
    let had_ranking = {
        let mut state = doc.tournament_state.borrow_mut();
        let Some(session) = state.as_mut() else {
            return;
        };
        if session.tournament.continuation().is_some() {
            return;
        }
        let had_ranking = session.tournament.ranking().is_some();
        session.tournament.invalidate_ranking();
        had_ranking
    };
    if had_ranking {
        doc.tournament_ui
            .set_status("Scores or weights changed — compare again", false);
        doc.tournament_ui.set_continuation_enabled(false);
        refresh_tournament_controls(doc);
    }
}

fn clear_tournament(doc: &Rc<EditorDoc>) {
    let round = doc.tournament_round.get();
    doc.tournament_round.set(None);
    doc.tournament_busy.set(false);
    if let Some(round) = round
        && let Some(tab) = tab_by_id(doc, round.tab_id)
        && tab
            .pending_request
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.generation == round.generation)
    {
        cancel_pending_request(doc, &tab);
    }
    doc.tournament_state.borrow_mut().take();
    doc.tournament_ui.clear();
    refresh_ai_controls(doc);
}

fn start_tournament_generation(doc: &Rc<EditorDoc>, tx: &std::sync::mpsc::Sender<TournamentMsg>) {
    if editor_ai_busy(doc) {
        return;
    }
    if doc.tournament_state.borrow().is_some() {
        return;
    }
    if let Err(error) = doc.tournament_ui.weights() {
        doc.tournament_ui.set_error(&error);
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some((start, end, source, scope)) = tournament_source(&tab) else {
        doc.tournament_ui.set_status("Add source text first", true);
        return;
    };
    let document_text = buffer_text(&tab.buffer);
    let target = TabTarget::new(&tab);
    let config = match config_for_step(WorkflowStep::Tournament) {
        Ok(config) => config,
        Err(error) => {
            doc.tournament_ui.set_status(&error, true);
            return;
        }
    };
    let selections = round_selections(doc, tab.id);
    let inspector = begin_request_round(doc, &tab);
    let generation = tab.request_generation.get();
    doc.tournament_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    doc.tournament_busy.set(true);
    refresh_ai_controls(doc);
    doc.tournament_ui
        .set_status("Generating distinct variants…", false);
    let tx = tx.clone();
    relm4::spawn(async move {
        let outcome = ai::generate_tournament_variants_with_inspector(
            &config,
            &selections,
            &source,
            inspector,
        )
        .await;
        let _ = tx.send(TournamentMsg {
            kind: TournamentRequestKind::Generate,
            outcome,
            generation,
            target,
            start,
            end,
            source,
            document_text,
            scope,
            model: config.model.clone(),
        });
    });
}

fn start_tournament_recombination(
    doc: &Rc<EditorDoc>,
    tx: &std::sync::mpsc::Sender<TournamentMsg>,
) {
    if editor_ai_busy(doc) {
        return;
    }
    let session = doc.tournament_state.borrow().clone();
    let Some(session) = session else {
        return;
    };
    let finalists = session.tournament.finalist_variants();
    if finalists.len() != 2 || !tab_target_is_current(doc, &session.target) {
        return;
    }
    let Some(tab) = current_target_tab(doc, &session.target) else {
        return;
    };
    let config = match config_for_step(WorkflowStep::Tournament) {
        Ok(config) => config,
        Err(error) => {
            doc.tournament_ui.set_status(&error, true);
            return;
        }
    };
    let selections = round_selections(doc, tab.id);
    let inspector = begin_request_round(doc, &tab);
    let generation = tab.request_generation.get();
    doc.tournament_round.set(Some(RequestRound {
        tab_id: tab.id,
        generation,
    }));
    doc.tournament_busy.set(true);
    refresh_ai_controls(doc);
    doc.tournament_ui
        .set_status("Recombining the best two variants…", false);
    let tx = tx.clone();
    let source = session.source.clone();
    let document_text = session.document_text.clone();
    let target = session.target.clone();
    let start = session.start;
    let end = session.end;
    let scope = session.scope;
    relm4::spawn(async move {
        let outcome = ai::recombine_tournament_variants_with_inspector(
            &config,
            &selections,
            &source,
            &finalists,
            inspector,
        )
        .await;
        let _ = tx.send(TournamentMsg {
            kind: TournamentRequestKind::Recombine,
            outcome,
            generation,
            target,
            start,
            end,
            source,
            document_text,
            scope,
            model: config.model.clone(),
        });
    });
}

fn handle_tournament_result(doc: &Rc<EditorDoc>, msg: TournamentMsg) {
    let route = route_request_result(
        &doc.tournament_round,
        &msg.target,
        msg.generation,
        current_tab(doc).map(|tab| tab.id),
    );
    finish_request_round(doc, &msg.target, msg.generation);
    if route.complete_round {
        doc.tournament_busy.set(false);
        refresh_ai_controls(doc);
    }
    if !route.complete_round || !route.land_on_current_tab {
        return;
    }
    if matches!(&msg.outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
        doc.tournament_ui
            .set_status("Request cancelled before sending.", false);
        return;
    }

    match msg.kind {
        TournamentRequestKind::Generate => {
            let drafts = match msg.outcome {
                Ok(drafts) => drafts,
                Err(error) => {
                    doc.tournament_ui.set_error(&error);
                    return;
                }
            };
            let mut tournament = match Tournament::new(&msg.source) {
                Ok(tournament) => tournament,
                Err(error) => {
                    doc.tournament_ui.set_error(&error);
                    return;
                }
            };
            if let Err(error) = tournament.add_initial_round(drafts) {
                doc.tournament_ui.set_error(&error);
                return;
            }
            let tournament_target_id = msg.target.id;
            let mut models = BTreeMap::new();
            for variant in tournament.current_round() {
                models.insert(variant.id.clone(), msg.model.clone());
            }
            *doc.tournament_state.borrow_mut() = Some(TournamentSession {
                graph_session: uuid::Uuid::new_v4().to_string(),
                target: msg.target,
                start: msg.start,
                end: msg.end,
                source: msg.source,
                document_text: msg.document_text,
                scope: msg.scope,
                tournament,
                scores: BTreeMap::new(),
                models,
            });
            record_tournament_graph(doc, tournament_target_id);
            render_tournament(doc);
            doc.tournament_ui.set_status(
                "Variants generated — score each criterion, then compare",
                false,
            );
        }
        TournamentRequestKind::Recombine => {
            let drafts = match msg.outcome {
                Ok(drafts) => drafts,
                Err(error) => {
                    doc.tournament_ui.set_error(&error);
                    return;
                }
            };
            let model = msg.model.clone();
            let result = {
                let mut state = doc.tournament_state.borrow_mut();
                let Some(session) = state.as_mut() else {
                    return;
                };
                if session.target.id != msg.target.id || session.source != msg.source {
                    return;
                }
                session.tournament.recombine(drafts).map(|_| {
                    session.scores.clear();
                    for variant in session.tournament.current_round() {
                        session.models.insert(variant.id.clone(), model.clone());
                    }
                })
            };
            if let Err(error) = result {
                doc.tournament_ui.set_error(&error);
                return;
            }
            record_tournament_graph(doc, msg.target.id);
            render_tournament(doc);
            doc.tournament_ui.set_status(
                "Round two generated — score, compare, then choose a variant",
                false,
            );
        }
    }
}

fn choose_tournament_variant(doc: &Rc<EditorDoc>, id: String) {
    if editor_ai_busy(doc) {
        return;
    }
    let session = doc.tournament_state.borrow().clone();
    let Some(session) = session else {
        return;
    };
    if !tab_target_is_current(doc, &session.target) {
        doc.tournament_ui
            .set_status("Return to the tournament's source tab first", true);
        return;
    }
    let Some(tab) = current_target_tab(doc, &session.target) else {
        return;
    };
    let content = buffer_text(&tab.buffer);
    let chars: Vec<char> = content.chars().collect();
    if session.start > session.end
        || session.end > chars.len()
        || chars[session.start..session.end].iter().collect::<String>() != session.source
    {
        doc.tournament_ui.set_status(
            "The source changed — start a new tournament instead of applying this variant",
            true,
        );
        return;
    }
    let chosen = {
        let mut state = doc.tournament_state.borrow_mut();
        let Some(session) = state.as_mut() else {
            return;
        };
        match session.tournament.choose_continuation(&id) {
            Ok(chosen) => chosen,
            Err(error) => {
                doc.tournament_ui.set_error(&error);
                return;
            }
        }
    };
    let Some(model) = session.models.get(&chosen.id).cloned() else {
        doc.tournament_ui.set_status(
            "The selected variant has no model snapshot — start a new tournament",
            true,
        );
        return;
    };
    let proposal = ai::proposal_from_replacement(&session.source, chosen.text.clone());
    let instruction = format!(
        "Variant tournament — {} — {}",
        chosen.name, chosen.intended_effect
    );
    if let Some(old) = tab.proposal.borrow_mut().take() {
        record_pending(doc, &old, Outcome::Unanswered);
    }
    let review = diff_review::DiffReview::new(&session.source, &proposal.replacement);
    let pending = PendingProposal {
        id: uuid::Uuid::new_v4().to_string(),
        contract: None,
        proposal,
        review,
        start: session.start,
        end: session.end,
        original_source: session.source.clone(),
        recipe: None,
        instruction,
        model,
        thread_key: tab_history_key(&tab),
        scope: session.scope,
        graph_parents: vec![tab_tournament_graph_id(&session, &chosen.id)],
    };
    *tab.proposal.borrow_mut() = Some(pending.clone());
    render_diff(doc, &pending);
    doc.diff_panel.set_visible(true);
    refresh_panel_signal(doc);
    render_tournament(doc);
    doc.tournament_ui.set_status(
        "Variant selected — review the proposal, then Accept or Reject",
        false,
    );
}

// ---------------------------------------------------------------------------
// The AI panel (UX-05; audit F02) — the chip, the signal, the reveal
// ---------------------------------------------------------------------------

/// The pending-proposal signal on the panel toggle (UX-05): the toggle
/// carries the accent when a proposal waits behind a collapsed panel —
/// no silent state (the user opens the panel to act on it). The accent
/// is the theme's own `suggested-action` styling — no painted constant
/// ships (rule 9).
fn set_panel_signal(toggle: &gtk::ToggleButton, on: bool) {
    if on {
        toggle.add_css_class("suggested-action");
    } else {
        toggle.remove_css_class("suggested-action");
    }
}

/// Refresh the panel signal from the state (UX-05): a proposal that
/// waits behind a COLLAPSED panel signals; with the panel open, the diff
/// review is right there (no signal). Called wherever the proposal or the
/// panel's visibility changes — the signal never goes stale. UX-F3: the
/// state is the CURRENT tab's proposal (a background tab's waits behind
/// its own tab, not the toggle).
fn refresh_panel_signal(doc: &EditorDoc) {
    let waiting = proposal_waits(!doc.split.shows_sidebar(), current_proposal(doc).is_some());
    set_panel_signal(&doc.panel_toggle, waiting);
}

/// The scope chip decision (PURE — the emitted-event probe): the chip
/// states what the NEXT turn will be (DEC-0057 §4.2) — the question
/// override wins over the selection (the scope is never a guess), the
/// selection size rides the Selection state, no selection is the whole
/// document. The display call re-states the literals at its own call
/// site (the xgettext extraction contract — a msgid behind a function
/// return is invisible to the pot).
#[derive(Debug, PartialEq)]
enum ChipState {
    Question,
    Selection(usize),
    Document,
}

fn chip_decision(selection_chars: Option<usize>, question: bool) -> ChipState {
    if question {
        ChipState::Question
    } else if let Some(count) = selection_chars {
        ChipState::Selection(count)
    } else {
        ChipState::Document
    }
}

/// The panel header's scope chip (UX-05, UX-08): what the next turn
/// acts on — the selection (with its size), the whole document, or the
/// question override. This chip is the thread's scope statement (the
/// plan's §4.2): the scope is never a guess.
fn update_panel_chip(doc: &EditorDoc) {
    let tab = current_tab(doc);
    update_panel_chip_for_tab(doc, tab.as_deref());
}

fn update_panel_chip_for_tab(doc: &EditorDoc, tab: Option<&Tab>) {
    let chars = tab.and_then(|tab| {
        tab.buffer.selection_bounds().and_then(|(start, end)| {
            (end.offset() > start.offset())
                .then(|| tab.buffer.text(&start, &end, true).chars().count())
        })
    });
    match chip_decision(chars, doc.question_toggle.is_active()) {
        ChipState::Question => i18n::label(&doc.chip, "Question"),
        ChipState::Selection(count) => i18n::label_fmt(
            &doc.chip,
            "Selection \u{00b7} {count} characters",
            vec![("count".to_string(), count.to_string())],
        ),
        ChipState::Document => i18n::label(&doc.chip, "Whole document"),
    }
}

/// Reveal the AI panel (UX-05): a flow surface became visible — the
/// panel opens so the surface is reachable, and the chip + signal refresh
/// to the fresh state. Idempotent (opening an open panel is a no-op that
/// still refreshes the chip — a selection may have changed).
fn reveal_panel(doc: &EditorDoc) {
    doc.split.set_show_sidebar(true);
    update_panel_chip(doc);
    refresh_panel_signal(doc);
}

// ---------------------------------------------------------------------------
// Search & replace — the search bar builders and the search flow
// ---------------------------------------------------------------------------

/// The search bar: two rows — the query row (entry + case toggle +
/// counter + prev/next + close) and the replace row (entry + Replace +
/// Replace all). Built once, hidden until Ctrl+F/Ctrl+H; same below-the-
/// text pattern as the instruct and plan bars. Returns the three row
/// buttons (the build_diff_panel pattern — main()'s wiring connects them).
fn build_search_bar(doc: &EditorDoc) -> (gtk::Button, gtk::Button, gtk::Button) {
    doc.search_bar.set_margin_start(12);
    doc.search_bar.set_margin_end(12);
    doc.search_bar.set_margin_bottom(4);

    let query_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    i18n::placeholder(&doc.search_entry, "Search in document");
    i18n::tooltip(&doc.search_entry, "Find in document (Ctrl+F)");
    doc.search_entry.set_hexpand(true);
    query_row.append(&doc.search_entry);

    // The case toggle carries the conventional "Aa" symbol — NOT a
    // translatable word (same class as the dirty dot: a symbol, the
    // tooltip carries the meaning).
    doc.case_toggle.set_label("Aa");
    i18n::tooltip(&doc.case_toggle, "Match case (Aa)");
    query_row.append(&doc.case_toggle);

    doc.search_counter.set_xalign(0.5);
    doc.search_counter.add_css_class("dim-label");
    doc.search_counter.set_visible(false);
    query_row.append(&doc.search_counter);

    let prev_button = gtk::Button::from_icon_name("go-up-symbolic");
    i18n::tooltip(&prev_button, "Previous match (Shift+F3)");
    query_row.append(&prev_button);
    let next_button = gtk::Button::from_icon_name("go-down-symbolic");
    i18n::tooltip(&next_button, "Next match (F3)");
    query_row.append(&next_button);

    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    i18n::tooltip(&close_button, "Close search (Esc)");
    query_row.append(&close_button);
    doc.search_bar.append(&query_row);

    let replace_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    i18n::placeholder(&doc.replace_entry, "Replace with");
    i18n::tooltip(&doc.replace_entry, "Replace in document (Ctrl+H)");
    doc.replace_entry.set_hexpand(true);
    replace_row.append(&doc.replace_entry);
    replace_row.append(&doc.replace_button);
    replace_row.append(&doc.replace_all_button);
    doc.search_bar.append(&replace_row);

    doc.search_bar.set_visible(false);
    (prev_button, next_button, close_button)
}

/// The theme accent as RGBA — resolved through the window's StyleContext
/// on every call (the dark/light switch re-paints the tags without a
/// restart). The fallback fires only when the theme resolves no accent
/// at all (a non-libadwaita theme); it is the layer's only painted value.
fn search_accent(doc: &EditorDoc) -> gtk::gdk::RGBA {
    doc.window
        .style_context()
        .lookup_color("@accent_color")
        .unwrap_or_else(|| gtk::gdk::RGBA::new(0.22, 0.55, 0.95, 1.0))
}

/// The search tag layer on the buffer: create the two tags once (the
/// first search), re-style them from the CURRENT theme accent on every
/// call (the scheme switch). Tags are not buffer edits — the dirty flag
/// and the undo stack never see them.
fn ensure_search_tags(doc: &EditorDoc, tab: &Tab) {
    let table = tab.buffer.tag_table();
    let accent = search_accent(doc);
    match table.lookup(SEARCH_HIT_TAG) {
        Some(tag) => {
            tag.set_priority(SEARCH_TAG_PRIORITY);
            tag.set_background_rgba(Some(&accent.with_alpha(SEARCH_HIT_ALPHA)));
        }
        None => {
            let tag = gtk::TextTag::builder()
                .name(SEARCH_HIT_TAG)
                .background_rgba(&accent.with_alpha(SEARCH_HIT_ALPHA))
                .build();
            tag.set_priority(SEARCH_TAG_PRIORITY);
            table.add(&tag);
        }
    }
    match table.lookup(SEARCH_CURRENT_TAG) {
        Some(tag) => {
            tag.set_priority(SEARCH_TAG_PRIORITY);
            tag.set_background_rgba(Some(&accent.with_alpha(SEARCH_CURRENT_ALPHA)));
        }
        None => {
            let tag = gtk::TextTag::builder()
                .name(SEARCH_CURRENT_TAG)
                .background_rgba(&accent.with_alpha(SEARCH_CURRENT_ALPHA))
                .background_full_height(true)
                .build();
            tag.set_priority(SEARCH_TAG_PRIORITY);
            table.add(&tag);
        }
    }
}

/// Remove every search tag from the buffer (the bar closing or a tab
/// switch: stale highlights die with the state).
fn clear_search_tags(tab: &Tab) {
    let start = tab.buffer.start_iter();
    let end = tab.buffer.end_iter();
    tab.buffer.remove_tag_by_name(SEARCH_HIT_TAG, &start, &end);
    tab.buffer
        .remove_tag_by_name(SEARCH_CURRENT_TAG, &start, &end);
}

/// Re-run the search over the CURRENT buffer and repaint: the matches,
/// the hit tags, the current tag and the counter. `keep_current` keeps
/// the navigation index (a buffer change clamps it); a query/case change
/// passes false (the index belongs to the old match list). `scroll` moves
/// the view to the current match (navigation and replaces scroll; plain
/// refreshes do not).
fn refresh_search(doc: &Rc<EditorDoc>, keep_current: bool, scroll: bool) {
    if !doc.search_bar.is_visible() {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    ensure_search_tags(doc, &tab);
    let (query, case_sensitive) = {
        let st = doc.search_state.borrow();
        (st.query.clone(), st.case_sensitive)
    };
    let text = buffer_text(&tab.buffer);
    let matches = find_matches(&text, &query, case_sensitive);
    {
        let mut st = doc.search_state.borrow_mut();
        st.matches = matches;
        st.current = if keep_current {
            st.current.min(st.matches.len().saturating_sub(1))
        } else {
            0
        };
    }
    paint_search(doc, &tab, scroll);
}

/// Paint the match list: clear the old tags, apply the hit tags, mark
/// the current match, update the counter, and scroll when asked.
fn paint_search(doc: &Rc<EditorDoc>, tab: &Tab, scroll: bool) {
    clear_search_tags(tab);
    let st = doc.search_state.borrow();
    for (i, &(s, e)) in st.matches.iter().enumerate() {
        let ts = tab.buffer.iter_at_offset(s as i32);
        let te = tab.buffer.iter_at_offset(e as i32);
        tab.buffer.apply_tag_by_name(SEARCH_HIT_TAG, &ts, &te);
        if i == st.current && !st.matches.is_empty() {
            tab.buffer.apply_tag_by_name(SEARCH_CURRENT_TAG, &ts, &te);
        }
    }
    // The counter: no query stays quiet, no matches says so, otherwise
    // the position of the current match (placeholders survive the
    // translation — the coverage test enforces it).
    if st.query.is_empty() {
        doc.search_counter.set_text("");
        doc.search_counter.set_visible(false);
    } else if st.matches.is_empty() {
        i18n::label(&doc.search_counter, "No matches");
        doc.search_counter.set_visible(true);
    } else {
        i18n::label_fmt(
            &doc.search_counter,
            "{current} of {total}",
            vec![
                ("current".to_string(), (st.current + 1).to_string()),
                ("total".to_string(), st.matches.len().to_string()),
            ],
        );
        doc.search_counter.set_visible(true);
    }
    if scroll && let Some(&(s, _)) = st.matches.get(st.current) {
        let mut iter = tab.buffer.iter_at_offset(s as i32);
        tab.view.scroll_to_iter(&mut iter, 0.25, false, 0.0, 0.0);
    }
}

/// Navigate to the next/previous match (F3 / Shift+F3, Enter in the
/// query entry) — wraps at both ends.
fn move_current_match(doc: &Rc<EditorDoc>, forward: bool) {
    if !doc.search_bar.is_visible() {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let total = doc.search_state.borrow().matches.len();
    if total == 0 {
        return;
    }
    let current = doc.search_state.borrow().current;
    let next = next_current(current, total, forward);
    doc.search_state.borrow_mut().current = next;
    paint_search(doc, &tab, true);
}

/// Open the search bar (Ctrl+F / Ctrl+H): prefill the query from the
/// current selection when the entry is empty (the GNOME-Text-Editor
/// behaviour), reveal, focus, and run the first search.
fn open_search(doc: &Rc<EditorDoc>, focus_replace: bool) {
    if doc.search_entry.text().is_empty()
        && let Some(tab) = current_tab(doc)
        && let Some((s, e)) = tab.buffer.selection_bounds()
        && e.offset() > s.offset()
    {
        let text = buffer_text(&tab.buffer);
        let chars: Vec<char> = text.chars().collect();
        let sel: String = chars[s.offset() as usize..e.offset() as usize]
            .iter()
            .collect();
        if !sel.is_empty() {
            doc.search_entry.set_text(&sel);
        }
    }
    doc.search_bar.set_visible(true);
    if focus_replace {
        doc.replace_entry.grab_focus();
    } else {
        doc.search_entry.grab_focus();
    }
    refresh_search(doc, false, false);
}

/// Close the search bar (Esc / the close button): hide, clear the query,
/// the replace field and the state, and kill the tags on the current
/// buffer. Focus returns to the text surface (the caller's chain decides
/// — a tab switch does not re-focus).
fn close_search(doc: &Rc<EditorDoc>) {
    doc.search_bar.set_visible(false);
    doc.search_entry.set_text("");
    doc.replace_entry.set_text("");
    {
        let mut st = doc.search_state.borrow_mut();
        st.query.clear();
        st.case_sensitive = doc.case_toggle.is_active();
        st.matches.clear();
        st.current = 0;
    }
    if let Some(tab) = current_tab(doc) {
        clear_search_tags(&tab);
    }
}

/// Replace the CURRENT match (the Replace button / Enter in the replace
/// field): the write rides the undo gate (write_document_text), then the
/// search re-runs and the caret lands on the first match at or after the
/// replacement — the next occurrence, never the same offset twice.
fn replace_current(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let replacement = doc.replace_entry.text();
    let (start, end, caret) = {
        let st = doc.search_state.borrow();
        match st.matches.get(st.current) {
            Some(&(s, e)) => (s, e, s + replacement.chars().count()),
            None => return,
        }
    };
    let text = buffer_text(&tab.buffer);
    let new_text = splice_at_chars(&text, start, end, &replacement);
    if !write_document_text(doc, &new_text) {
        return;
    }
    refresh_search(doc, false, false);
    let mut st = doc.search_state.borrow_mut();
    if let Some(idx) = first_match_at_or_after(&st.matches, caret) {
        st.current = idx;
    }
    drop(st);
    if let Some(tab) = current_tab(doc) {
        paint_search(doc, &tab, true);
    }
    eprintln!("[re-gestalt] editor: replaced one occurrence");
}

/// Replace every match (the Replace all button): one gated write for the
/// whole pass (one undo step — the count rides the log, never a guess).
fn replace_all_occurrences(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let replacement = doc.replace_entry.text();
    let (query, case_sensitive) = {
        let st = doc.search_state.borrow();
        (st.query.clone(), st.case_sensitive)
    };
    if query.is_empty() {
        return;
    }
    let text = buffer_text(&tab.buffer);
    let (new_text, count) = replace_all(&text, &query, &replacement, case_sensitive);
    if count == 0 {
        return;
    }
    if !write_document_text(doc, &new_text) {
        return;
    }
    refresh_search(doc, false, false);
    eprintln!("[re-gestalt] editor: replaced {count} occurrences");
}

// ---------------------------------------------------------------------------
// Markdown highlighting (NR-41) — the tag layer on the buffer
// ---------------------------------------------------------------------------

/// The debounce of the re-tag: one timer per typing burst — the tags
/// follow the text a moment after the last keystroke (the house pattern:
/// the snapshot burst uses the same idea at 750 ms). The tags are never
/// an edit, so a late re-tag can never touch the dirty flag.
const MD_RETAG_MS: u64 = 150;

/// The format palette, resolved from the theme on every re-tag (the
/// dark/light switch re-paints without a restart — the same contract as
/// the search layer). The fallbacks fire only when the theme resolves no
/// such color at all (a non-libadwaita theme); they are the layer's only
/// painted values (rule 9).
struct MdPalette {
    accent: gtk::gdk::RGBA,
    fg: gtk::gdk::RGBA,
}

/// The alphas of the format layer: the code pill, the dimmed link URL,
/// the muted list marker — all over the theme's own colors.
const MD_CODE_BG_ALPHA: f32 = 0.1;
const MD_URL_ALPHA: f32 = 0.55;
const MD_MARKER_ALPHA: f32 = 0.45;

fn md_palette(doc: &EditorDoc) -> MdPalette {
    let ctx = doc.window.style_context();
    MdPalette {
        accent: ctx
            .lookup_color("@accent_color")
            .unwrap_or_else(|| gtk::gdk::RGBA::new(0.22, 0.55, 0.95, 1.0)),
        fg: ctx
            .lookup_color("@window_fg_color")
            .unwrap_or_else(|| gtk::gdk::RGBA::new(0.8, 0.8, 0.8, 1.0)),
    }
}

/// Style one format tag from the CURRENT palette (the create and the
/// re-style path run the same function — one source of truth for the
/// look of each kind).
fn style_md_tag(tag: &gtk::TextTag, kind: MdKind, p: &MdPalette) {
    match kind {
        MdKind::Heading => {
            tag.set_weight(700); // PANGO_WEIGHT_BOLD
            tag.set_scale(1.12);
        }
        MdKind::Bold => tag.set_weight(700), // PANGO_WEIGHT_BOLD
        MdKind::Italic => tag.set_style(gtk::pango::Style::Italic),
        MdKind::Code | MdKind::CodeBlock => {
            tag.set_family(Some("monospace"));
            tag.set_background_rgba(Some(&p.fg.with_alpha(MD_CODE_BG_ALPHA)));
        }
        MdKind::LinkText => tag.set_foreground_rgba(Some(&p.accent)),
        MdKind::LinkUrl => tag.set_foreground_rgba(Some(&p.accent.with_alpha(MD_URL_ALPHA))),
        MdKind::ListMarker => tag.set_foreground_rgba(Some(&p.fg.with_alpha(MD_MARKER_ALPHA))),
        MdKind::Strike => tag.set_strikethrough(true),
    }
}

/// Create (once) or re-style the format tags from the CURRENT palette.
/// Tags are not buffer edits: applying them fires neither `changed` nor
/// the dirty flag — measured from the GTK4 source (gtktextbuffer.c:
/// `real_apply_tag` only touches the btree; CHANGED emits from the
/// insert/delete paths alone), so the re-tag can never feed itself and
/// the explicit-save contract stays intact.
fn ensure_md_tags(doc: &EditorDoc, tab: &Tab) {
    let table = tab.buffer.tag_table();
    let p = md_palette(doc);
    for kind in MD_KINDS {
        match table.lookup(md_tag_name(kind)) {
            Some(tag) => style_md_tag(&tag, kind, &p),
            None => {
                let tag = gtk::TextTag::builder().name(md_tag_name(kind)).build();
                table.add(&tag);
                style_md_tag(&tag, kind, &p);
            }
        }
    }
}

fn ensure_inline_tag(tab: &Tab) {
    let table = tab.buffer.tag_table();
    if table.lookup(INLINE_MARKER_TAG).is_some() {
        return;
    }
    let tag = gtk::TextTag::builder().name(INLINE_MARKER_TAG).build();
    tag.set_invisible(true);
    // Keep syntax hiding above search and format tags; the underlying text
    // and all other tag ranges remain intact.
    tag.set_priority(100);
    table.add(&tag);
}

fn clear_inline_tags(tab: &Tab) {
    let start = tab.buffer.start_iter();
    let end = tab.buffer.end_iter();
    tab.buffer
        .remove_tag_by_name(INLINE_MARKER_TAG, &start, &end);
}

/// Re-run the markdown parse over the buffer and repaint the format
/// layer: remove every format tag, then apply the current spans. The
/// tags live per buffer — a closed tab takes them with it, a tab switch
/// keeps them where they belong. Inline mode adds only invisible syntax
/// tags; it never changes the source text.
fn retag_markdown(doc: &Rc<EditorDoc>, tab: &Tab) {
    ensure_md_tags(doc, tab);
    let start = tab.buffer.start_iter();
    let end = tab.buffer.end_iter();
    for kind in MD_KINDS {
        tab.buffer
            .remove_tag_by_name(md_tag_name(kind), &start, &end);
    }
    let source = buffer_text(&tab.buffer);
    for (s, e, kind) in markdown_spans(&source) {
        let ts = tab.buffer.iter_at_offset(s as i32);
        let te = tab.buffer.iter_at_offset(e as i32);
        tab.buffer.apply_tag_by_name(md_tag_name(kind), &ts, &te);
    }
    ensure_inline_tag(tab);
    clear_inline_tags(tab);
    if doc.view_mode.get() == EditorView::Inline {
        for (s, e) in inline_markdown::hidden_spans(&source) {
            let ts = tab.buffer.iter_at_offset(s as i32);
            let te = tab.buffer.iter_at_offset(e as i32);
            tab.buffer.apply_tag_by_name(INLINE_MARKER_TAG, &ts, &te);
        }
    }
}

fn refresh_markdown(doc: &Rc<EditorDoc>) {
    let tabs = doc.tabs.borrow().clone();
    for tab in tabs {
        retag_markdown(doc, &tab);
    }
}

/// The diff panel: the hunk list (the paint-the-hunks contract
/// — the UI never diffs, it shows what `diff_selection` computed) plus
/// Accept/Reject. Built once; rows are refilled per proposal. Returns the
/// two action buttons (main()'s wiring connects them).
fn build_diff_panel(doc: &EditorDoc) -> (gtk::Button, gtk::Button) {
    doc.diff_panel.set_margin_start(12);
    doc.diff_panel.set_margin_end(12);
    doc.diff_panel.set_margin_bottom(8);

    let title = gtk::Label::new(None);
    i18n::label(&title, "Proposed change");
    title.set_xalign(0.0);
    title.add_css_class("heading");
    doc.diff_panel.append(&title);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(220);
    scroller.set_min_content_height(60);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&doc.diff_rows));
    doc.diff_panel.append(&scroller);

    let review_status = doc.diff_review_status.clone();
    review_status.set_wrap(true);
    review_status.set_xalign(0.0);
    review_status.add_css_class("dim-label");
    doc.diff_panel.append(&review_status);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let apply_approved = doc.diff_apply_approved.clone();
    i18n::button(&apply_approved, "Apply approved");
    i18n::tooltip(
        &apply_approved,
        "Apply only changes accepted in the detailed review",
    );
    apply_approved.set_sensitive(false);
    actions.append(&apply_approved);
    let accept = gtk::Button::new();
    i18n::button(&accept, "Accept all");
    accept.add_css_class("suggested-action");
    i18n::tooltip(&accept, "Accept the complete proposal (Alt+Y)");
    let reject = gtk::Button::new();
    i18n::button(&reject, "Reject all");
    i18n::tooltip(&reject, "Reject the complete proposal (Esc)");
    actions.append(&accept);
    actions.append(&reject);
    doc.diff_panel.append(&actions);

    doc.diff_panel.set_visible(false);
    (accept, reject)
}

/// Paint one diff line (the paint-the-hunks shape: "+ "/"- " marker, equal
/// dim, monospace) — shared by the proposal panel and the plan
/// checklist. The complement: inside a CHANGED line the words that
/// actually moved are UNDERLINED (the word spans the ai core computed —
/// the line hunks stay the structure, the UI still never diffs).
fn hunk_label(hunk: &ai::DiffHunk) -> gtk::Label {
    let (marker, text, css, spans, moved): (&str, &String, &str, &[ai::WordSpan], &str) =
        match hunk.kind.as_str() {
            "removed" => (
                "-",
                &hunk.old,
                "error",
                hunk.words_old.as_slice(),
                "removed",
            ),
            "added" => (
                "+",
                &hunk.new,
                "success",
                hunk.words_new.as_slice(),
                "added",
            ),
            _ => (" ", &hunk.new, "dim-label", &[], ""),
        };
    let body = if text.is_empty() {
        String::new()
    } else {
        text.trim_end().to_string()
    };
    let label = gtk::Label::new(Some(&format!("{marker} {body}")));
    label.set_xalign(0.0);
    label.set_selectable(true);
    label.add_css_class("monospace");
    label.add_css_class(css);
    if !spans.is_empty() && !body.is_empty() {
        let attrs = gtk::pango::AttrList::new();
        // The spans cover the hunk body BEFORE trimming; the label shows
        // "{marker} " (2 bytes) + the trimmed body — clamp to what is
        // actually on screen.
        let prefix = 2i32;
        let mut offset = 0usize;
        for span in spans {
            let start = offset;
            offset += span.text.len();
            if span.kind != moved || start >= body.len() {
                continue;
            }
            let end = offset.min(body.len());
            // pango 0.22 API (measured): typed attributes are one
            // AttrInt with constructors; the range setters live on the
            // Attribute base.
            let underline = gtk::pango::AttrInt::new_underline(gtk::pango::Underline::Single);
            let mut attr: gtk::pango::Attribute = underline.into();
            attr.set_start_index((start + prefix as usize) as u32);
            attr.set_end_index((end + prefix as usize) as u32);
            attrs.insert(attr);
        }
        label.set_attributes(Some(&attrs));
    }
    label
}

/// The rows a contract report contributes to a result surface. Keeping
/// this pure makes the violation-surfacing contract testable without GTK.
fn contract_report_rows(report: &contracts::ContractReport) -> Vec<&contracts::RuleResult> {
    report.rules.iter().collect()
}

/// Append the complete report, including every violated and unverified
/// rule, to a diff or recorded-turn surface.
fn append_contract_report(parent: &gtk::Box, report: &contracts::ContractReport) {
    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Contract validation");
    heading.set_xalign(0.0);
    heading.add_css_class("heading");
    parent.append(&heading);
    let contract_name = gtk::Label::new(None);
    i18n::label(&contract_name, &report.contract_name);
    contract_name.set_xalign(0.0);
    contract_name.add_css_class("dim-label");
    parent.append(&contract_name);
    if let Some(budget) = report.budget {
        let budget_label = gtk::Label::new(None);
        i18n::label(&budget_label, budget.name());
        budget_label.set_xalign(0.0);
        budget_label.add_css_class("dim-label");
        parent.append(&budget_label);
    }
    for result in contract_report_rows(report) {
        append_rule_result(parent, result);
    }
}

/// Render one persisted rule without turning its status into a new validation
/// claim. The ledger uses this same row for recorded contract results.
fn append_rule_result(parent: &gtk::Box, result: &contracts::RuleResult) {
    let status_msgid = match result.status {
        RuleStatus::Passed => i18n::msgid("Passed"),
        RuleStatus::Violated => i18n::msgid("Violated"),
        RuleStatus::IntentNotVerified => i18n::msgid("Intent \u{2014} not verified"),
    };
    let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let rule_label = gtk::Label::new(None);
    i18n::label(&rule_label, &result.label);
    rule_label.set_xalign(0.0);
    rule_label.set_hexpand(true);
    rule_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    rule_label.set_selectable(true);
    head.append(&rule_label);
    let status_label = gtk::Label::new(None);
    i18n::label(&status_label, status_msgid);
    status_label.add_css_class(match result.status {
        RuleStatus::Passed => "success",
        RuleStatus::Violated => "error",
        RuleStatus::IntentNotVerified => "dim-label",
    });
    head.append(&status_label);
    row.append(&head);
    let detail_label = gtk::Label::new(None);
    let args: Vec<(String, String)> = result
        .detail_args
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    i18n::label_fmt(&detail_label, &result.detail, args);
    detail_label.set_xalign(0.0);
    detail_label.set_wrap(true);
    detail_label.set_selectable(true);
    row.append(&detail_label);
    parent.append(&row);
}

fn review_decision_msgid(decision: ChangeDecision) -> &'static str {
    match decision {
        ChangeDecision::Pending => i18n::msgid("Pending"),
        ChangeDecision::Accepted => i18n::msgid("Accepted"),
        ChangeDecision::Rejected => i18n::msgid("Rejected"),
    }
}

fn approved_subset_can_write(report: Option<&contracts::ContractReport>, partial: bool) -> bool {
    // Accept all deliberately retains the existing full-proposal behavior.
    // Only an actually partial subset gets the additional violation guard.
    !partial || report.is_none_or(|report| !report.has_violations())
}

fn refresh_diff_review_controls(
    doc: &EditorDoc,
    proposal: &PendingProposal,
    report: Option<&contracts::ContractReport>,
    subset_validation_valid: bool,
) {
    let (accepted, rejected, pending) = proposal.review.counts();
    i18n::label_fmt(
        &doc.diff_review_status,
        "{accepted} accepted · {rejected} rejected · {pending} pending",
        vec![
            ("accepted".to_string(), accepted.to_string()),
            ("rejected".to_string(), rejected.to_string()),
            ("pending".to_string(), pending.to_string()),
        ],
    );
    doc.diff_review_status
        .set_visible(!proposal.review.changes.is_empty());
    // Every Apply revalidates the exact approved subset before it writes. A
    // failed validation never falls back to the full proposal's report, and a
    // violated partial subset is never written silently.
    let partial = rejected > 0 || pending > 0;
    doc.diff_apply_approved.set_sensitive(
        accepted > 0 && subset_validation_valid && approved_subset_can_write(report, partial),
    );
}

/// Change one decision without writing the source. Choosing the active
/// decision again returns the row to Pending; Apply approved remains a separate
/// explicit document-write action.
fn toggle_review_decision(doc: &Rc<EditorDoc>, tab_id: u64, index: usize, desired: ChangeDecision) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    if tab.id != tab_id {
        return;
    }
    let updated = {
        let mut slot = tab.proposal.borrow_mut();
        let Some(pending) = slot.as_mut() else {
            return;
        };
        let current = pending
            .review
            .changes
            .get(index)
            .map(|change| change.decision);
        let next = if current == Some(desired) {
            ChangeDecision::Pending
        } else {
            desired
        };
        if !pending.review.set_decision(index, next) {
            return;
        }
        pending.clone()
    };
    render_diff(doc, &updated);
}

fn review_row(
    doc: &Rc<EditorDoc>,
    tab_id: u64,
    index: usize,
    change: &diff_review::ReviewChange,
    allow_partial: bool,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
    row.set_margin_start(6);
    row.set_margin_end(6);
    row.set_margin_top(4);
    row.set_margin_bottom(4);

    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title = gtk::Label::new(None);
    i18n::label_fmt(
        &title,
        "Change {index}",
        vec![("index".to_string(), (index + 1).to_string())],
    );
    title.set_xalign(0.0);
    title.set_hexpand(true);
    head.append(&title);
    let state = gtk::Label::new(None);
    i18n::label(&state, review_decision_msgid(change.decision));
    state.add_css_class("dim-label");
    head.append(&state);
    row.append(&head);

    let old = gtk::Label::new(Some(&format!("- {}", change.old.trim_end())));
    old.set_xalign(0.0);
    old.set_selectable(true);
    old.set_wrap(true);
    old.add_css_class("monospace");
    old.add_css_class("error");
    row.append(&old);
    let new = gtk::Label::new(Some(&format!("+ {}", change.new.trim_end())));
    new.set_xalign(0.0);
    new.set_selectable(true);
    new.set_wrap(true);
    new.add_css_class("monospace");
    new.add_css_class("success");
    row.append(&new);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let accept = gtk::Button::new();
    i18n::button(&accept, "Accept");
    i18n::tooltip(&accept, "Accept this change; choose again to reset");
    let reject = gtk::Button::new();
    i18n::button(&reject, "Reject");
    i18n::tooltip(&reject, "Reject this change; choose again to reset");
    accept.set_sensitive(allow_partial);
    reject.set_sensitive(allow_partial);
    {
        let doc = doc.clone();
        accept.connect_clicked(move |_| {
            toggle_review_decision(&doc, tab_id, index, ChangeDecision::Accepted);
        });
    }
    {
        let doc = doc.clone();
        reject.connect_clicked(move |_| {
            toggle_review_decision(&doc, tab_id, index, ChangeDecision::Rejected);
        });
    }
    actions.append(&accept);
    actions.append(&reject);
    row.append(&actions);
    row
}

/// Revalidate the exact approved subset for both display and the write guard.
/// Recipe follow-ups participate in the same report, so a partial apply cannot
/// rely on the full proposal's stale validation result.
fn approved_proposal_review(
    doc: &Rc<EditorDoc>,
    pending: &PendingProposal,
) -> Result<diff_review::ApprovedReplacement, String> {
    let mut approved =
        pending
            .review
            .approved_with_contract_report(if pending.recipe.is_some() {
                None
            } else {
                pending.contract.as_ref()
            })?;
    if let Some(recipe) = pending.recipe.as_ref() {
        let session = validated_recipe_session(doc, pending)?
            .ok_or_else(|| "The recipe approval state changed — try again".to_string())?;
        let followups = recipes::proposal_followups(&session.recipe, session.run.step_index);
        let (report, _reports) = recipes::validate_approved_subset(
            pending.contract.as_ref(),
            &pending.review.old,
            &approved.text,
            &followups,
            &recipe.protected_passages,
        )?;
        approved.contract_report = report;
    }
    Ok(approved)
}

/// Paint the proposal's granular changes and its validation report. The
/// original line/word hunks remain available in plan and recorded-turn views;
/// this surface exposes the independent decisions needed for a partial apply.
fn render_diff(doc: &Rc<EditorDoc>, proposal: &PendingProposal) {
    while let Some(old) = doc.diff_rows.first_child() {
        doc.diff_rows.remove(&old);
    }
    if let Some(tab) = current_tab(doc) {
        for (index, change) in proposal.review.changes.iter().enumerate() {
            doc.diff_rows
                .append(&review_row(doc, tab.id, index, change, true));
        }
    }
    if proposal.review.changes.is_empty() {
        let empty = gtk::Label::new(None);
        i18n::label(&empty, "No changed passages");
        empty.set_xalign(0.0);
        empty.add_css_class("dim-label");
        doc.diff_rows.append(&empty);
    }
    let (report, subset_validation_valid) = if proposal.review.counts().0 > 0 {
        match approved_proposal_review(doc, proposal) {
            Ok(approved) => (approved.contract_report, true),
            Err(error) => {
                // The approved subset could not be reconstructed or validated.
                // Showing the full proposal's report here would describe a
                // different document; disable Apply and surface the error.
                set_instruct_status(doc, &error, true);
                (None, false)
            }
        }
    } else {
        (proposal.proposal.contract_report.clone(), true)
    };
    if let Some(report) = report.as_ref() {
        append_contract_report(&doc.diff_rows, report);
    }
    refresh_diff_review_controls(doc, proposal, report.as_ref(), subset_validation_valid);
}

/// Record one resolved turn on a document's thread (UX-07): the
/// in-session cache avoids re-reading the disk per round; the write is
/// best-effort (a failure is logged, never fatal — the thread never
/// blocks the editor, the recovery contract). The thread list follows
/// the thread (UX-08): a record on the CURRENT document repaints the
/// list — a record on another document does not touch the visible one.
fn record_turn(doc: &Rc<EditorDoc>, key: &str, turn: history::Turn) {
    let Some(dir) = history::history_dir() else {
        return;
    };
    {
        let mut threads = doc.threads.borrow_mut();
        let thread = threads
            .entry(key.to_string())
            .or_insert_with(|| history::read_history(&dir, key).unwrap_or_default());
        history::append(thread, turn);
        if let Err(e) = history::write_history(&dir, key, thread) {
            eprintln!("[re-gestalt] editor: history write failed: {e}");
        }
    }
    let current = current_tab(doc).map(|t| tab_history_key(&t));
    if current.as_deref() == Some(key) {
        render_thread_list(doc);
    }
}

/// Record a dropped proposal's resolved turn (UX-07): the thread is
/// the proposal's OWN document (the key it was made for — a tab switch
/// never retargets it), whatever the outcome: accepted, explicitly
/// rejected, or abandoned (an edit, a replacement, a stale range, a
/// closed tab — UX-F3: a switch no longer abandons; the proposal is
/// the tab's and rides it).
fn record_pending(doc: &Rc<EditorDoc>, pending: &PendingProposal, outcome: Outcome) {
    record_pending_with_applied(doc, pending, outcome, None);
}

/// Record the original proposal and, for a granular partial apply, the exact
/// subset that reached the document. Keeping both avoids turning a partial
/// apply into a misleading whole-proposal acceptance.
fn record_pending_with_applied(
    doc: &Rc<EditorDoc>,
    pending: &PendingProposal,
    outcome: Outcome,
    applied: Option<ai::EditProposal>,
) {
    let mut turn = history::pending_turn(pending.scope, &pending.instruction, &pending.model);
    history::set_proposal(
        &mut turn,
        pending.proposal.clone(),
        (pending.start, pending.end),
    );
    turn.applied_proposal = applied.clone();
    history::resolve(&mut turn, outcome);
    record_turn(doc, &pending.thread_key, turn);
    if pending.recipe.is_some() {
        finish_recipe_proposal(doc, pending, outcome, applied.as_ref());
    }
}

/// The record destination for a result that could not land on its source
/// tab. If the tab still exists, use its current history key; if it was
/// closed, retain the key captured at send time rather than touching a
/// different tab that happened to take its old index.
fn unlanded_thread_key(doc: &EditorDoc, target: &TabTarget) -> String {
    tab_by_id(doc, target.id)
        .map(|tab| tab_history_key(&tab))
        .unwrap_or_else(|| target.thread_key.clone())
}

/// Record a round whose result never landed (UX-07): the round ran
/// against ITS document while the user switched away — the thread
/// stays the honest record (the proposal arrives as never answered;
/// an error records as errored). The stable target prevents a closed or
/// reordered tab from redirecting the record to another document.
fn record_unlanded(
    doc: &Rc<EditorDoc>,
    target: &TabTarget,
    instruction: &str,
    model: &str,
    landed: Result<ai::EditProposal, String>,
    range: (usize, usize),
) {
    let key = unlanded_thread_key(doc, target);
    let mut turn = history::pending_turn(history::Scope::Selection, instruction, model);
    match landed {
        Ok(proposal) => {
            history::set_proposal(&mut turn, proposal, range);
            history::resolve(&mut turn, Outcome::Unanswered);
        }
        Err(e) => {
            history::set_error(&mut turn, &e);
        }
    }
    record_turn(doc, &key, turn);
}

/// The plan variant of `record_unlanded` (the Document scope's round
/// result: the resolved plan, or the error).
fn record_unlanded_plan(
    doc: &Rc<EditorDoc>,
    target: &TabTarget,
    instruction: &str,
    model: &str,
    landed: Result<Vec<ai::ResolvedEdit>, String>,
) {
    let key = unlanded_thread_key(doc, target);
    let mut turn = history::pending_turn(history::Scope::Document, instruction, model);
    match landed {
        Ok(edits) => {
            history::set_plan(&mut turn, edits);
        }
        Err(e) => {
            history::set_error(&mut turn, &e);
        }
    }
    record_turn(doc, &key, turn);
}

/// The chat variant of `record_unlanded` (UX-08): the question round
/// landed on another tab — the thread records it on its OWN document
/// (the answer arrived but was never seen: Unanswered; an error records
/// as errored).
fn record_unlanded_chat(
    doc: &Rc<EditorDoc>,
    target: &TabTarget,
    instruction: &str,
    model: &str,
    landed: Result<String, String>,
) {
    let key = unlanded_thread_key(doc, target);
    let mut turn = history::pending_turn(history::Scope::Question, instruction, model);
    match landed {
        Ok(answer) => {
            history::set_answer(&mut turn, answer);
        }
        Err(e) => {
            history::set_error(&mut turn, &e);
        }
    }
    record_turn(doc, &key, turn);
}

/// Mark the current document's latest plan turn as accepted (the
/// apply path — applying a plan's edits IS its acceptance; the
/// checklist only ever shows the latest plan, DEC-0057 §4.6).
fn record_plan_applied(doc: &Rc<EditorDoc>) {
    let Some(dir) = history::history_dir() else {
        return;
    };
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let key = tab_history_key(&tab);
    {
        let mut threads = doc.threads.borrow_mut();
        let Some(thread) = threads.get_mut(&key) else {
            return;
        };
        if !history::resolve_latest_plan(&mut thread.turns) {
            return;
        }
        if let Err(e) = history::write_history(&dir, &key, thread) {
            eprintln!("[re-gestalt] editor: history write failed: {e}");
        }
    }
    // The applied plan's turn now reads Accepted — the list follows.
    render_thread_list(doc);
}

/// Drop one tab's pending proposal and record the round's terminal turn
/// on its thread (UX-07): `Accepted` (the accept path spliced),
/// `Rejected` (the user's explicit decision) or `Unanswered` (an edit, a
/// replacement, a stale range, a closed tab abandoned it). Every
/// staleness path and the reject flow ride this one funnel. UX-F3: the
/// proposal is the TAB's — a background tab's drop leaves the panel
/// (which shows the CURRENT tab's proposal) untouched; a current tab's
/// drop re-renders the panel from the state (hidden — the tab just went
/// proposal-less).
fn drop_proposal(doc: &Rc<EditorDoc>, tab: &Tab, outcome: Outcome) {
    drop_proposal_with_applied(doc, tab, outcome, None);
}

fn drop_proposal_with_applied(
    doc: &Rc<EditorDoc>,
    tab: &Tab,
    outcome: Outcome,
    applied: Option<ai::EditProposal>,
) {
    if let Some(pending) = tab.proposal.borrow_mut().take() {
        record_pending_with_applied(doc, &pending, outcome, applied);
    }
    let is_current = doc
        .notebook
        .current_page()
        .is_some_and(|n| doc.notebook.page_num(&tab.page) == Some(n));
    if is_current {
        render_current_proposal(doc);
    }
}

/// The captured selection is the review's source of truth. Character offsets
/// are used on both sides; a later edit or selection cannot redirect a splice.
fn proposal_source_matches(tab: &Tab, pending: &PendingProposal) -> bool {
    let start = pending.start;
    let end = pending.end;
    let content = buffer_text(&tab.buffer);
    let chars: Vec<char> = content.chars().collect();
    if start > end || end > chars.len() {
        return false;
    }
    chars[start..end].iter().collect::<String>() == pending.original_source
}

fn recipe_source_after_replacement(
    source: &RecipeSource,
    start: usize,
    replacement: &str,
    document: String,
) -> RecipeSource {
    RecipeSource {
        document,
        start,
        end: start + replacement.chars().count(),
        explicit_selection: source.explicit_selection,
    }
}

/// Advance the fixed recipe source only after its own proposal was accepted.
/// The next step then operates on the non-empty replacement range, never on a
/// collapsed selection falling back to the whole document; an empty replacement
/// stops the recipe explicitly. Return whether that range was an explicit
/// selection so the editor can keep it selected for the next step.
fn restore_recipe_selection(tab: &Tab, start: usize, replacement: &str, explicit: bool) {
    if !explicit {
        return;
    }
    let selection_start = tab.buffer.iter_at_offset(start as i32);
    if replacement.is_empty() {
        // GTK has no empty selection. Keep the deleted range's caret as its
        // explicit identity; the next recipe step fails closed instead of
        // silently falling back to the whole document.
        tab.buffer.place_cursor(&selection_start);
        return;
    }
    let selection_end = tab
        .buffer
        .iter_at_offset((start + replacement.chars().count()) as i32);
    tab.buffer.select_range(&selection_start, &selection_end);
}

fn recipe_approval_matches(
    run: &recipes::RecipeRun,
    target: &TabTarget,
    proposal: &RecipeProposal,
) -> bool {
    run.status == recipes::RecipeRunStatus::AwaitingApproval
        && run.id == proposal.run_id
        && target.id == proposal.tab_id
        && run.awaiting_step_id.as_deref() == Some(proposal.step_id.as_str())
}

/// Validate the recipe approval identity before either Accept path writes the
/// buffer. The later source update repeats this check as a final guard, but a
/// stopped or replaced run must never be able to change the document first.
fn validated_recipe_session(
    doc: &Rc<EditorDoc>,
    pending: &PendingProposal,
) -> Result<Option<RecipeSession>, String> {
    let Some(recipe) = pending.recipe.as_ref() else {
        return Ok(None);
    };
    let session = doc.recipe_session.borrow().clone();
    let valid = session
        .as_ref()
        .is_some_and(|session| recipe_approval_matches(&session.run, &session.target, recipe));
    if !valid {
        return Err("The recipe approval state changed — try again".to_string());
    }
    Ok(session)
}

fn update_recipe_source_after_apply(
    doc: &Rc<EditorDoc>,
    pending: &PendingProposal,
    replacement: &str,
    document: &str,
) -> Option<bool> {
    let recipe = pending.recipe.as_ref()?;
    let mut slot = doc.recipe_session.borrow_mut();
    let session = slot.as_mut()?;
    if !recipe_approval_matches(&session.run, &session.target, recipe) {
        return None;
    }
    session.source = recipe_source_after_replacement(
        &session.source,
        pending.start,
        replacement,
        document.to_string(),
    );
    Some(session.source.explicit_selection)
}

/// Accept: splice EXACTLY the captured range (the `proposalRange`
/// contract — a later selection never redirects it) and put the caret
/// after the replacement. A range the buffer outgrew is dropped, never
/// guessed at.
fn accept_proposal(doc: &Rc<EditorDoc>) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some(pending) = tab.proposal.borrow().clone() else {
        return;
    };
    let root_content = buffer_text(&tab.buffer);
    let write = DocumentWriteSnapshot::capture(&tab);
    let recipe_session_before = doc.recipe_session.borrow().clone();
    if !proposal_source_matches(&tab, &pending) {
        eprintln!("[re-gestalt] editor: proposal source is stale — dropped, not spliced");
        drop_proposal(doc, &tab, Outcome::Unanswered);
        return;
    }
    if validated_recipe_session(doc, &pending).is_err() {
        set_instruct_status(doc, "The recipe approval state changed — try again", true);
        return;
    }
    // Guard the changed handler: this splice must not drop the proposal
    // it is applying (or treat the document as externally edited). The
    // pre-splice text is a gate snapshot: undo crosses the
    // accept back.
    doc.applying.set(true);
    tab.snapshots.borrow_mut().gate(buffer_text(&tab.buffer));
    let mut start = tab.buffer.iter_at_offset(pending.start as i32);
    let mut end = tab.buffer.iter_at_offset(pending.end as i32);
    tab.buffer.delete(&mut start, &mut end);
    // gtk_text_buffer_insert MOVES the &mut iter past the inserted text
    // (measured 2026-12-16 — the caret landed one replacement-length too
    // far when advancing again).
    let mut caret = tab.buffer.iter_at_offset(pending.start as i32);
    tab.buffer.insert(&mut caret, &pending.proposal.replacement);
    tab.buffer.place_cursor(&caret);
    let recipe_selection = if pending.recipe.is_some() {
        update_recipe_source_after_apply(
            doc,
            &pending,
            &pending.proposal.replacement,
            &buffer_text(&tab.buffer),
        )
    } else {
        None
    };
    if let Some(true) = recipe_selection {
        restore_recipe_selection(&tab, pending.start, &pending.proposal.replacement, true);
    }
    doc.applying.set(false);
    eprintln!(
        "[re-gestalt] editor: proposal accepted ({} characters replaced)",
        pending.proposal.replacement.chars().count()
    );
    let after = buffer_text(&tab.buffer);
    if after == root_content {
        // The splice and its recipe-source update are still a write attempt.
        // Restore every piece of editor state before reporting the no-op;
        // otherwise a replacement identical to the source leaves a false
        // dirty marker, an extra undo entry, and advanced recipe state.
        *doc.recipe_session.borrow_mut() = recipe_session_before;
        restore_document_write(doc, &write);
        set_instruct_status(doc, "Approved changes produce no document change", false);
        return;
    }
    tab.graph_stale.set(true);
    let rationale = crate::rationale::Rationale::new(
        pending.id.clone(),
        crate::rationale::RationaleSource::Proposal,
        pending.instruction.clone(),
        crate::rationale::RationaleDecision::Accepted,
        pending
            .proposal
            .contract_report
            .as_ref()
            .map(|report| report.rules.clone())
            .unwrap_or_default(),
        root_content.clone(),
        after.clone(),
    );
    if let Err(error) = record_graph_revision(
        &tab,
        pending.graph_parents.clone(),
        &pending.instruction,
        &root_content,
        &after,
        rationale,
    ) {
        *doc.recipe_session.borrow_mut() = recipe_session_before;
        restore_document_write(doc, &write);
        set_instruct_status(doc, &error, true);
        render_rationale(doc);
        return;
    } else {
        render_rationale_after_write(doc);
    }
    drop_proposal(doc, &tab, Outcome::Accepted);
}

/// Apply only the changes explicitly accepted in the granular review. One
/// gated replacement keeps undo atomic; rejected and pending changes retain
/// their original text. The history records both the original proposal and
/// the actually applied subset when the result is partial.
fn apply_approved_proposal(doc: &Rc<EditorDoc>) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some(pending) = tab.proposal.borrow().clone() else {
        return;
    };
    if !proposal_source_matches(&tab, &pending) {
        set_instruct_status(doc, "The source changed — review the proposal again", true);
        drop_proposal(doc, &tab, Outcome::Unanswered);
        return;
    }
    let (accepted, _, _) = pending.review.counts();
    if accepted == 0 {
        set_instruct_status(doc, "No changes approved", true);
        return;
    }
    let approved_review = match approved_proposal_review(doc, &pending) {
        Ok(review) => review,
        Err(error) => {
            set_instruct_status(doc, &error, true);
            return;
        }
    };
    let approved = approved_review.text;
    if approved == pending.review.old {
        set_instruct_status(doc, "Approved changes produce no document change", false);
        return;
    }
    // The displayed report and this guard describe the same approved subset.
    // A newly introduced violation in a partial subset is surfaced and refused
    // before any write. An all-accepted Apply stays aligned with Accept all;
    // unverified semantic intentions remain visible but are not called passes.
    let partial = approved_review.partial;
    if !approved_subset_can_write(approved_review.contract_report.as_ref(), partial) {
        set_instruct_status(
            doc,
            "The approved subset violates a rule — nothing applied",
            true,
        );
        return;
    }
    let mut applied =
        partial.then(|| ai::proposal_from_replacement(&pending.review.old, approved.clone()));
    if partial && let Some(proposal) = applied.as_mut() {
        proposal.contract_report = approved_review.contract_report.clone();
    }

    let root_content = buffer_text(&tab.buffer);
    let write = DocumentWriteSnapshot::capture(&tab);
    let recipe_session_before = doc.recipe_session.borrow().clone();
    doc.applying.set(true);
    tab.snapshots.borrow_mut().gate(root_content.clone());
    let mut start = tab.buffer.iter_at_offset(pending.start as i32);
    let mut end = tab.buffer.iter_at_offset(pending.end as i32);
    tab.buffer.delete(&mut start, &mut end);
    let mut caret = tab.buffer.iter_at_offset(pending.start as i32);
    tab.buffer.insert(&mut caret, &approved);
    tab.buffer.place_cursor(&caret);
    doc.applying.set(false);
    let recipe_selection = if pending.recipe.is_some() {
        let selection =
            update_recipe_source_after_apply(doc, &pending, &approved, &buffer_text(&tab.buffer));
        if selection.is_none() {
            eprintln!("[re-gestalt] editor: recipe source could not be advanced after Apply");
        }
        selection
    } else {
        None
    };
    if let Some(true) = recipe_selection {
        restore_recipe_selection(&tab, pending.start, &approved, true);
    }
    let after = buffer_text(&tab.buffer);
    tab.graph_stale.set(true);
    let rules = if partial {
        applied
            .as_ref()
            .and_then(|proposal| proposal.contract_report.as_ref())
            .map(|report| report.rules.clone())
            .unwrap_or_default()
    } else {
        pending
            .proposal
            .contract_report
            .as_ref()
            .map(|report| report.rules.clone())
            .unwrap_or_default()
    };
    let decision = if partial {
        crate::rationale::RationaleDecision::PartiallyAccepted
    } else {
        crate::rationale::RationaleDecision::Accepted
    };
    let rationale = crate::rationale::Rationale::new(
        pending.id.clone(),
        crate::rationale::RationaleSource::Proposal,
        pending.instruction.clone(),
        decision,
        rules,
        root_content.clone(),
        after.clone(),
    );
    if let Err(error) = record_graph_revision(
        &tab,
        pending.graph_parents.clone(),
        &pending.instruction,
        &root_content,
        &after,
        rationale,
    ) {
        *doc.recipe_session.borrow_mut() = recipe_session_before;
        restore_document_write(doc, &write);
        set_instruct_status(doc, &error, true);
        render_rationale(doc);
        return;
    } else {
        render_rationale_after_write(doc);
    }
    if partial {
        drop_proposal_with_applied(doc, &tab, Outcome::PartiallyAccepted, applied);
    } else {
        drop_proposal(doc, &tab, Outcome::Accepted);
    }
}

// ---------------------------------------------------------------------------
// Plan mode — the checklist
// ---------------------------------------------------------------------------

/// The plan instruction bar (input + Create plan + its own status line)
/// and the checklist panel (title, per-edit items, Apply all unique).
/// Both start hidden; the header's Plan toggle reveals them.
fn build_plan_ui(doc: &EditorDoc) {
    doc.plan_bar.set_margin_start(12);
    doc.plan_bar.set_margin_end(12);
    doc.plan_bar.set_margin_bottom(8);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    i18n::placeholder(
        &doc.plan_input,
        "Describe the changes for the whole document\u{2026}",
    );
    doc.plan_input.set_hexpand(true);
    row.append(&doc.plan_input);
    row.append(&doc.plan_run);
    doc.plan_bar.append(&row);
    doc.plan_status.set_xalign(0.0);
    doc.plan_status.set_wrap(true);
    doc.plan_status.add_css_class("dim-label");
    doc.plan_status.set_visible(false);
    doc.plan_bar.append(&doc.plan_status);
    doc.plan_bar.append(doc.plan_preview.widget());
    doc.plan_bar.set_visible(false);

    doc.plan_panel.set_margin_start(12);
    doc.plan_panel.set_margin_end(12);
    doc.plan_panel.set_margin_bottom(8);
    let title = gtk::Label::new(None);
    i18n::label(&title, "Edit plan");
    title.set_xalign(0.0);
    title.add_css_class("heading");
    doc.plan_panel.append(&title);
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(260);
    scroller.set_min_content_height(80);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&doc.plan_items));
    doc.plan_panel.append(&scroller);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    doc.plan_apply_all.add_css_class("suggested-action");
    i18n::tooltip(&doc.plan_apply_all, "Apply all unique (Alt+A)");
    doc.plan_apply_all.set_sensitive(false);
    actions.append(&doc.plan_apply_all);
    doc.plan_panel.append(&actions);
    doc.plan_panel.set_visible(false);
}

fn set_plan_status(doc: &EditorDoc, msgid: &str, error: bool) {
    i18n::label(&doc.plan_status, msgid);
    doc.plan_status.set_visible(!msgid.is_empty());
    doc.plan_status.remove_css_class("error");
    if error {
        doc.plan_status.add_css_class("error");
    }
}

/// The status chip text (the statusLabel: Unique / Ambiguous /
/// Not found).
fn status_label_text(status: &str) -> String {
    match status {
        "unique" => i18n::msg("Unique"),
        "ambiguous" => i18n::msg("Ambiguous"),
        _ => i18n::msg("Not found"),
    }
}

/// The 1-based line number of a byte offset (UX-F2 — the occurrence
/// rows name WHERE the pick lands).
fn occurrence_line(document: &str, offset: usize) -> usize {
    document[..offset.min(document.len())].matches('\n').count() + 1
}

/// The document line carrying an offset, trimmed (UX-F2 — the
/// occurrence rows show a snippet; the label ellipsizes the rest).
fn occurrence_snippet(document: &str, offset: usize) -> String {
    let offset = offset.min(document.len());
    let line_start = document[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = document[offset..]
        .find('\n')
        .map(|i| offset + i)
        .unwrap_or(document.len());
    document[line_start..line_end].trim().to_string()
}

/// Update only the controls whose sensitivity depends on the active round.
fn refresh_plan_busy_controls(doc: &EditorDoc) {
    let busy = editor_ai_busy(doc);
    let unique = doc
        .plan_edits
        .borrow()
        .iter()
        .any(|edit| edit.status == "unique");
    doc.plan_apply_all.set_sensitive(unique && !busy);
    doc.plan_run.set_sensitive(!busy);
    doc.plan_input.set_sensitive(!busy);
    for button in doc.plan_apply_buttons.borrow().iter() {
        button.set_sensitive(!busy);
    }
}

/// Paint the checklist (every list change re-renders — the captured row
/// indices stay valid until the next repaint, which every change
/// triggers). Visibility follows the rule: the instruction bar
/// shows while PLAN MODE is on and the checklist is empty.
fn render_plan(doc: &Rc<EditorDoc>) {
    while let Some(old) = doc.plan_items.first_child() {
        doc.plan_items.remove(&old);
    }
    doc.plan_apply_buttons.borrow_mut().clear();
    let busy = editor_ai_busy(doc);
    let edits = doc.plan_edits.borrow().clone();
    // The occurrence rows name WHERE a pick lands (line + snippet) —
    // the CURRENT text (the checklist re-resolves after every apply).
    let document = current_text(doc).unwrap_or_default();
    for (index, resolved) in edits.iter().enumerate() {
        let item = gtk::Box::new(gtk::Orientation::Vertical, 4);

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let chip = gtk::Label::new(None);
        i18n::label(&chip, &status_label_text(&resolved.status));
        chip.add_css_class(match resolved.status.as_str() {
            "unique" => "success",
            "ambiguous" => "warning",
            _ => "error",
        });
        head.append(&chip);
        let old_label = gtk::Label::new(Some(resolved.edit.old.trim_end()));
        old_label.set_xalign(0.0);
        old_label.set_hexpand(true);
        old_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        old_label.add_css_class("monospace");
        head.append(&old_label);
        item.append(&head);

        for hunk in &resolved.diff {
            item.append(&hunk_label(hunk));
        }

        // UX-F2: an ambiguous edit is not a dead end — the chip names
        // the problem, the occurrences give the fix: one row per
        // occurrence (line + snippet), the user's explicit choice
        // applies it (apply-time re-resolution — the pick never
        // carries a stored range).
        if resolved.status == "ambiguous"
            && let Some(occurrences) = &resolved.occurrences
        {
            let prompt = gtk::Label::new(None);
            i18n::label_fmt(
                &prompt,
                "{count} occurrences — choose one",
                vec![("count".to_string(), occurrences.len().to_string())],
            );
            prompt.set_xalign(0.0);
            prompt.add_css_class("dim-label");
            item.append(&prompt);
            for (occ_index, range) in occurrences.iter().enumerate() {
                let occ = gtk::Button::new();
                occ.add_css_class("flat");
                let occ_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let line_label = gtk::Label::new(None);
                i18n::label_fmt(
                    &line_label,
                    "Line {line}",
                    vec![(
                        "line".to_string(),
                        occurrence_line(&document, range[0]).to_string(),
                    )],
                );
                line_label.add_css_class("monospace");
                let snippet = gtk::Label::new(Some(&occurrence_snippet(&document, range[0])));
                snippet.set_xalign(0.0);
                snippet.set_ellipsize(gtk::pango::EllipsizeMode::End);
                snippet.add_css_class("monospace");
                snippet.add_css_class("dim-label");
                occ_box.append(&line_label);
                occ_box.append(&snippet);
                occ.set_child(Some(&occ_box));
                i18n::tooltip(&occ, "Apply this edit at this occurrence");
                occ.set_sensitive(!busy);
                doc.plan_apply_buttons.borrow_mut().push(occ.clone());
                let doc_for_occ = doc.clone();
                occ.connect_clicked(move |_| {
                    accept_plan_edit_at(&doc_for_occ, index, occ_index);
                });
                item.append(&occ);
            }
        }

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let accept = gtk::Button::new();
        i18n::button(&accept, "Accept");
        accept.add_css_class("suggested-action");
        // Only unique edits are applyable — unclear ones STAY unclear
        // until the user re-prompts or re-anchors (never a guess).
        accept.set_sensitive(resolved.status == "unique" && !busy);
        if resolved.status == "unique" {
            doc.plan_apply_buttons.borrow_mut().push(accept.clone());
        }
        let reject = gtk::Button::new();
        i18n::button(&reject, "Reject");
        let doc_for_accept = doc.clone();
        accept.connect_clicked(move |_| accept_plan_edit(&doc_for_accept, index));
        let doc_for_reject = doc.clone();
        reject.connect_clicked(move |_| {
            doc_for_reject.plan_edits.borrow_mut().remove(index);
            render_plan(&doc_for_reject);
        });
        actions.append(&accept);
        actions.append(&reject);
        item.append(&actions);

        doc.plan_items.append(&item);
    }

    refresh_plan_busy_controls(doc);

    let mode = doc.plan_mode.get();
    let has_edits = !doc.plan_edits.borrow().is_empty();
    doc.plan_bar.set_visible(mode && !has_edits);
    doc.plan_panel.set_visible(mode && has_edits);
}

// ---------------------------------------------------------------------------
// The AI thread UI (UX-08, DEC-0057) — the conversation lives in the panel
// ---------------------------------------------------------------------------
//
// The store (UX-07) records turns at their terminal state; this section
// PAINTS the thread: the list (one row per turn), the re-show area (a
// click re-displays the result — viewing only, the trust boundary: no
// accept/reject ever rides a recorded turn), Clear history (the user's
// escape hatch), and the question override's chat round. The thread
// survives tab switches and restarts (it is disk-persisted and keyed by
// document identity — the re-entry the owner asked for).

/// The scope chip (the list row + the detail head): the literals ride
/// the match so xgettext sees them (the i18n extraction contract — a
/// msgid behind a function return is invisible to the pot).
fn scope_chip(w: &gtk::Label, scope: history::Scope) {
    match scope {
        history::Scope::Selection => i18n::label(w, "Selection"),
        history::Scope::Document => i18n::label(w, "Document"),
        history::Scope::Question => i18n::label(w, "Question"),
    }
}

/// The outcome chip (the list row + the detail head). A pending turn
/// never reaches the list (records land at the terminal state —
/// DEC-0057 §4.6); the defensive arm sets a typographic ellipsis (not
/// translatable text).
fn outcome_chip(w: &gtk::Label, outcome: history::Outcome) {
    match outcome {
        history::Outcome::Pending => w.set_text("\u{2026}"),
        history::Outcome::Accepted => i18n::label(w, "Accepted"),
        history::Outcome::PartiallyAccepted => i18n::label(w, "Partially accepted"),
        history::Outcome::Rejected => i18n::label(w, "Rejected"),
        history::Outcome::Errored => i18n::label(w, "Errored"),
        history::Outcome::Unanswered => i18n::label(w, "Unanswered"),
    }
}

/// The outcome as translated text (the row tooltip's arg — the same
/// literals-ride-the-match contract).
fn outcome_text(outcome: history::Outcome) -> String {
    match outcome {
        history::Outcome::Pending => "\u{2026}".to_string(),
        history::Outcome::Accepted => i18n::msg("Accepted"),
        history::Outcome::PartiallyAccepted => i18n::msg("Partially accepted"),
        history::Outcome::Rejected => i18n::msg("Rejected"),
        history::Outcome::Errored => i18n::msg("Errored"),
        history::Outcome::Unanswered => i18n::msg("Unanswered"),
    }
}

/// The chat round's context (PURE — DEC-0057 §4.3): the selection with
/// its neighbourhood when text is selected (the question is ABOUT it),
/// the whole document otherwise.
fn chat_context(selection: Option<(&str, &str, &str)>, document: &str) -> String {
    match selection {
        Some((sel, before, after)) => format!(
            "Selected text:\n---\n{sel}\n---\nContext before:\n---\n{before}\n---\nContext after:\n---\n{after}\n---"
        ),
        None => document.to_string(),
    }
}

/// The Clear-history confirmation (PURE — the emitted-event probe):
/// only the confirmed "clear" response deletes; Cancel (and Escape via
/// close_response) never does.
fn clear_history_confirmed(response: &str) -> bool {
    response == "clear"
}

fn set_rationale_status(doc: &EditorDoc, msgid: &str, error: bool) {
    let status = &doc.rationale_ui.status;
    i18n::label(status, msgid);
    status.set_visible(true);
    if error {
        status.add_css_class("error");
    } else {
        status.remove_css_class("error");
    }
}

fn clear_rationale_status(doc: &EditorDoc) {
    let status = &doc.rationale_ui.status;
    status.set_text("");
    status.set_visible(false);
    status.remove_css_class("error");
}

fn clear_rationale_inputs(doc: &EditorDoc) {
    doc.rationale_ui.context.set_text("");
    doc.rationale_ui.rollback_reason.set_text("");
    clear_rationale_status(doc);
}

/// The instruction entries are shared window widgets, not per-document
/// state. A replacement load or tab switch must not carry a Ledger prefill (or
/// any other outgoing document's instruction) into the incoming document.
fn clear_shared_instruction_inputs(doc: &EditorDoc) {
    doc.instruct_entry.set_text("");
    doc.plan_input.set_text("");
}

fn set_rationale_error(doc: &EditorDoc, error: &str) {
    let status = &doc.rationale_ui.status;
    status.set_text(error);
    status.add_css_class("error");
    status.set_visible(true);
}

fn append_rationale_source(label: &gtk::Label, source: crate::rationale::RationaleSource) {
    use crate::rationale::RationaleSource;
    match source {
        RationaleSource::Proposal => i18n::label(label, "AI proposal"),
        RationaleSource::Plan => i18n::label(label, "Plan"),
        RationaleSource::StashedFragment => i18n::label(label, "Stashed fragment"),
        RationaleSource::ConversationAnswer => i18n::label(label, "Conversation answer"),
        RationaleSource::Rollback => i18n::label(label, "Rollback"),
    }
}

fn append_rationale_decision(label: &gtk::Label, decision: crate::rationale::RationaleDecision) {
    use crate::rationale::RationaleDecision;
    match decision {
        RationaleDecision::Accepted => i18n::label(label, "Accepted"),
        RationaleDecision::PartiallyAccepted => i18n::label(label, "Partially accepted"),
        RationaleDecision::PlanApplied => i18n::label(label, "Plan applied"),
        RationaleDecision::Inserted => i18n::label(label, "Inserted"),
        RationaleDecision::Rollback => i18n::label(label, "Rollback"),
    }
}

fn append_rationale_value(parent: &gtk::Box, heading_msgid: &str, value: &str) {
    let heading = gtk::Label::new(None);
    i18n::label(&heading, heading_msgid);
    heading.set_xalign(0.0);
    heading.add_css_class("dim-label");
    parent.append(&heading);
    let value = gtk::Label::new(Some(value));
    value.set_xalign(0.0);
    value.set_wrap(true);
    value.set_selectable(true);
    parent.append(&value);
}

fn append_readonly_rationale_text(parent: &gtk::Box, heading_msgid: &str, text: &str) {
    let heading = gtk::Label::new(None);
    i18n::label(&heading, heading_msgid);
    heading.set_xalign(0.0);
    heading.add_css_class("dim-label");
    parent.append(&heading);
    let view = gtk::TextView::new();
    view.buffer().set_text(text);
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    view.set_top_margin(4);
    view.set_bottom_margin(4);
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(140);
    scroller.set_propagate_natural_height(true);
    scroller.set_child(Some(&view));
    parent.append(&scroller);
}

/// The AW-B11 ledger is a read-only inspection surface. Its two actions are
/// deliberately separate: prefill never sends a request, and rollback never
/// rewrites an existing graph node.
fn build_rationale_ui(doc: &Rc<EditorDoc>) {
    let ui = &doc.rationale_ui;
    i18n::toggle(&ui.toggle, "Ledger");
    i18n::tooltip(&ui.toggle, "Inspect why document revisions were made");
    ui.section.set_margin_start(12);
    ui.section.set_margin_end(12);
    ui.section.set_margin_bottom(8);
    ui.section.set_visible(false);

    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Rationale ledger");
    heading.set_xalign(0.0);
    heading.add_css_class("heading");
    ui.section.append(&heading);

    let caveat = gtk::Label::new(None);
    let caveat_msgid = i18n::msgid("Model explanation — not verified reasoning");
    debug_assert_eq!(caveat_msgid, crate::rationale::MODEL_EXPLANATION_CAVEAT);
    i18n::label(&caveat, caveat_msgid);
    caveat.set_xalign(0.0);
    caveat.set_wrap(true);
    caveat.add_css_class("dim-label");
    ui.section.append(&caveat);

    let coverage = gtk::Label::new(None);
    i18n::label(
        &coverage,
        "Only recorded revision actions appear here; manual edits, search/replace, undo/redo, and document loads are not assigned a rationale",
    );
    coverage.set_xalign(0.0);
    coverage.set_wrap(true);
    coverage.add_css_class("dim-label");
    ui.section.append(&coverage);

    i18n::label(
        &ui.empty,
        "No revision rationale has been recorded for this document.",
    );
    ui.empty.set_xalign(0.0);
    ui.empty.set_wrap(true);
    ui.empty.add_css_class("dim-label");
    ui.section.append(&ui.empty);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(180);
    scroller.set_min_content_height(36);
    scroller.set_propagate_natural_height(true);
    scroller.set_child(Some(&ui.list));
    ui.section.append(&scroller);

    ui.detail.set_visible(false);
    ui.section.append(&ui.detail);

    i18n::placeholder(&ui.context, "Additional context for the revision\u{2026}");
    i18n::tooltip(
        &ui.context,
        "Only this new context is appended to the prefill; no request is sent automatically",
    );
    ui.controls.append(&ui.context);
    i18n::placeholder(&ui.rollback_reason, "Reason for rollback\u{2026}");
    i18n::tooltip(
        &ui.rollback_reason,
        "Required user instruction for an append-only rollback",
    );
    ui.controls.append(&ui.rollback_reason);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    i18n::button(&ui.revise, "Reuse instruction");
    i18n::tooltip(
        &ui.revise,
        "Prefill Propose and Plan without sending a request",
    );
    actions.append(&ui.revise);
    i18n::button(&ui.rollback, "Rollback revision");
    i18n::tooltip(
        &ui.rollback,
        "Append a new revision restoring the target's before snapshot",
    );
    actions.append(&ui.rollback);
    ui.controls.append(&actions);

    ui.status.set_xalign(0.0);
    ui.status.set_wrap(true);
    ui.status.add_css_class("dim-label");
    ui.status.set_visible(false);
    ui.controls.set_visible(false);
    ui.section.append(&ui.controls);
    // Graph/load errors must remain visible even when no revision is
    // selected and the action controls are hidden.
    ui.section.append(&ui.status);

    let doc_for_toggle = doc.clone();
    ui.toggle.connect_toggled(move |toggle| {
        let active = toggle.is_active();
        doc_for_toggle.rationale_ui.section.set_visible(active);
        if active {
            reveal_panel(&doc_for_toggle);
            render_rationale(&doc_for_toggle);
        }
    });
}

fn render_rationale(doc: &Rc<EditorDoc>) {
    let tab = current_tab(doc);
    render_rationale_for_tab(doc, tab.as_deref());
}

fn render_rationale_after_write(doc: &Rc<EditorDoc>) {
    *doc.rationale_ui.selected.borrow_mut() = None;
    render_rationale(doc);
}

fn render_rationale_for_tab(doc: &Rc<EditorDoc>, tab: Option<&Tab>) {
    let ui = &doc.rationale_ui;
    while let Some(old) = ui.list.first_child() {
        ui.list.remove(&old);
    }
    while let Some(old) = ui.detail.first_child() {
        ui.detail.remove(&old);
    }
    ui.detail.set_visible(false);
    ui.controls.set_visible(false);
    // Every early return (no tab, a damaged graph, or a missing selection)
    // must fail closed rather than retain the previous tab's button state.
    ui.revise.set_sensitive(false);
    ui.rollback.set_sensitive(false);

    let previous = ui.selected.borrow().clone();
    let selection_matches_tab = match (previous.as_ref(), tab) {
        (Some(selection), Some(tab)) => {
            selection.tab_id == tab.id && selection.document_key == tab_graph_document_key(tab)
        }
        _ => false,
    };
    if !selection_matches_tab {
        clear_rationale_inputs(doc);
    }

    let Some(tab) = tab else {
        *ui.selected.borrow_mut() = None;
        ui.empty.set_visible(true);
        clear_rationale_inputs(doc);
        return;
    };

    let document_key = tab_graph_document_key(tab);
    let nodes = match crate::document_graph::load() {
        Ok(store) => store
            .graph(&document_key)
            .map(|graph| {
                graph
                    .nodes
                    .iter()
                    .rev()
                    .filter(|node| {
                        node.kind == crate::document_graph::DocumentNodeKind::Revision
                            && (!node.parents.is_empty() || node.rationale.is_some())
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        Err(error) => {
            ui.empty.set_visible(true);
            *ui.selected.borrow_mut() = None;
            clear_rationale_inputs(doc);
            set_rationale_error(doc, &error);
            return;
        }
    };
    ui.empty.set_visible(nodes.is_empty());

    let selected = previous
        .as_ref()
        .filter(|selection| {
            selection.tab_id == tab.id
                && selection.document_key == document_key
                && nodes.iter().any(|node| node.id == selection.node_id)
        })
        .cloned()
        .or_else(|| {
            nodes.first().map(|node| RationaleSelection {
                tab_id: tab.id,
                document_key: document_key.clone(),
                node_id: node.id.clone(),
            })
        });
    if selected != previous {
        clear_rationale_inputs(doc);
    }
    *ui.selected.borrow_mut() = selected.clone();

    for node in &nodes {
        ui.list.append(&rationale_row(doc, tab, node));
    }
    if let Some(selection) = selected
        && let Some(node) = nodes.iter().find(|node| node.id == selection.node_id)
    {
        render_rationale_detail(doc, tab, node);
    }
    // switch-page still reports the outgoing page through current_page().
    // Use the page resolved by the caller so the incoming tab's actions are
    // evaluated against the incoming document identity.
    refresh_rationale_controls_for_tab(doc, Some(tab));
}

fn rationale_row(
    doc: &Rc<EditorDoc>,
    tab: &Tab,
    node: &crate::document_graph::DocumentNode,
) -> gtk::Button {
    let row = gtk::Button::new();
    row.add_css_class("flat");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let title = gtk::Label::new(Some(&node.title));
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_selectable(true);
    content.append(&title);
    if let Some(rationale) = &node.rationale {
        let meta = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let source = gtk::Label::new(None);
        append_rationale_source(&source, rationale.source);
        source.add_css_class("dim-label");
        meta.append(&source);
        let decision = gtk::Label::new(None);
        append_rationale_decision(&decision, rationale.decision);
        decision.add_css_class("dim-label");
        meta.append(&decision);
        content.append(&meta);
    }
    row.set_child(Some(&content));
    let tab_id = tab.id;
    let document_key = tab_graph_document_key(tab);
    let node_id = node.id.clone();
    let doc_for_click = doc.clone();
    row.connect_clicked(move |_| {
        select_rationale(
            &doc_for_click,
            tab_id,
            document_key.clone(),
            node_id.clone(),
        );
    });
    row
}

fn select_rationale(doc: &Rc<EditorDoc>, tab_id: u64, document_key: String, node_id: String) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    if tab.id != tab_id || tab_graph_document_key(&tab) != document_key {
        return;
    }
    *doc.rationale_ui.selected.borrow_mut() = Some(RationaleSelection {
        tab_id,
        document_key,
        node_id,
    });
    clear_rationale_inputs(doc);
    render_rationale_for_tab(doc, Some(&tab));
}

fn render_rationale_detail(
    doc: &Rc<EditorDoc>,
    _tab: &Tab,
    node: &crate::document_graph::DocumentNode,
) {
    let ui = &doc.rationale_ui;
    while let Some(old) = ui.detail.first_child() {
        ui.detail.remove(&old);
    }
    let Some(rationale) = node.rationale.clone() else {
        let missing = gtk::Label::new(None);
        i18n::label(&missing, "No rationale was recorded for this revision.");
        missing.set_xalign(0.0);
        missing.set_wrap(true);
        missing.add_css_class("dim-label");
        ui.detail.append(&missing);
        ui.detail.set_visible(true);
        return;
    };

    let source_heading = gtk::Label::new(None);
    i18n::label(&source_heading, "Source");
    source_heading.set_xalign(0.0);
    source_heading.add_css_class("dim-label");
    ui.detail.append(&source_heading);
    let source = gtk::Label::new(None);
    append_rationale_source(&source, rationale.source);
    source.set_xalign(0.0);
    source.set_selectable(true);
    ui.detail.append(&source);
    append_rationale_value(&ui.detail, "Source id", &rationale.source_id);
    append_rationale_value(&ui.detail, "Instruction", &rationale.instruction);

    let decision_heading = gtk::Label::new(None);
    i18n::label(&decision_heading, "Decision");
    decision_heading.set_xalign(0.0);
    decision_heading.add_css_class("dim-label");
    ui.detail.append(&decision_heading);
    let decision = gtk::Label::new(None);
    append_rationale_decision(&decision, rationale.decision);
    decision.set_xalign(0.0);
    decision.set_selectable(true);
    ui.detail.append(&decision);

    let rules_heading = gtk::Label::new(None);
    let rollback = rationale.source == crate::rationale::RationaleSource::Rollback;
    let rules_msgid = if rollback {
        i18n::msgid("Rule results recorded for the target revision")
    } else {
        i18n::msgid("Recorded rule results")
    };
    i18n::label(&rules_heading, rules_msgid);
    rules_heading.set_xalign(0.0);
    rules_heading.add_css_class("heading");
    ui.detail.append(&rules_heading);
    if rollback {
        let note = gtk::Label::new(None);
        i18n::label(
            &note,
            "These results belong to the target revision, not new rollback validation",
        );
        note.set_xalign(0.0);
        note.set_wrap(true);
        note.add_css_class("dim-label");
        ui.detail.append(&note);
    }
    if rationale.rules.is_empty() {
        let none = gtk::Label::new(None);
        i18n::label(&none, "No rule results were recorded.");
        none.set_xalign(0.0);
        none.set_wrap(true);
        none.add_css_class("dim-label");
        ui.detail.append(&none);
    } else {
        for result in &rationale.rules {
            append_rule_result(&ui.detail, result);
        }
    }

    if let Some(explanation) = rationale.model_explanation {
        append_readonly_rationale_text(&ui.detail, "Model explanation", &explanation);
    } else {
        let none = gtk::Label::new(None);
        i18n::label(&none, "No model explanation was recorded.");
        none.set_xalign(0.0);
        none.set_wrap(true);
        none.add_css_class("dim-label");
        ui.detail.append(&none);
    }
    append_readonly_rationale_text(&ui.detail, "Before", &rationale.before);
    append_readonly_rationale_text(&ui.detail, "After", &rationale.after);
    ui.detail.set_visible(true);
    ui.controls.set_visible(true);
}

fn refresh_rationale_controls(doc: &EditorDoc) {
    let tab = current_tab(doc);
    refresh_rationale_controls_for_tab(doc, tab.as_deref());
}

fn refresh_rationale_controls_for_tab(doc: &EditorDoc, tab: Option<&Tab>) {
    let ui = &doc.rationale_ui;
    let selected = ui.selected.borrow().clone();
    let Some(RationaleSelection {
        tab_id,
        document_key,
        node_id,
    }) = selected
    else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    let Some(tab) = tab else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    if tab.id != tab_id || tab_graph_document_key(tab) != document_key {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    }
    if editor_ai_busy(doc) {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    }
    let Ok(store) = crate::document_graph::load() else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    let Some(graph) = store.graph(&document_key) else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    let Some(node) = graph
        .node(&node_id)
        .filter(|node| node.kind == crate::document_graph::DocumentNodeKind::Revision)
    else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    let Some(rationale) = node.rationale.as_ref() else {
        ui.revise.set_sensitive(false);
        ui.rollback.set_sensitive(false);
        return;
    };
    ui.revise.set_sensitive(true);
    let current_buffer = buffer_text(&tab.buffer);
    ui.rollback.set_sensitive(
        !tab.graph_stale.get()
            && graph
                .latest_revision()
                .is_some_and(|head| head.id == node.id)
            && node.content == rationale.after
            && current_buffer == rationale.after
            && rationale.before != rationale.after,
    );
}

fn prefill_rationale_revision(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        return;
    }
    let Some(RationaleSelection {
        tab_id,
        document_key,
        node_id,
    }) = doc.rationale_ui.selected.borrow().clone()
    else {
        return;
    };
    let Some(tab) = current_tab(doc) else {
        return;
    };
    if tab.id != tab_id || tab_graph_document_key(&tab) != document_key {
        set_rationale_status(doc, "The selected document is no longer current", true);
        return;
    }
    let Ok(store) = crate::document_graph::load() else {
        return;
    };
    let Some(rationale) = store
        .graph(&document_key)
        .and_then(|graph| graph.node(&node_id))
        .and_then(|node| node.rationale.clone())
    else {
        return;
    };
    let prefill = crate::rationale::revision_prefill(
        &rationale.instruction,
        &doc.rationale_ui.context.text(),
    );
    // Both existing surfaces receive the same explicit prefill. The user
    // still chooses Propose or Plan; this action never starts a round.
    doc.instruct_entry.set_text(&prefill);
    doc.plan_input.set_text(&prefill);
    if doc.plan_mode.get() {
        doc.plan_bar.set_visible(true);
        reveal_panel(doc);
        doc.plan_input.grab_focus();
    } else {
        doc.instruct_bar.set_visible(true);
        refresh_intent_menu_state(doc, current_has_selection(doc));
        reveal_panel(doc);
        doc.instruct_entry.grab_focus();
    }
    set_rationale_status(
        doc,
        "Prefilled revision — choose Propose or Plan; nothing was sent",
        false,
    );
}

/// Rollback is an explicit, append-only document write. The pure plan checks
/// the live buffer and graph; the graph transaction checks the head again
/// under its lock before the new node is saved.
fn rollback_rationale_revision(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        set_rationale_status(doc, "Another editor flow is active", true);
        return;
    }
    let Some(RationaleSelection {
        tab_id,
        document_key,
        node_id,
    }) = doc.rationale_ui.selected.borrow().clone()
    else {
        return;
    };
    let Some(tab) = current_tab(doc) else {
        return;
    };
    if tab.id != tab_id || tab_graph_document_key(&tab) != document_key {
        set_rationale_status(doc, "The selected document is no longer current", true);
        return;
    }
    if tab.graph_stale.get() {
        set_rationale_status(
            doc,
            "The document has unrecorded edits; rollback is unavailable",
            true,
        );
        return;
    }
    let instruction = doc.rationale_ui.rollback_reason.text().to_string();
    let current = buffer_text(&tab.buffer);
    let graph = match crate::document_graph::load() {
        Ok(store) => store,
        Err(error) => {
            set_rationale_error(doc, &error);
            return;
        }
    };
    let Some(graph_ref) = graph.graph(&document_key) else {
        set_rationale_status(doc, "The document has no revision history", true);
        return;
    };
    let plan = match crate::rationale::plan_rollback(graph_ref, &node_id, &current, &instruction) {
        Ok(plan) => plan,
        Err(error) => {
            set_rationale_error(doc, &error);
            return;
        }
    };
    if plan.content == current {
        set_rationale_status(doc, "Rollback would not change the document", true);
        return;
    }

    let target_id = plan.target_id.clone();
    let content = plan.content.clone();
    let rationale = plan.rationale.clone();
    let node_id = format!("revision:{}:{}", tab.graph_session, uuid::Uuid::new_v4());
    let write = DocumentWriteSnapshot::capture(&tab);

    doc.applying.set(true);
    tab.snapshots.borrow_mut().gate(current.clone());
    tab.buffer.set_text(&content);
    tab.graph_stale.set(true);
    let written = buffer_text(&tab.buffer);
    let appended = if written == content && written != current {
        crate::document_graph::append_rollback_node(
            &tab_graph_document_key(&tab),
            &target_id,
            &node_id,
            "Rollback revision",
            &content,
            rationale,
        )
    } else {
        Err("The rollback buffer write did not produce the planned text".to_string())
    };
    doc.applying.set(false);

    match appended {
        Ok(_) => {
            // `applying` suppresses the changed handler's stale-state cleanup;
            // perform that cleanup explicitly after the real write.
            if tab.proposal.borrow().is_some() {
                drop_proposal(doc, &tab, Outcome::Unanswered);
            }
            if !doc.plan_edits.borrow().is_empty() {
                doc.plan_edits.borrow_mut().clear();
                render_plan(doc);
            }
            tab.graph_stale.set(false);
            tab.dirty.set(true);
            apply_tab_label(&tab.title_label, tab.path.borrow().as_deref(), true);
            update_title(doc);
            refresh_undo_ui(doc);
            doc.rationale_ui.rollback_reason.set_text("");
            render_rationale_after_write(doc);
            set_rationale_status(doc, "Rollback recorded as a new revision", false);
        }
        Err(error) => {
            // Use the same complete compensation as the other explicit writes:
            // text, undo/redo, dirty/stale state, caret and selection all return
            // to their pre-rollback values before the graph error is shown.
            restore_document_write(doc, &write);
            render_rationale(doc);
            set_rationale_error(doc, &format!("Rollback was not recorded: {error}"));
        }
    }
}

/// The thread section's scaffolding (UX-08): the title row (+ Clear
/// history), the turn list, the re-show area. Built once; the list and
/// the detail repaint per record / per click.
fn build_thread_ui(doc: &Rc<EditorDoc>) {
    doc.thread_section.set_margin_start(12);
    doc.thread_section.set_margin_end(12);
    doc.thread_section.set_margin_bottom(8);
    doc.thread_section.set_vexpand(true);

    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title = gtk::Label::new(None);
    i18n::label(&title, "Conversation");
    title.set_xalign(0.0);
    title.add_css_class("heading");
    head.append(&title);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    head.append(&spacer);
    i18n::button(&doc.thread_clear, "Clear history");
    i18n::tooltip(
        &doc.thread_clear,
        "Delete this document's conversation history (the document is untouched)",
    );
    head.append(&doc.thread_clear);
    doc.thread_section.append(&head);

    doc.thread_empty.set_xalign(0.0);
    doc.thread_empty.set_wrap(true);
    doc.thread_empty.add_css_class("dim-label");
    i18n::label(
        &doc.thread_empty,
        "No conversation yet \u{2014} rounds appear here.",
    );
    doc.thread_empty.set_visible(false);
    doc.thread_section.append(&doc.thread_empty);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(200);
    scroller.set_min_content_height(48);
    scroller.set_vexpand(true);
    scroller.set_propagate_natural_height(true);
    scroller.set_child(Some(&doc.thread_list));
    doc.thread_section.append(&scroller);

    doc.thread_detail.set_visible(false);
    doc.thread_section.append(&doc.thread_detail);

    // Clear history: the confirm dialog guards the deletion (the
    // destructive pattern — Cancel is the default; the document itself
    // is never touched).
    let doc_for_clear = doc.clone();
    doc.thread_clear.connect_clicked(move |_| {
        present_clear_history(&doc_for_clear);
    });
}

/// The Clear-history confirmation dialog (UX-08): heading + body +
/// Cancel (default) / Clear (destructive). The response rides the
/// `clear_history_confirmed` probe — only the confirmed response
/// deletes.
fn present_clear_history(doc: &Rc<EditorDoc>) {
    let dlg = adw::AlertDialog::new(None, None);
    i18n::dialog_heading(
        &dlg,
        "Clear this document's conversation history?",
        &[i18n::resp("cancel", "Cancel"), i18n::resp("clear", "Clear")],
    );
    i18n::dialog_body(
        &dlg,
        "The conversation history is deleted from disk. The document itself is untouched.",
    );
    dlg.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
    dlg.set_default_response(Some("cancel"));
    dlg.set_close_response("cancel");
    let doc_for_response = doc.clone();
    dlg.connect_response(None, move |_dlg, response| {
        if clear_history_confirmed(response) {
            clear_history(&doc_for_response);
        }
    });
    dlg.present(Some(&doc.window));
}

/// Clear history (UX-08): delete the document's thread file + the
/// in-session cache — the conversation empties, the DOCUMENT is
/// untouched (the task card's hostile state).
fn clear_history(doc: &Rc<EditorDoc>) {
    let Some(dir) = history::history_dir() else {
        return;
    };
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let key = tab_history_key(&tab);
    history::delete_history(&dir, &key);
    doc.threads.borrow_mut().remove(&key);
    render_thread_list(doc);
    clear_turn_detail(doc);
    eprintln!("[re-gestalt] editor: history cleared ({key})");
}

/// Paint the conversation (UX-08): one row per turn, oldest first —
/// the scope chip, the instruction, the outcome (the model rides the
/// tooltip; the panel is narrow, the density is the designer's call).
/// The thread loads lazily from disk (the re-entry: a restart
/// re-offers the thread).
fn render_thread_list(doc: &Rc<EditorDoc>) {
    let tab = current_tab(doc);
    render_thread_list_for_tab(doc, tab.as_deref());
}

/// Paint the thread for an explicitly resolved tab. `switch-page` uses
/// this variant because current_tab() still names the outgoing page inside
/// the signal; row callbacks retain that tab's id for the insertion guard.
fn render_thread_list_for_tab(doc: &Rc<EditorDoc>, tab: Option<&Tab>) {
    while let Some(old) = doc.thread_list.first_child() {
        doc.thread_list.remove(&old);
    }
    let Some(tab) = tab else {
        doc.thread_empty.set_visible(true);
        return;
    };
    let key = tab_history_key(tab);
    let dir = history::history_dir();
    let turns = {
        let mut threads = doc.threads.borrow_mut();
        let thread = threads.entry(key.clone()).or_insert_with(|| {
            dir.as_ref()
                .and_then(|d| history::read_history(d, &key))
                .unwrap_or_default()
        });
        thread.turns.clone()
    };
    doc.thread_empty.set_visible(turns.is_empty());
    for turn in &turns {
        doc.thread_list.append(&turn_row(doc, turn, tab.id));
    }
}

/// One turn's row (UX-08): the scope chip, the instruction (ellipsized
/// — the full instruction rides the re-show), the outcome. Click
/// re-shows the result.
fn turn_row(doc: &Rc<EditorDoc>, turn: &history::Turn, tab_id: u64) -> gtk::Button {
    let row = gtk::Button::new();
    row.add_css_class("flat");
    let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let chip = gtk::Label::new(None);
    scope_chip(&chip, turn.scope);
    chip.add_css_class("dim-label");
    let instruction = gtk::Label::new(Some(&turn.instruction));
    instruction.set_xalign(0.0);
    instruction.set_ellipsize(gtk::pango::EllipsizeMode::End);
    instruction.set_hexpand(true);
    let outcome = gtk::Label::new(None);
    outcome_chip(&outcome, turn.outcome);
    outcome.add_css_class("dim-label");
    row_box.append(&chip);
    row_box.append(&instruction);
    row_box.append(&outcome);
    row.set_child(Some(&row_box));
    i18n::tooltip_fmt(
        &row,
        "{model} \u{00b7} {outcome}",
        vec![
            ("model".to_string(), turn.model.clone()),
            ("outcome".to_string(), outcome_text(turn.outcome)),
        ],
    );
    let turn_for_click = turn.clone();
    let doc_for_click = doc.clone();
    row.connect_clicked(move |_| {
        show_turn_detail(&doc_for_click, &turn_for_click, tab_id);
    });
    row
}

/// Empty the re-show area (the detail is hidden — the list stands
/// alone; Clear history empties it too).
fn clear_turn_detail(doc: &EditorDoc) {
    while let Some(old) = doc.thread_detail.first_child() {
        doc.thread_detail.remove(&old);
    }
    doc.thread_detail.set_visible(false);
    doc.thread_answer_text.buffer().set_text("");
}

/// Re-show a recorded turn (UX-08): the head (scope, outcome, model,
/// the full instruction) + the result BY SHAPE — the proposal's diff,
/// the plan's edits, the answer (selectable, with Copy and the explicit
/// "Insert at caret" act — UX-F1), or the error. Viewing only: no
/// accept/reject ever rides a recorded turn (the record is a record);
/// the Answer shape's one act is the user's explicit insertion (the
/// DEC-0057 §7 amendment, 2026-12-17 — never automatic). A thread with
/// only Question turns re-shows answers — the UI never assumes a
/// proposal exists.
fn show_turn_detail(doc: &Rc<EditorDoc>, turn: &history::Turn, tab_id: u64) {
    clear_turn_detail(doc);

    let head = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let head_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let chip = gtk::Label::new(None);
    scope_chip(&chip, turn.scope);
    chip.add_css_class("dim-label");
    let outcome = gtk::Label::new(None);
    outcome_chip(&outcome, turn.outcome);
    outcome.add_css_class("dim-label");
    let model = gtk::Label::new(Some(&turn.model));
    model.add_css_class("dim-label");
    model.set_ellipsize(gtk::pango::EllipsizeMode::End);
    head_row.append(&chip);
    head_row.append(&outcome);
    head_row.append(&model);
    head.append(&head_row);
    let instruction = gtk::Label::new(Some(&turn.instruction));
    instruction.set_wrap(true);
    instruction.set_xalign(0.0);
    head.append(&instruction);
    doc.thread_detail.append(&head);

    match turn.result {
        Some(history::ResultShape::Proposal) => {
            let note = gtk::Label::new(None);
            i18n::label(&note, "Recorded turn \u{2014} viewing only");
            note.add_css_class("dim-label");
            note.set_wrap(true);
            note.set_xalign(0.0);
            doc.thread_detail.append(&note);
            if turn.applied_proposal.is_some() {
                let applied_note = gtk::Label::new(None);
                i18n::label(&applied_note, "Applied subset — viewing only");
                applied_note.set_wrap(true);
                applied_note.set_xalign(0.0);
                applied_note.add_css_class("dim-label");
                doc.thread_detail.append(&applied_note);
            }
            if let Some(proposal) = turn.applied_proposal.as_ref().or(turn.proposal.as_ref()) {
                for hunk in &proposal.diff {
                    doc.thread_detail.append(&hunk_label(hunk));
                }
                if let Some(report) = &proposal.contract_report {
                    append_contract_report(&doc.thread_detail, report);
                }
            }
        }
        Some(history::ResultShape::Plan) => {
            let note = gtk::Label::new(None);
            i18n::label(&note, "Recorded turn \u{2014} viewing only");
            note.add_css_class("dim-label");
            note.set_wrap(true);
            note.set_xalign(0.0);
            doc.thread_detail.append(&note);
            if let Some(edits) = &turn.plan {
                for resolved in edits {
                    let old = gtk::Label::new(Some(resolved.edit.old.trim_end()));
                    old.set_xalign(0.0);
                    old.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    old.add_css_class("monospace");
                    doc.thread_detail.append(&old);
                    for hunk in &resolved.diff {
                        doc.thread_detail.append(&hunk_label(hunk));
                    }
                }
            }
        }
        Some(history::ResultShape::Answer) => {
            // The answer: selectable text + Copy + the explicit
            // "Insert at caret" act (UX-F1, owner decision
            // 2026-12-17 — the DEC-0057 §7 amendment). The answer is
            // NEVER applied automatically: the button is the user's
            // explicit choice, and the insertion rides the general
            // rules (staleness, dirty, undo).
            doc.thread_answer_text
                .buffer()
                .set_text(turn.answer.as_deref().unwrap_or(""));
            let answer_scroller = gtk::ScrolledWindow::new();
            answer_scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            answer_scroller.set_max_content_height(240);
            answer_scroller.set_propagate_natural_height(true);
            doc.thread_answer_text
                .set_wrap_mode(gtk::WrapMode::WordChar);
            doc.thread_answer_text.set_editable(false);
            doc.thread_answer_text.set_cursor_visible(false);
            doc.thread_answer_text.set_top_margin(4);
            doc.thread_answer_text.set_bottom_margin(4);
            answer_scroller.set_child(Some(&doc.thread_answer_text));
            doc.thread_detail.append(&answer_scroller);

            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let copy = gtk::Button::new();
            i18n::button(&copy, "Copy");
            i18n::tooltip(&copy, "Copy the answer to the clipboard");
            actions.append(&copy);

            // UX-F1: the explicit act — the answer rides into the
            // document AT THE CARET, as the user's own choice (the
            // DEC-0057 §7 amendment: an explicit act, never automatic).
            // An empty answer has nothing to insert — the button stays
            // insensitive (honest, no status noise).
            let insert = gtk::Button::new();
            i18n::button(&insert, "Insert at caret");
            i18n::tooltip(
                &insert,
                "Insert the answer at the caret (your explicit act)",
            );
            insert.set_sensitive(
                turn.answer
                    .as_deref()
                    .is_some_and(|answer| !answer.is_empty()),
            );
            actions.append(&insert);

            let status = gtk::Label::new(None);
            status.set_xalign(0.0);
            status.add_css_class("dim-label");
            status.set_visible(false);
            actions.append(&status);
            doc.thread_detail.append(&actions);

            let text_for_copy = doc.thread_answer_text.clone();
            let status_for_copy = status.clone();
            copy.connect_clicked(move |_| {
                let buf = text_for_copy.buffer();
                let answer = buf
                    .text(&buf.start_iter(), &buf.end_iter(), true)
                    .to_string();
                match crate::capture::Clipboard::new().write(&answer) {
                    Ok(()) => {
                        i18n::label(&status_for_copy, "Copied to clipboard");
                        status_for_copy.remove_css_class("error");
                        status_for_copy.set_visible(true);
                    }
                    Err(_) => {
                        eprintln!("[re-gestalt] editor: answer copy failed");
                        i18n::label(
                            &status_for_copy,
                            "Copy failed \u{2014} select the answer text and copy it manually",
                        );
                        status_for_copy.add_css_class("error");
                        status_for_copy.set_visible(true);
                    }
                }
            });

            let text_for_insert = doc.thread_answer_text.clone();
            let status_for_insert = status.clone();
            let doc_for_insert = doc.clone();
            let answer_instruction = turn.instruction.clone();
            insert.connect_clicked(move |_| {
                let Some(tab) = current_tab(&doc_for_insert) else {
                    return;
                };
                // The detail belongs to the tab that supplied the row.
                // A stale row or a tab switch must never insert into the
                // document that happens to be current at click time.
                if tab.id != tab_id {
                    return;
                }
                let buf = text_for_insert.buffer();
                let answer = buf
                    .text(&buf.start_iter(), &buf.end_iter(), true)
                    .to_string();
                if answer.is_empty() {
                    return;
                }
                // The act is its own undo step. Persist the revision before
                // invalidating AI state; a failed graph write restores the
                // exact buffer and snapshot stack instead.
                let document = buffer_text(&tab.buffer);
                let write = DocumentWriteSnapshot::capture(&tab);
                *tab.last_edit.borrow_mut() = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(
                        (TYPING_BURST_MS + 10) as u64,
                    ))
                    .unwrap_or_else(std::time::Instant::now);
                tab.snapshots.borrow_mut().gate(document.clone());
                doc_for_insert.applying.set(true);
                let mut caret = tab.buffer.iter_at_offset(tab.buffer.cursor_position());
                tab.buffer.insert(&mut caret, &answer);
                tab.buffer.place_cursor(&caret);
                doc_for_insert.applying.set(false);
                let after = buffer_text(&tab.buffer);
                if after == document {
                    restore_document_write(&doc_for_insert, &write);
                    i18n::label(&status_for_insert, "Insertion produced no document change");
                    status_for_insert.add_css_class("error");
                    status_for_insert.set_visible(true);
                    return;
                }
                tab.graph_stale.set(true);
                let rationale = crate::rationale::Rationale::new(
                    format!(
                        "answer:{}:{}:{}",
                        tab.graph_session,
                        tab.id,
                        uuid::Uuid::new_v4()
                    ),
                    crate::rationale::RationaleSource::ConversationAnswer,
                    if answer_instruction.trim().is_empty() {
                        "Insert answer at caret".to_string()
                    } else {
                        answer_instruction.clone()
                    },
                    crate::rationale::RationaleDecision::Inserted,
                    Vec::new(),
                    document.clone(),
                    after.clone(),
                );
                if let Err(error) = record_graph_revision(
                    &tab,
                    Vec::new(),
                    "Inserted answer",
                    &document,
                    &after,
                    rationale,
                ) {
                    restore_document_write(&doc_for_insert, &write);
                    i18n::label(&status_for_insert, &error);
                    status_for_insert.add_css_class("error");
                    status_for_insert.set_visible(true);
                    render_rationale(&doc_for_insert);
                    return;
                }
                // The changed handler was guarded during the splice. Now
                // that the durable revision exists, invalidate this write's
                // stale proposal/plan explicitly.
                if tab.proposal.borrow().is_some() {
                    drop_proposal(&doc_for_insert, &tab, Outcome::Unanswered);
                }
                if !doc_for_insert.plan_edits.borrow().is_empty() {
                    doc_for_insert.plan_edits.borrow_mut().clear();
                    render_plan(&doc_for_insert);
                }
                i18n::label(&status_for_insert, "Inserted at caret");
                status_for_insert.remove_css_class("error");
                status_for_insert.set_visible(true);
                eprintln!(
                    "[re-gestalt] editor: answer inserted at caret ({} characters)",
                    answer.chars().count()
                );
                render_rationale_after_write(&doc_for_insert);
            });
        }
        Some(history::ResultShape::Error) => {
            let err = gtk::Label::new(Some(turn.error.as_deref().unwrap_or("")));
            err.set_wrap(true);
            err.set_xalign(0.0);
            err.add_css_class("error");
            doc.thread_detail.append(&err);
        }
        // A pending turn never reaches the list (records land at the
        // terminal state); defensive — the head alone stands.
        None => {}
    }
    doc.thread_detail.set_visible(true);
}

/// Show a /btw answer without recording it. The only persistence action is
/// the explicitly labelled button; until that click, neither the thread cache
/// nor its disk file receives the question or answer.
fn show_transient_answer(doc: &Rc<EditorDoc>, turn: &history::Turn, target: &TabTarget) {
    show_turn_detail(doc, turn, target.id);
    let add = gtk::Button::new();
    i18n::button(&add, "Add answer to context");
    i18n::tooltip(
        &add,
        "Persist this answer in the conversation only after your explicit click",
    );
    let doc_for_add = doc.clone();
    let turn_for_add = turn.clone();
    let key = target.thread_key.clone();
    add.connect_clicked(move |button| {
        let Some(answer) = turn_for_add.answer.as_deref() else {
            return;
        };
        if crate::side_channel::persist_answer(answer, true).is_none() {
            return;
        }
        record_turn(&doc_for_add, &key, turn_for_add.clone());
        button.set_sensitive(false);
        set_instruct_status(&doc_for_add, &i18n::msg("Added answer to context"), false);
    });
    doc.thread_detail.append(&add);
}

fn buffer_selection_offsets(buffer: &gtk::TextBuffer) -> (i32, i32) {
    (
        buffer.iter_at_mark(&buffer.get_insert()).offset(),
        buffer.iter_at_mark(&buffer.selection_bound()).offset(),
    )
}

fn restore_buffer_selection(buffer: &gtk::TextBuffer, caret: i32, selection_bound: i32) {
    let caret = buffer.iter_at_offset(caret);
    let selection_bound = buffer.iter_at_offset(selection_bound);
    buffer.select_range(&caret, &selection_bound);
}

/// The exact pre-write state needed to compensate a failed explicit revision.
/// The graph and GTK buffer are separate stores, so a failed persistence write
/// must not leave an unrecorded buffer edit behind.
struct DocumentWriteSnapshot {
    tab_id: u64,
    document_key: String,
    before: String,
    dirty: bool,
    graph_stale: bool,
    undo: Vec<String>,
    redo: Vec<String>,
    /// GTK's insert and selection-bound marks are character offsets. Keeping
    /// both preserves a reversed selection as well as a collapsed caret.
    caret: i32,
    selection_bound: i32,
}

impl DocumentWriteSnapshot {
    fn capture(tab: &Tab) -> Self {
        let snapshots = tab.snapshots.borrow();
        let (caret, selection_bound) = buffer_selection_offsets(&tab.buffer);
        Self {
            tab_id: tab.id,
            document_key: tab_graph_document_key(tab),
            before: buffer_text(&tab.buffer),
            dirty: tab.dirty.get(),
            graph_stale: tab.graph_stale.get(),
            undo: snapshots.undo.clone(),
            redo: snapshots.redo.clone(),
            caret,
            selection_bound,
        }
    }
}

fn restore_document_write(doc: &EditorDoc, snapshot: &DocumentWriteSnapshot) {
    let Some(tab) = tab_by_id(doc, snapshot.tab_id) else {
        eprintln!("[re-gestalt] editor: cannot restore a write for a closed tab");
        return;
    };
    if tab_graph_document_key(&tab) != snapshot.document_key {
        eprintln!("[re-gestalt] editor: cannot restore a write after document identity changed");
        return;
    }
    if buffer_text(&tab.buffer) != snapshot.before {
        doc.applying.set(true);
        tab.buffer.set_text(&snapshot.before);
        doc.applying.set(false);
    }
    *tab.snapshots.borrow_mut() = SnapshotStack {
        undo: snapshot.undo.clone(),
        redo: snapshot.redo.clone(),
    };
    restore_buffer_selection(&tab.buffer, snapshot.caret, snapshot.selection_bound);
    tab.graph_stale.set(snapshot.graph_stale);
    tab.dirty.set(snapshot.dirty);
    apply_tab_label(
        &tab.title_label,
        tab.path.borrow().as_deref(),
        snapshot.dirty,
    );
    update_title(doc);
    refresh_undo_ui_for_tab(doc, Some(&tab));
    refresh_rationale_controls(doc);
}

/// Programmatic document rewrite (plan applies and search/replace): the
/// applying guard keeps the changed handler from dropping the plan/proposal
/// this very apply owns; dirty + title + placeholder still sync. No other AI
/// flow may use this bypass while a recipe awaits its explicit decision.
fn write_document_text_tracked(doc: &EditorDoc, text: &str) -> Option<DocumentWriteSnapshot> {
    if editor_ai_busy(doc) {
        return None;
    }
    let tab = current_tab(doc)?;
    let before = buffer_text(&tab.buffer);
    if before == text {
        return None;
    }
    let snapshot = DocumentWriteSnapshot::capture(&tab);
    doc.applying.set(true);
    // Every programmatic apply is a gate event: undo crosses it.
    tab.snapshots.borrow_mut().gate(before);
    tab.buffer.set_text(text);
    doc.applying.set(false);
    // The changed handler is deliberately suppressed for this programmatic
    // write. Search/replace remains unrecorded; plan callers clear this flag
    // only after their rationale has been appended successfully.
    tab.graph_stale.set(true);
    if current_tab(doc).is_some_and(|current| current.id == tab.id) {
        doc.rationale_ui.rollback.set_sensitive(false);
    }
    Some(snapshot)
}

fn write_document_text(doc: &EditorDoc, text: &str) -> bool {
    write_document_text_tracked(doc, text).is_some()
}

fn record_plan_revision(
    doc: &Rc<EditorDoc>,
    root_content: &str,
    content: &str,
) -> Result<(), String> {
    let Some(tab) = current_tab(doc) else {
        let error = "The selected document is no longer current".to_string();
        set_plan_status(doc, &error, true);
        return Err(error);
    };
    let rationale = crate::rationale::Rationale::new(
        format!(
            "plan:{}:{}:{}",
            tab.graph_session,
            tab.id,
            uuid::Uuid::new_v4()
        ),
        crate::rationale::RationaleSource::Plan,
        doc.plan_input.text().to_string(),
        crate::rationale::RationaleDecision::PlanApplied,
        Vec::new(),
        root_content,
        content,
    );
    match record_graph_revision(
        &tab,
        Vec::new(),
        "Plan edit",
        root_content,
        content,
        rationale,
    ) {
        Ok(()) => {
            render_rationale_after_write(doc);
            Ok(())
        }
        Err(error) => {
            eprintln!("[re-gestalt] editor: document graph plan revision: {error}");
            set_plan_status(doc, &error, true);
            set_rationale_error(doc, &error);
            render_rationale(doc);
            Err(error)
        }
    }
}

/// The burst boundary for typed text. The buffer's INSERT and
/// DELETE signals fire BEFORE the change, so the state a burst must
/// return to is captured exactly (the changed signal only knows the
/// after). Programmatic writes gate themselves (set_document, accept,
/// plan applies, the history writes) and never fold a burst here.
fn typing_boundary(doc: &Rc<EditorDoc>, tab: &Rc<Tab>) {
    if doc.applying.get() {
        return;
    }
    let now = std::time::Instant::now();
    if now.duration_since(*tab.last_edit.borrow()).as_millis() >= TYPING_BURST_MS {
        tab.snapshots.borrow_mut().gate(buffer_text(&tab.buffer));
    }
    *tab.last_edit.borrow_mut() = now;
}

/// The header Undo/Redo sensitivity follows the CURRENT tab's stacks.
fn refresh_undo_ui(doc: &EditorDoc) {
    let tab = current_tab(doc);
    refresh_undo_ui_for_tab(doc, tab.as_deref());
}

/// Paint Undo/Redo for an explicitly resolved tab. This is the
/// switch-page variant; the ordinary path resolves the current tab first.
fn refresh_undo_ui_for_tab(doc: &EditorDoc, tab: Option<&Tab>) {
    match tab {
        Some(tab) => {
            let snapshots = tab.snapshots.borrow();
            doc.undo_button.set_sensitive(!snapshots.undo.is_empty());
            doc.redo_button.set_sensitive(!snapshots.redo.is_empty());
        }
        None => {
            doc.undo_button.set_sensitive(false);
            doc.redo_button.set_sensitive(false);
        }
    }
}

/// Undo across gate events: the stack is PER TAB — the write
/// rides `applying` (it must not fold a burst snapshot of itself), and
/// the stale AI state drops by hand (the applying guard suppressed the
/// changed handler's staleness path — the text moved under any
/// proposal/plan). Dirty stays honest: a history write is a text change
/// against the saved baseline (recovering the exact saved state would
/// need a saved-text copy — not in this scope).
fn undo_tab(doc: &Rc<EditorDoc>) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some(prev) = tab.snapshots.borrow_mut().undo(buffer_text(&tab.buffer)) else {
        refresh_undo_ui(doc);
        return;
    };
    write_history_text(doc, &tab, &prev);
    eprintln!(
        "[re-gestalt] editor: undo ({} steps back)",
        tab.snapshots.borrow().undo.len()
    );
}

fn redo_tab(doc: &Rc<EditorDoc>) {
    let Some(tab) = current_tab(doc) else {
        return;
    };
    let Some(next) = tab.snapshots.borrow_mut().redo(buffer_text(&tab.buffer)) else {
        refresh_undo_ui(doc);
        return;
    };
    write_history_text(doc, &tab, &next);
    eprintln!(
        "[re-gestalt] editor: redo ({} steps forward)",
        tab.snapshots.borrow().redo.len()
    );
}

fn write_history_text(doc: &Rc<EditorDoc>, tab: &Tab, text: &str) {
    doc.applying.set(true);
    tab.buffer.set_text(text);
    doc.applying.set(false);
    // Undo/redo are real buffer changes but do not carry a new user
    // instruction. Never let them masquerade as a recorded graph head.
    tab.graph_stale.set(true);
    doc.rationale_ui.rollback.set_sensitive(false);
    // UX-F3: the programmatic text change abandons THIS tab's pending
    // proposal (UX-07: never answered, not a reject).
    if tab.proposal.borrow().is_some() {
        drop_proposal(doc, tab, Outcome::Unanswered);
    }
    if !doc.plan_edits.borrow().is_empty() {
        doc.plan_edits.borrow_mut().clear();
        render_plan(doc);
    }
    tab.dirty.set(true);
    apply_tab_label(&tab.title_label, tab.path.borrow().as_deref(), true);
    update_title(doc);
    refresh_undo_ui(doc);
}

/// Accept ONE plan edit: apply through the resolver against the CURRENT
/// text (a stored range would splice at shifted positions after earlier
/// applies), then re-resolve the remaining anchors.
fn accept_plan_edit(doc: &Rc<EditorDoc>, index: usize) {
    if editor_ai_busy(doc) {
        return;
    }
    let edits = doc.plan_edits.borrow().clone();
    let Some(target) = edits.get(index) else {
        return;
    };
    if target.status != "unique" {
        return;
    }
    let document = match current_text(doc) {
        Some(document) => document,
        None => return,
    };
    let resolved = ai::resolve_anchor(&document, &target.edit);
    let next = match ai::apply_resolved(&document, &resolved) {
        Ok(next) => next,
        Err(e) => {
            // The resolver refused (stale/ambiguous since the last
            // repaint) — name it, change nothing.
            eprintln!("[re-gestalt] editor: plan apply refused: {e}");
            set_plan_status(doc, &e, true);
            return;
        }
    };
    let Some(write) = write_document_text_tracked(doc, &next) else {
        return;
    };
    if record_plan_revision(doc, &document, &next).is_err() {
        restore_document_write(doc, &write);
        render_plan(doc);
        return;
    }
    // UX-07: applying a plan's edit IS the plan's acceptance — the
    // thread's latest plan turn records it.
    record_plan_applied(doc);
    let rest: Vec<ai::PlannedEdit> = edits
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, e)| e.edit.clone())
        .collect();
    *doc.plan_edits.borrow_mut() = if rest.is_empty() {
        Vec::new()
    } else {
        ai::resolve_plan(&next, &rest)
    };
    set_plan_status(doc, "", false);
    render_plan(doc);
    eprintln!("[re-gestalt] editor: plan edit {index} applied, anchors re-resolved");
}

/// Apply an ambiguous edit at the user's CHOSEN occurrence (UX-F2):
/// the picker is the ambiguous edit's fix — the chip names the problem,
/// the occurrence rows give the choice. The apply-time contract holds:
/// the offsets RE-RESOLVE against the current text (never the stored
/// list); a stale pick refuses honestly and the checklist re-resolves.
fn accept_plan_edit_at(doc: &Rc<EditorDoc>, index: usize, occurrence: usize) {
    if editor_ai_busy(doc) {
        return;
    }
    let edits = doc.plan_edits.borrow().clone();
    let Some(target) = edits.get(index) else {
        return;
    };
    // The picker belongs to the AMBIGUOUS edits — the unique accept
    // path stays the resolver's own.
    if target.status != "ambiguous" {
        return;
    }
    let document = match current_text(doc) {
        Some(document) => document,
        None => return,
    };
    let resolved = ai::resolve_anchor_at(&document, &target.edit, occurrence);
    let next = match ai::apply_resolved(&document, &resolved) {
        Ok(next) => next,
        Err(e) => {
            // The pick is stale (the occurrence moved or vanished) —
            // name it, change nothing, re-resolve the list.
            eprintln!("[re-gestalt] editor: occurrence pick refused: {e}");
            set_plan_status(doc, &e, true);
            let anchors: Vec<ai::PlannedEdit> = edits.iter().map(|r| r.edit.clone()).collect();
            *doc.plan_edits.borrow_mut() = ai::resolve_plan(&document, &anchors);
            render_plan(doc);
            return;
        }
    };
    let Some(write) = write_document_text_tracked(doc, &next) else {
        return;
    };
    if record_plan_revision(doc, &document, &next).is_err() {
        restore_document_write(doc, &write);
        render_plan(doc);
        return;
    }
    // UX-07: applying a plan's edit IS the plan's acceptance — the
    // thread's latest plan turn records it.
    record_plan_applied(doc);
    let rest: Vec<ai::PlannedEdit> = edits
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, e)| e.edit.clone())
        .collect();
    *doc.plan_edits.borrow_mut() = if rest.is_empty() {
        Vec::new()
    } else {
        ai::resolve_plan(&next, &rest)
    };
    set_plan_status(doc, "", false);
    render_plan(doc);
    eprintln!(
        "[re-gestalt] editor: plan edit {index} applied at occurrence {occurrence}, anchors re-resolved"
    );
}

/// Apply all UNIQUE edits (unclear ones stay in the checklist for the
/// user). Each apply runs on the document the previous apply produced;
/// one refusal aborts the whole batch BEFORE touching the buffer (the
/// applyAllUnique transaction shape).
fn apply_all_unique(doc: &Rc<EditorDoc>) {
    if editor_ai_busy(doc) {
        return;
    }
    let edits = doc.plan_edits.borrow().clone();
    let unique: Vec<ai::PlannedEdit> = edits
        .iter()
        .filter(|e| e.status == "unique")
        .map(|e| e.edit.clone())
        .collect();
    if unique.is_empty() {
        return;
    }
    let mut text = match current_text(doc) {
        Some(text) => text,
        None => return,
    };
    let root_content = text.clone();
    for edit in &unique {
        let resolved = ai::resolve_anchor(&text, edit);
        text = match ai::apply_resolved(&text, &resolved) {
            Ok(next) => next,
            Err(e) => {
                eprintln!("[re-gestalt] editor: plan batch refused: {e} — nothing applied");
                set_plan_status(doc, &e, true);
                return;
            }
        };
    }
    let Some(write) = write_document_text_tracked(doc, &text) else {
        return;
    };
    if record_plan_revision(doc, &root_content, &text).is_err() {
        restore_document_write(doc, &write);
        render_plan(doc);
        return;
    }
    let rest: Vec<ai::PlannedEdit> = edits
        .iter()
        .filter(|e| e.status != "unique")
        .map(|e| e.edit.clone())
        .collect();
    *doc.plan_edits.borrow_mut() = if rest.is_empty() {
        Vec::new()
    } else {
        ai::resolve_plan(&text, &rest)
    };
    // UX-07: the batch applied — the thread's latest plan turn
    // records the acceptance.
    record_plan_applied(doc);
    set_plan_status(doc, "", false);
    render_plan(doc);
    eprintln!(
        "[re-gestalt] editor: plan applied {} unique edits",
        unique.len()
    );
}

/// The header model select's options (UX-01): the persisted model is
/// ALWAYS first (the `modelOptions` contract — a failed or empty fetch
/// still offers it), then the fetched models, deduped. The pure list
/// logic is the shared `settings_win::model_options` (tested there);
/// this is the widget-side rebuild.
fn rebuild_model_dropdown(dropdown: &gtk::DropDown, current: &str, available: &[String]) {
    let options = crate::settings_win::model_options(current, available);
    let refs: Vec<&str> = options.iter().map(String::as_str).collect();
    let list = gtk::StringList::new(&refs);
    dropdown.set_model(Some(&list));
    // The selection is always first (the contract above) — index 0.
    dropdown.set_selected(0);
}

/// Open/present the editor window (created once, then re-presented). The
/// tray "Editor" action's destination.
pub fn open_editor(app: &gtk::Application, state: &EditorState) {
    if state.borrow().is_none() {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .default_width(720)
            .default_height(480)
            .build();
        i18n::window_title(&window, "Untitled \u{2014} re.gestalt Editor", &[]);

        // The document tabs: one Notebook, one Tab per document
        // (each tab owns its TextView/buffer surface — a detached
        // TextBuffer would keep the dirty flag off the visible text, the
        // lesson the first editor probe measured 2026-12-16).
        let notebook = gtk::Notebook::new();
        notebook.set_scrollable(true);

        // Source ↔ Rendered: a Stack swaps the two surfaces; the
        // rendered page is REBUILT from the buffer on every switch (the
        // document stays small — an editor card, not a file viewer — and
        // the viewMode contract "the toggle only switches the
        // surface" holds: the buffer is never touched).
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::None);
        let rendered = gtk::Box::new(gtk::Orientation::Vertical, 8);
        rendered.set_valign(gtk::Align::Start);
        let rendered_scroll = gtk::ScrolledWindow::new();
        rendered_scroll.set_hexpand(true);
        rendered_scroll.set_vexpand(true);
        rendered_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        rendered_scroll.set_child(Some(&rendered));

        // The Undo/Redo pair — built before the doc (fields),
        // packed into the header below.
        let undo_button = gtk::Button::from_icon_name("edit-undo-symbolic");
        i18n::tooltip(&undo_button, "Undo (Ctrl+Z)");
        undo_button.set_sensitive(false);
        let redo_button = gtk::Button::from_icon_name("edit-redo-symbolic");
        i18n::tooltip(&redo_button, "Redo (Ctrl+Shift+Z)");
        redo_button.set_sensitive(false);

        // The Plan toggle — built before the doc (field),
        // packed into the header below.
        let plan_toggle = gtk::ToggleButton::new();
        i18n::toggle(&plan_toggle, "Plan");
        i18n::tooltip(
            &plan_toggle,
            "Describe changes for the whole document (Ctrl+Shift+I)",
        );

        // The panel toggle (UX-05) — built before the doc (field),
        // packed into the header below. The icon is the GNOME sidebar
        // idiom (measured 2026-12-17: sidebar-show-right-symbolic ships
        // with the Adwaita theme); the toggle's active state IS the
        // panel state (the show-sidebar notify syncs it).
        let panel_toggle = gtk::ToggleButton::new();
        panel_toggle.set_icon_name("sidebar-show-right-symbolic");
        i18n::tooltip(&panel_toggle, "AI panel");

        // The question override (UX-08) — the "?" affordance in the
        // panel header: the next turn is a Question turn (the read-only
        // chat call), whatever the selection says. The icon is the
        // Adwaita question idiom (measured 2026-12-17:
        // dialog-question-symbolic ships with the theme).
        let question_toggle = gtk::ToggleButton::new();
        question_toggle.set_icon_name("dialog-question-symbolic");
        i18n::tooltip(
            &question_toggle,
            "Question mode — ask about the document instead of editing (read-only)",
        );

        // AW-B05 opens a separate, non-destructive tournament surface in the
        // same AI sidebar. Its toggle is independent of Question mode.
        let tournament_toggle = gtk::ToggleButton::new();
        i18n::toggle(&tournament_toggle, "Tournament");
        i18n::tooltip(
            &tournament_toggle,
            "Generate, compare, recombine and explicitly choose a variant",
        );

        // Snapshots cross from reqwest tasks to the GTK main context over
        // this editor-owned channel. Each round clones the sender; there is
        // no process-global request registry.
        let (request_tx, request_rx) = std::sync::mpsc::channel::<ai::RequestSnapshot>();
        let (recipe_tx, recipe_rx) = std::sync::mpsc::channel::<RecipeMsg>();
        let doc = Rc::new(EditorDoc {
            window: window.clone(),
            toast: adw::ToastOverlay::new(),
            stack,
            rendered,
            view_mode: Rc::new(Cell::new(EditorView::Source)),
            notebook,
            tabs: Rc::new(RefCell::new(Vec::new())),
            undo_button: undo_button.clone(),
            redo_button: redo_button.clone(),
            split: adw::OverlaySplitView::new(),
            chip: gtk::Label::new(None),
            panel_toggle: panel_toggle.clone(),
            inspector_toggle: gtk::ToggleButton::new(),
            inspector_panel: gtk::Box::new(gtk::Orientation::Vertical, 6),
            inspector_empty: gtk::Label::new(None),
            inspector_scroller: gtk::ScrolledWindow::new(),
            inspector_text: gtk::TextView::new(),
            inspector_status: gtk::Label::new(None),
            inspector_actions: gtk::Box::new(gtk::Orientation::Horizontal, 6),
            inspector_send: gtk::Button::new(),
            inspector_cancel: gtk::Button::new(),
            inspector_note: gtk::Label::new(None),
            request_tx: request_tx.clone(),
            instruct_bar: gtk::Box::new(gtk::Orientation::Vertical, 4),
            intent_button: gtk::MenuButton::new(),
            instruct_entry: gtk::Entry::new(),
            instruct_status: gtk::Label::new(None),
            instruct_preview: PreviewView::new(),
            plan_preview: PreviewView::new(),
            propose_button: gtk::Button::new(),
            diff_panel: gtk::Box::new(gtk::Orientation::Vertical, 6),
            diff_rows: gtk::Box::new(gtk::Orientation::Vertical, 0),
            diff_apply_approved: gtk::Button::new(),
            diff_review_status: gtk::Label::new(None),
            applying: Rc::new(Cell::new(false)),
            inflight: Rc::new(Cell::new(false)),
            instruct_round: Rc::new(Cell::new(None)),
            plan_mode: Rc::new(Cell::new(false)),
            plan_toggle: plan_toggle.clone(),
            plan_bar: gtk::Box::new(gtk::Orientation::Vertical, 4),
            plan_input: gtk::Entry::new(),
            plan_run: gtk::Button::new(),
            plan_status: gtk::Label::new(None),
            plan_panel: gtk::Box::new(gtk::Orientation::Vertical, 6),
            plan_items: gtk::Box::new(gtk::Orientation::Vertical, 8),
            plan_apply_buttons: Rc::new(RefCell::new(Vec::new())),
            plan_apply_all: gtk::Button::new(),
            plan_edits: Rc::new(RefCell::new(Vec::new())),
            plan_busy: Rc::new(Cell::new(false)),
            plan_round: Rc::new(Cell::new(None)),
            tournament_toggle: tournament_toggle.clone(),
            tournament_ui: TournamentUi::new(),
            tournament_state: Rc::new(RefCell::new(None)),
            tournament_busy: Rc::new(Cell::new(false)),
            tournament_round: Rc::new(Cell::new(None)),
            threads: RefCell::new(HashMap::new()),
            question_toggle: question_toggle.clone(),
            context_ui: ContextUi::new(),
            critique_ui: CritiqueUi::new(),
            critique_role: Rc::new(Cell::new(0)),
            recipe_ui: RecipeUi::new(),
            recipe_library: Rc::new(RefCell::new(recipes::default_library())),
            recipe_library_ready: Rc::new(Cell::new(false)),
            recipe_session: Rc::new(RefCell::new(None)),
            recipe_tx: recipe_tx.clone(),
            thread_section: gtk::Box::new(gtk::Orientation::Vertical, 6),
            thread_list: gtk::Box::new(gtk::Orientation::Vertical, 2),
            thread_empty: gtk::Label::new(None),
            thread_clear: gtk::Button::new(),
            thread_detail: gtk::Box::new(gtk::Orientation::Vertical, 6),
            thread_answer_text: gtk::TextView::new(),
            variant_ui: VariantUi::new(),
            rationale_ui: RationaleUi::new(),
            search_bar: gtk::Box::new(gtk::Orientation::Vertical, 4),
            search_entry: gtk::Entry::new(),
            replace_entry: gtk::Entry::new(),
            replace_button: gtk::Button::new(),
            replace_all_button: gtk::Button::new(),
            case_toggle: gtk::ToggleButton::new(),
            search_counter: gtk::Label::new(None),
            search_state: Rc::new(RefCell::new(SearchState::default())),
            retag_scheduled: Rc::new(Cell::new(false)),
            tab_seq: Cell::new(0),
            autosave_scheduled: Rc::new(Cell::new(false)),
            recovery_offered: Rc::new(Cell::new(false)),
            thinking: Rc::new(RefCell::new(ThinkingUiState::default())),
            rhetorical: Rc::new(RefCell::new(crate::rhetoric::RhetoricalControls::default())),
            tone_preview_state: Rc::new(RefCell::new(crate::tone::TonePreviewState::default())),
            tone_preview_ui: Rc::new(RefCell::new(None)),
            styleguide_state: Rc::new(RefCell::new(crate::styleguide::StyleguideState::default())),
            styleguide_ui: Rc::new(RefCell::new(None)),
            tone_detect: gtk::Button::new(),
            styleguide_suggest: gtk::Button::new(),
            sampling: Rc::new(Cell::new(0)),
            presentation: Rc::new(Cell::new(0)),
            textart: Rc::new(Cell::new(0)),
            tone: Rc::new(Cell::new(0)),
            contract: Rc::new(Cell::new(0)),
            budget: Rc::new(Cell::new(1)),
            compression: Rc::new(Cell::new(None)),
        });

        build_inspector_ui(&doc);
        build_context_ui(&doc);
        build_critique_ui(&doc);
        build_recipe_ui(&doc);
        build_variant_ui(&doc);
        build_rationale_ui(&doc);
        {
            let doc_for_revise = doc.clone();
            doc.rationale_ui
                .revise
                .connect_clicked(move |_| prefill_rationale_revision(&doc_for_revise));
            let doc_for_rollback = doc.clone();
            doc.rationale_ui
                .rollback
                .connect_clicked(move |_| rollback_rationale_revision(&doc_for_rollback));
        }

        // The struct-built action buttons carry their translated,
        // registered labels right after construction.
        i18n::button(&doc.propose_button, "Propose");
        i18n::button(&doc.plan_run, "Create plan");
        i18n::button(&doc.plan_apply_all, "Apply all unique");
        i18n::button(&doc.replace_button, "Replace");
        i18n::button(&doc.replace_all_button, "Replace all");

        // The assistant handoff (NR-44): the selection — or the whole
        // document without one — rides to the assistant window as an
        // explicit text source (Ctrl+Shift+A; DEC-0054). The tooltip
        // carries the key (the in-app documentation pattern).
        let ask_button = gtk::Button::from_icon_name("help-about-symbolic");
        i18n::tooltip(&ask_button, "Ask the assistant (Ctrl+Shift+A)");
        let doc_for_ask = doc.clone();
        ask_button.connect_clicked(move |_| handoff_to_assistant(&doc_for_ask));

        // --- The chrome (the pattern: ToolbarView + HeaderBar as
        // content). The document actions lead; the view toggle and the
        // close action trail.
        let header = adw::HeaderBar::new();
        let open_button = gtk::Button::from_icon_name("folder-open-symbolic");
        i18n::tooltip(&open_button, "Open file\u{2026}");
        // NR-42: the recent-files surface — a popover list, rebuilt
        // on every show (the store is the truth, the popover never
        // caches).
        let recent_button = gtk::MenuButton::new();
        recent_button.set_icon_name("document-open-recent-symbolic");
        i18n::tooltip(&recent_button, "Open recent");
        let recent_popover = gtk::Popover::new();
        recent_popover.set_has_arrow(true);
        let recent_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        recent_list.set_margin_top(8);
        recent_list.set_margin_bottom(8);
        recent_list.set_margin_start(12);
        recent_list.set_margin_end(12);
        let header_label = gtk::Label::new(None);
        i18n::label(&header_label, "Recent files");
        header_label.add_css_class("heading");
        header_label.set_halign(gtk::Align::Start);
        header_label.set_margin_bottom(4);
        recent_list.append(&header_label);
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 0);
        recent_list.append(&rows);
        recent_popover.set_child(Some(&recent_list));
        let doc_for_recent = doc.clone();
        recent_popover.connect_show(move |popover| {
            rebuild_recent_popover(popover, &rows, &doc_for_recent);
        });
        recent_button.set_popover(Some(&recent_popover));
        let save_button = gtk::Button::from_icon_name("document-save-symbolic");
        i18n::tooltip(&save_button, "Save (Ctrl+S)");
        let save_as_button = gtk::Button::from_icon_name("document-save-as-symbolic");
        i18n::tooltip(&save_as_button, "Save as\u{2026}");
        let close_button = gtk::Button::from_icon_name("window-close-symbolic");
        i18n::tooltip(&close_button, "Close editor");
        let toggle_button = gtk::Button::new();
        i18n::button(&toggle_button, "Rendered");
        i18n::tooltip(&toggle_button, "Switch to the rendered view");
        header.pack_start(&open_button);
        header.pack_start(&recent_button);
        header.pack_start(&save_button);
        header.pack_start(&save_as_button);
        header.pack_start(&undo_button);
        header.pack_start(&redo_button);
        header.pack_start(&ask_button);
        header.pack_end(&close_button);
        header.pack_end(&toggle_button);
        header.pack_end(&plan_toggle);
        header.pack_end(&tournament_toggle);
        header.pack_end(&panel_toggle);

        // The model selector (UX-01; audit F01/F10): the editor shows
        // the active model and lets the user pick one — the SAME store
        // key the assistant persists to (`keys::MODEL`), so both windows
        // stay in sync. The editor's rounds re-read the store per round
        // (`Store::open().ai_config()`), so a new selection takes effect
        // on the very next round — no plumbing through the AI contracts.
        let active_model = Rc::new(RefCell::new(
            crate::settings::Store::open().ai_config().model,
        ));
        let fetched_models: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let model_dropdown = gtk::DropDown::from_strings(&[]);
        i18n::tooltip(&model_dropdown, "Model");
        rebuild_model_dropdown(&model_dropdown, &active_model.borrow(), &[]);
        {
            let active = active_model.clone();
            let fetched = fetched_models.clone();
            model_dropdown.connect_selected_notify(move |dd| {
                let Some(string) = dd
                    .model()
                    .and_then(|m| m.downcast::<gtk::StringList>().ok())
                    .and_then(|list| list.string(dd.selected()))
                    .map(|s| s.to_string())
                else {
                    return;
                };
                // The equality guard: the programmatic rebuilds below
                // re-fire the notify — a no-op when nothing changed
                // (the assistant's ModelSelected guards the same way).
                if string == *active.borrow() {
                    return;
                }
                // The selection persists (the store's set_string
                // contract); the next round reads it live.
                *active.borrow_mut() = string.clone();
                rebuild_model_dropdown(dd, &active.borrow(), &fetched.borrow());
                if let Err(e) =
                    crate::settings::Store::open().set_string(crate::settings::keys::MODEL, &string)
                {
                    eprintln!("[re-gestalt] editor: could not persist model: {e}");
                }
            });
        }
        // The model list (the on-open fetch — the assistant's pattern):
        // the fetch runs on relm4's tokio runtime; the result crosses to
        // the main thread over an mpsc channel a glib timeout drains (the
        // house cross-thread rule). A failed fetch keeps the persisted
        // model (the modelOptions contract) and logs honestly.
        let (model_tx, model_rx) = std::sync::mpsc::channel::<Result<Vec<String>, String>>();
        {
            let tx = model_tx.clone();
            relm4::spawn(async move {
                let config = crate::settings::Store::open().ai_config();
                let _ = tx.send(ai::fetch_models(&config).await);
            });
        }
        {
            let dd = model_dropdown.clone();
            let active = active_model.clone();
            let fetched = fetched_models.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
                let Ok(result) = model_rx.try_recv() else {
                    return gtk::glib::ControlFlow::Continue;
                };
                match result {
                    Ok(models) => {
                        *fetched.borrow_mut() = models;
                        rebuild_model_dropdown(&dd, &active.borrow(), &fetched.borrow());
                    }
                    Err(e) => {
                        eprintln!("[re-gestalt] editor: model list: {e}");
                    }
                }
                gtk::glib::ControlFlow::Break
            });
        }
        // The sync bridge (UX-01): the assistant's selector writes the
        // SAME key — the watch keeps this dropdown honest. The editor's
        // OWN write re-fires the watch; the equality guard makes that a
        // no-op. The JSON fallback has no change signal (the watch
        // reports false) — the dropdown then refreshes on the next
        // window open (the store is the truth).
        {
            let dd = model_dropdown.clone();
            let active = active_model.clone();
            let fetched = fetched_models.clone();
            crate::settings::Store::open().watch_string(crate::settings::keys::MODEL, {
                move |value| {
                    if value == *active.borrow() {
                        return;
                    }
                    *active.borrow_mut() = value.to_string();
                    rebuild_model_dropdown(&dd, &active.borrow(), &fetched.borrow());
                }
            });
        }
        header.pack_end(&model_dropdown);

        // The thinking controls (AW-04): a menu button + popover with
        // the enable toggle, the reasoning depth and the thinking
        // style — the rounds read the state when they build their
        // `PromptSelections` (the toggle gates composition AND the
        // request payload, DEC-0058/0059).
        let thinking_state = doc.thinking.clone();
        let thinking_button = gtk::MenuButton::new();
        // The MenuButton's label is set from the msgid at construction
        // (the internal label is not addressable for the live-switch
        // registry — measured: gtk4 0.11.5 MenuButton exposes no
        // label widget; the popover's own widgets ARE registered).
        thinking_button.set_label(&i18n::msg("Thinking"));
        i18n::tooltip(
            &thinking_button,
            "Thinking controls — reasoning depth and style",
        );
        let thinking_popover = gtk::Popover::new();
        thinking_popover.set_has_arrow(true);
        let thinking_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        thinking_box.set_margin_top(10);
        thinking_box.set_margin_bottom(10);
        thinking_box.set_margin_start(12);
        thinking_box.set_margin_end(12);

        let thinking_enable = gtk::ToggleButton::new();
        i18n::toggle(&thinking_enable, "Enable thinking");
        {
            let state = thinking_state.clone();
            thinking_enable.connect_toggled(move |t| {
                state.borrow_mut().enabled = t.is_active();
            });
        }
        thinking_box.append(&thinking_enable);

        let depth_label = gtk::Label::new(None);
        i18n::label(&depth_label, "Reasoning depth");
        depth_label.add_css_class("heading");
        depth_label.set_halign(gtk::Align::Start);
        depth_label.set_margin_top(6);
        thinking_box.append(&depth_label);
        {
            // The depth label msgids — call-site literals (the
            // `i18n::msgid` extraction marker: xgettext sees them, the
            // coverage test pins the drift), paired with `ThinkingDepth::ALL`
            // by index.
            let depth_msgs: [&'static str; 5] = [
                i18n::msgid("Unlimited"),
                i18n::msgid("MAX"),
                i18n::msgid("Deep"),
                i18n::msgid("Normal"),
                i18n::msgid("Quick"),
            ];
            let initial_depth = ThinkingDepth::ALL
                .iter()
                .position(|d| *d == ThinkingDepth::default())
                .unwrap_or(0);
            let state = thinking_state.clone();
            let pick = Rc::new(move |i: usize| {
                if let Some(depth) = ThinkingDepth::ALL.get(i) {
                    state.borrow_mut().depth = *depth;
                }
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&thinking_box, &depth_msgs, initial_depth, pick);
        }

        let style_label = gtk::Label::new(None);
        i18n::label(&style_label, "Thinking style");
        style_label.add_css_class("heading");
        style_label.set_halign(gtk::Align::Start);
        style_label.set_margin_top(6);
        thinking_box.append(&style_label);
        {
            // The preset label msgids — call-site literals (the
            // `i18n::msgid` extraction marker), paired with
            // `thinking::THINKING_PRESETS` by index (0 = "None").
            let preset_msgs: [&'static str; 14] = [
                i18n::msgid("None"),
                i18n::msgid("Think Less"),
                i18n::msgid("Think More"),
                i18n::msgid("Extended Thinking"),
                i18n::msgid("MAX Thinking"),
                i18n::msgid("Step by Step"),
                i18n::msgid("Devil's Advocate"),
                i18n::msgid("First Principles"),
                i18n::msgid("10x Hypotheses"),
                i18n::msgid("Socratic"),
                i18n::msgid("Rubber Duck"),
                i18n::msgid("Pre-Mortem"),
                i18n::msgid("Bayesian"),
                i18n::msgid("Contrarian"),
            ];
            let state = thinking_state.clone();
            let pick = Rc::new(move |i: usize| {
                state.borrow_mut().preset = i;
            }) as Rc<dyn Fn(usize)>;
            let style_scroll = gtk::ScrolledWindow::new();
            style_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            style_scroll.set_max_content_height(320);
            let style_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
            add_toggle_group(&style_box, &preset_msgs, 0, pick);
            style_scroll.set_child(Some(&style_box));
            thinking_box.append(&style_scroll);
        }

        thinking_popover.set_child(Some(&thinking_box));
        thinking_button.set_popover(Some(&thinking_popover));
        header.pack_end(&thinking_button);

        // The sampling control (AW-05): a menu button + popover with
        // the five SAMPLING_PRESETS (handoff §3.5) — `Default` writes
        // no overrides (the no-op fence extends to the sampling
        // fields); the rounds read the index at send time.
        let sampling_state = doc.sampling.clone();
        let sampling_button = gtk::MenuButton::new();
        // The MenuButton's label is set from the msgid at construction
        // (the internal label is not addressable for the live-switch
        // registry — the AW-04 measurement; the popover's own widgets
        // ARE registered).
        sampling_button.set_label(&i18n::msg("Sampling"));
        i18n::tooltip(
            &sampling_button,
            "Sampling presets — temperature and penalties for the round",
        );
        let sampling_popover = gtk::Popover::new();
        sampling_popover.set_has_arrow(true);
        let sampling_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sampling_box.set_margin_top(6);
        sampling_box.set_margin_bottom(6);
        sampling_box.set_margin_start(12);
        sampling_box.set_margin_end(12);
        {
            // The preset label msgids — call-site literals (the
            // `i18n::msgid` extraction marker), paired with
            // `sampling::SAMPLING_PRESETS` by index (0 = "Default").
            let preset_msgs: [&'static str; 5] = [
                i18n::msgid("Default"),
                i18n::msgid("Instruct General"),
                i18n::msgid("Instruct Reasoning"),
                i18n::msgid("Thinking General"),
                i18n::msgid("Thinking Precise"),
            ];
            let pick = Rc::new(move |i: usize| {
                sampling_state.set(i);
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&sampling_box, &preset_msgs, 0, pick);
        }
        sampling_popover.set_child(Some(&sampling_box));
        sampling_button.set_popover(Some(&sampling_popover));
        header.pack_end(&sampling_button);

        // The presentation control (AW-06): a menu button + popover
        // with the twelve PRESENTATION_PRESETS (handoff §3.4) — `None`
        // injects nothing; the rounds read the index at send time (the
        // assembler's position-3 slot).
        let presentation_state = doc.presentation.clone();
        let presentation_button = gtk::MenuButton::new();
        // The MenuButton's label is set from the msgid at construction
        // (the internal label is not addressable for the live-switch
        // registry — the AW-04 measurement; the popover's own widgets
        // ARE registered).
        presentation_button.set_label(&i18n::msg("Presentation"));
        i18n::tooltip(
            &presentation_button,
            "Presentation presets — how the answer is shaped",
        );
        let presentation_popover = gtk::Popover::new();
        presentation_popover.set_has_arrow(true);
        let presentation_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        presentation_box.set_margin_top(6);
        presentation_box.set_margin_bottom(6);
        presentation_box.set_margin_start(12);
        presentation_box.set_margin_end(12);
        {
            // The preset label msgids — call-site literals (the
            // `i18n::msgid` extraction marker), paired with
            // `presentation::PRESENTATION_PRESETS` by index (0 =
            // "None").
            let preset_msgs: [&'static str; 12] = [
                i18n::msgid("None"),
                i18n::msgid("ELI5"),
                i18n::msgid("Be Concise"),
                i18n::msgid("Bullet Points"),
                i18n::msgid("TL;DR First"),
                i18n::msgid("Teach Me"),
                i18n::msgid("Expert Tone"),
                i18n::msgid("Casual Chat"),
                i18n::msgid("Debate Format"),
                i18n::msgid("Analogies Only"),
                i18n::msgid("Action Items"),
                i18n::msgid("Socratic Reply"),
            ];
            let pick = Rc::new(move |i: usize| {
                presentation_state.set(i);
            }) as Rc<dyn Fn(usize)>;
            let preset_scroll = gtk::ScrolledWindow::new();
            preset_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            preset_scroll.set_max_content_height(320);
            let preset_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
            add_toggle_group(&preset_list, &preset_msgs, 0, pick);
            preset_scroll.set_child(Some(&preset_list));
            presentation_box.append(&preset_scroll);
        }
        presentation_popover.set_child(Some(&presentation_box));
        presentation_button.set_popover(Some(&presentation_popover));
        header.pack_end(&presentation_button);

        // The style control (AW-07): a menu button + popover for the
        // style layer — document type (textart), tone and taboo words.
        // The rounds read the store at send time
        // (`profiles::round_style`); the tone section drives the
        // button's compact active-target label (handoff §2A).
        let style_button = gtk::MenuButton::new();
        // The MenuButton's label is set from the msgid at construction
        // (the internal label is not addressable for the live-switch
        // registry — the AW-04 measurement; the popover's own widgets
        // ARE registered).
        style_button.set_label(&i18n::msg("Style"));
        i18n::tooltip(
            &style_button,
            "Style profiles — document type, tone and taboo words",
        );
        let style_popover = gtk::Popover::new();
        style_popover.set_has_arrow(true);
        let style_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        style_box.set_margin_top(10);
        style_box.set_margin_bottom(10);
        style_box.set_margin_start(12);
        style_box.set_margin_end(12);

        // --- The document type (textart) section ---
        let textart_label = gtk::Label::new(None);
        i18n::label(&textart_label, "Document type");
        textart_label.add_css_class("heading");
        textart_label.set_halign(gtk::Align::Start);
        style_box.append(&textart_label);
        {
            let textart_state = doc.textart.clone();
            // The rows build from the store (index 0 = "None"); the
            // seed names are msgid markers in the store (the
            // extraction fence), so the rows translate by name.
            let mut msgs: Vec<String> = vec![i18n::msgid("None").to_string()];
            msgs.extend(
                profiles::list_textart()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| p.name.clone()),
            );
            let pick = Rc::new(move |i: usize| {
                textart_state.set(i);
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&style_box, &msgs, 0, pick);
        }

        // --- The tone section (with the compact active-target label) ---
        let tone_label = gtk::Label::new(None);
        i18n::label(&tone_label, "Tone");
        tone_label.add_css_class("heading");
        tone_label.set_halign(gtk::Align::Start);
        tone_label.set_margin_top(6);
        style_box.append(&tone_label);
        {
            let tone_state = doc.tone.clone();
            let button_for_label = style_button.clone();
            let list = profiles::list_tone().unwrap_or_default();
            let mut msgs: Vec<String> = vec![i18n::msgid("None").to_string()];
            msgs.extend(list.iter().map(|p| p.name.clone()));
            let names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
            let pick = Rc::new(move |i: usize| {
                tone_state.set(i);
                // The compact active-target display (handoff §2A): the
                // button label carries the tone in 1–2 words ("Style ·
                // Concise"). The label is not registered for the live
                // switch (the MenuButton limitation) — it re-sets on
                // every pick.
                if i == 0 {
                    button_for_label.set_label(&i18n::msg("Style"));
                } else if let Some(name) = names.get(i - 1) {
                    let tone = i18n::tr(name);
                    button_for_label
                        .set_label(&i18n::t_fmt("Style · {tone}", &[("tone", tone.as_str())]));
                }
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&style_box, &msgs, 0, pick);
        }

        // --- The taboo words section (the configured list) ---
        let taboo_label = gtk::Label::new(None);
        i18n::label(&taboo_label, "Taboo words");
        taboo_label.add_css_class("heading");
        taboo_label.set_halign(gtk::Align::Start);
        taboo_label.set_margin_top(6);
        style_box.append(&taboo_label);

        let taboo_list_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        taboo_list_box.set_margin_top(4);
        style_box.append(&taboo_list_box);

        // The add form: word (required) + reason + replacement (both
        // optional — user content, displayed as configured).
        let word_entry = gtk::Entry::new();
        i18n::placeholder(&word_entry, "Word or phrase");
        let reason_entry = gtk::Entry::new();
        i18n::placeholder(&reason_entry, "Why — the implication");
        let replacement_entry = gtk::Entry::new();
        i18n::placeholder(&replacement_entry, "Replacement (optional)");
        let add_button = gtk::Button::new();
        i18n::button(&add_button, "Add");
        add_button.set_halign(gtk::Align::End);
        let taboo_status = gtk::Label::new(None);
        taboo_status.add_css_class("dim-label");
        taboo_status.set_halign(gtk::Align::Start);
        taboo_status.set_wrap(true);
        style_box.append(&word_entry);
        style_box.append(&reason_entry);
        style_box.append(&replacement_entry);
        style_box.append(&add_button);
        style_box.append(&taboo_status);

        // The entry-list rebuild: called at build and after every
        // add/remove. The closure references itself through a cell (the
        // remove handlers need it); the borrow drops before the call —
        // no re-borrow panic.
        let rebuild_cell: RebuildCell = Rc::new(RefCell::new(None));
        let rebuild = {
            let list_box = taboo_list_box.clone();
            let cell = rebuild_cell.clone();
            Rc::new(move || {
                while let Some(child) = list_box.first_child() {
                    list_box.remove(&child);
                }
                let entries = profiles::list_taboo().unwrap_or_default();
                if entries.is_empty() {
                    let empty = gtk::Label::new(None);
                    i18n::label(&empty, "No taboo words");
                    empty.add_css_class("dim-label");
                    list_box.append(&empty);
                    return;
                }
                for entry in entries {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                    let word_label = gtk::Label::new(None);
                    word_label.set_text(&entry.word);
                    word_label.set_hexpand(true);
                    word_label.set_halign(gtk::Align::Start);
                    // The tooltip carries the configured reason +
                    // replacement (user content — as-is).
                    let mut tip = entry.word.clone();
                    if let Some(reason) = &entry.reason {
                        tip.push_str(&format!(" — {reason}"));
                    }
                    if let Some(rep) = &entry.replacement {
                        tip.push_str(&format!(" (use \"{rep}\" instead)"));
                    }
                    word_label.set_tooltip_text(Some(&tip));
                    row.append(&word_label);
                    let remove_button = gtk::Button::new();
                    remove_button.set_icon_name("user-trash-symbolic");
                    i18n::tooltip(&remove_button, "Remove this taboo word");
                    let id = entry.id.clone();
                    let cell_for_remove = cell.clone();
                    remove_button.connect_clicked(move |_| {
                        let _ = profiles::remove_taboo(&id);
                        // Clone the Rc out (drop the borrow) before
                        // the rebuild call.
                        let f = cell_for_remove.borrow().clone();
                        if let Some(f) = f {
                            f();
                        }
                    });
                    row.append(&remove_button);
                    list_box.append(&row);
                }
            }) as Rc<dyn Fn()>
        };
        *rebuild_cell.borrow_mut() = Some(rebuild.clone());
        rebuild();

        add_button.connect_clicked({
            let word = word_entry.clone();
            let reason = reason_entry.clone();
            let replacement = replacement_entry.clone();
            let status = taboo_status.clone();
            let cell = rebuild_cell.clone();
            move |_| {
                let w = word.text().trim().to_string();
                if w.is_empty() {
                    return;
                }
                match profiles::add_taboo(&w, reason.text().trim(), replacement.text().trim()) {
                    Ok(_) => {
                        status.set_text("");
                        word.set_text("");
                        reason.set_text("");
                        replacement.set_text("");
                        let f = cell.borrow().clone();
                        if let Some(f) = f {
                            f();
                        }
                    }
                    Err(e) => {
                        // The honest failure: the entry did not land and
                        // the status line says why (the F04 lesson — no
                        // silent dead ends).
                        status.set_text(&e);
                    }
                }
            }
        });

        style_popover.set_child(Some(&style_box));
        style_button.set_popover(Some(&style_popover));
        header.pack_end(&style_button);

        // The transformation contract picker (AW-08): index 0 is the
        // explicit None choice; every later choice is a contract from the
        // same list, never a parallel prompt path.
        let contract_button = gtk::MenuButton::new();
        contract_button.set_label(&i18n::tr("Edit contract"));
        i18n::tooltip(
            &contract_button,
            "Transformation contract and validator rules for a targeted edit",
        );
        let contract_popover = gtk::Popover::new();
        contract_popover.set_has_arrow(true);
        let contract_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        contract_box.set_margin_top(10);
        contract_box.set_margin_bottom(10);
        contract_box.set_margin_start(12);
        contract_box.set_margin_end(12);
        let contract_label = gtk::Label::new(None);
        i18n::label(&contract_label, "Edit contract");
        contract_label.add_css_class("heading");
        contract_label.set_halign(gtk::Align::Start);
        contract_box.append(&contract_label);
        {
            let choices = contracts::contract_choices();
            let mut msgs: Vec<String> = vec![i18n::msgid("None").to_string()];
            msgs.extend(choices.iter().map(|choice| choice.name.clone()));
            let contract_state = doc.contract.clone();
            let pick = Rc::new(move |i: usize| {
                contract_state.set(i);
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&contract_box, &msgs, 0, pick);
        }
        {
            let budget_label = gtk::Label::new(None);
            i18n::label(&budget_label, "Change budget");
            i18n::tooltip(
                &budget_label,
                "UX abstraction over concrete contract rules; not a measured semantic distance",
            );
            budget_label.add_css_class("heading");
            budget_label.set_halign(gtk::Align::Start);
            contract_box.append(&budget_label);
            let msgs: Vec<String> = contracts::ChangeBudget::ALL
                .into_iter()
                .map(|budget| budget.name().to_string())
                .collect();
            let budget_state = doc.budget.clone();
            let pick = Rc::new(move |i: usize| {
                budget_state.set(i);
            }) as Rc<dyn Fn(usize)>;
            add_toggle_group(&contract_box, &msgs, 1, pick);
        }
        let compression_heading = gtk::Label::new(None);
        i18n::label(&compression_heading, "Compression");
        compression_heading.add_css_class("heading");
        compression_heading.set_halign(gtk::Align::Start);
        contract_box.append(&compression_heading);
        let compression_explanation = gtk::Label::new(None);
        i18n::label(
            &compression_explanation,
            "Remaining length percent; 100 disables compression. This is a length target, not a semantic-distance measurement.",
        );
        compression_explanation.set_wrap(true);
        compression_explanation.set_xalign(0.0);
        compression_explanation.add_css_class("dim-label");
        contract_box.append(&compression_explanation);
        let compression_scale =
            gtk::Scale::with_range(gtk::Orientation::Horizontal, 50.0, 100.0, 1.0);
        compression_scale.set_value(f64::from(doc.compression.get().unwrap_or(100)));
        compression_scale.set_digits(0);
        compression_scale.set_draw_value(true);
        compression_scale.set_hexpand(true);
        i18n::tooltip(
            &compression_scale,
            "Compression remaining percent; 100 disables compression",
        );
        {
            let compression_state = doc.compression.clone();
            compression_scale.connect_value_changed(move |scale| {
                let percent = scale.value().round() as u8;
                compression_state.set((percent < 100).then_some(percent));
            });
        }
        contract_box.append(&compression_scale);
        let compression_reset = gtk::Button::new();
        i18n::button(&compression_reset, "Use selected contract");
        compression_reset.set_halign(gtk::Align::End);
        {
            let compression_state = doc.compression.clone();
            let scale = compression_scale.clone();
            compression_reset.connect_clicked(move |_| {
                compression_state.set(None);
                scale.set_value(100.0);
            });
        }
        contract_box.append(&compression_reset);
        contract_popover.set_child(Some(&contract_box));
        contract_button.set_popover(Some(&contract_popover));
        header.pack_end(&contract_button);

        // AW-B08 reads the five session values in round_selections for edit,
        // plan, chat, variant and tournament rounds. The assistant transport
        // keeps its existing selections and is intentionally not changed.
        let rhetoric_button = build_rhetoric_ui(&doc);
        header.pack_end(&rhetoric_button);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);

        // The source page: the text surface + the search bar (UX-05: the
        // AI surfaces moved to the right panel — the document keeps its
        // full height; audit F02). The search bar STAYS below the text
        // (UX-F4 decides its home after the panel's real width is
        // measured).
        let source_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        source_page.append(&doc.notebook);
        let (prev_button, next_button, close_button) = build_search_bar(&doc);
        source_page.append(&doc.search_bar);

        doc.stack.add_named(&source_page, Some("source"));
        doc.stack.add_named(&rendered_scroll, Some("rendered"));
        doc.stack.set_visible_child_name("source");

        // The AI panel (UX-05; audit F02): a right column beside the
        // document — the instruct bar, the proposal review, the plan
        // surfaces. It collapses when AI use is not happening: the header
        // toggle flips it, and a breakpoint collapses the layout on narrow
        // windows (the sidebar becomes an overlay instead of squeezing the
        // document; the 720px default stays side-by-side — measured).
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let panel_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        panel_header.set_margin_top(6);
        panel_header.set_margin_bottom(6);
        panel_header.set_margin_start(12);
        panel_header.set_margin_end(12);
        doc.chip.add_css_class("dim-label");
        i18n::label(&doc.chip, "Whole document");
        panel_header.append(&doc.chip);
        // The question override (UX-08): the "?" affordance — the next
        // turn is a Question turn (read-only chat) whatever the
        // selection says (the scope router's override leg).
        let header_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        header_spacer.set_hexpand(true);
        panel_header.append(&header_spacer);
        panel_header.append(&doc.variant_ui.toggle);
        panel_header.append(&doc.question_toggle);
        panel_header.append(&doc.context_ui.toggle);
        panel_header.append(&doc.critique_ui.toggle);
        panel_header.append(&doc.recipe_ui.toggle);
        panel_header.append(&doc.rationale_ui.toggle);
        panel_header.append(&doc.inspector_toggle);
        panel.append(&panel_header);
        panel.append(&doc.inspector_panel);
        panel.append(&doc.context_ui.section);
        panel.append(&doc.critique_ui.section);
        panel.append(&doc.recipe_ui.section);
        panel.append(&doc.variant_ui.section);
        panel.append(&doc.rationale_ui.section);
        let intent_menu = build_instruct_bar(&doc);
        panel.append(&doc.instruct_bar);
        let (accept_button, reject_button) = build_diff_panel(&doc);
        panel.append(&doc.diff_panel);
        // The plan surfaces: the instruction bar and the checklist —
        // now panel residents (UX-05).
        build_plan_ui(&doc);
        panel.append(&doc.plan_bar);
        panel.append(&doc.plan_panel);
        // The AI thread (UX-08, DEC-0057): the conversation lives in
        // the panel — the turn list, the re-show area, Clear history.
        build_thread_ui(&doc);
        let tournament_on_change: Rc<dyn Fn()> = Rc::new({
            let doc = doc.clone();
            move || invalidate_tournament_comparison(&doc)
        });
        let tournament_on_continue: Rc<dyn Fn(String)> = Rc::new({
            let doc = doc.clone();
            move |id| choose_tournament_variant(&doc, id)
        });
        doc.tournament_ui
            .set_handlers(tournament_on_change, tournament_on_continue);
        panel.append(&doc.thread_section);
        // AW-B05 lives beside the conversation; it is hidden until its header
        // toggle is used and never writes the document while rendering.
        panel.append(&doc.tournament_ui.panel);

        // The split view: sidebar = the AI panel (right), content = the
        // document. pin-sidebar (measured): the toggle fully owns
        // show-sidebar — a collapse/uncollapse otherwise auto-hides/shows
        // the sidebar, which would fight the user's toggle across width
        // changes.
        doc.split.set_sidebar_position(gtk::PackType::End);
        doc.split.set_pin_sidebar(true);
        doc.split.set_show_sidebar(false); // collapsed at open — AI use is not happening
        doc.split.set_sidebar(Some(&panel));

        // The narrow collapse — the documented AdwBreakpoint pattern:
        // below 600px the sidebar becomes an overlay (collapsed=true)
        // instead of squeezing the document. The 720px default window
        // stays side-by-side (measured: the default_width is 720). The
        // crate exposes no declarative breakpoint setter (measured), so
        // the apply/unapply signals drive `collapsed` (v1_4 feature).
        {
            let condition = adw::BreakpointCondition::new_length(
                adw::BreakpointConditionLengthType::MaxWidth,
                600.0,
                adw::LengthUnit::Sp,
            );
            let breakpoint = adw::Breakpoint::new(condition);
            let split_collapse = doc.split.clone();
            breakpoint.connect_apply(move |_| {
                split_collapse.set_collapsed(true);
            });
            let split_expand = doc.split.clone();
            breakpoint.connect_unapply(move |_| {
                split_expand.set_collapsed(false);
            });
            doc.window.add_breakpoint(breakpoint);
        }

        // The panel toggle flips the split view's sidebar; the
        // show-sidebar notify is the single sync point (the toggle's
        // active state, the chip refresh, the pending-proposal signal).
        {
            let doc_t = doc.clone();
            doc.panel_toggle.connect_toggled(move |toggle| {
                doc_t.split.set_show_sidebar(toggle.is_active());
            });
        }
        {
            let doc_t = doc.clone();
            doc.tournament_toggle.connect_toggled(move |toggle| {
                doc_t.tournament_ui.panel.set_visible(toggle.is_active());
                if toggle.is_active() {
                    reveal_panel(&doc_t);
                    render_tournament(&doc_t);
                }
            });
        }
        {
            let doc_n = doc.clone();
            let toggle_n = doc.panel_toggle.clone();
            doc.split.connect_show_sidebar_notify(move |split| {
                toggle_n.set_active(split.shows_sidebar());
                update_panel_chip(&doc_n);
                refresh_panel_signal(&doc_n);
                // The thread follows the panel: opening it shows the
                // conversation (the lazy disk load — the re-entry after
                // a restart re-offers the thread).
                render_thread_list(&doc_n);
                render_rationale(&doc_n);
            });
        }

        // AW-11: the toggle only controls preview/confirmation. Turning it
        // off cancels every pending round, including a confirmed request
        // whose HTTP-400 fallback has not been prepared yet. Hiding the
        // panel must never leave that fallback waiting for a hidden Send.
        {
            let doc_t = doc.clone();
            doc.inspector_toggle.connect_toggled(move |button| {
                if !button.is_active() {
                    let tabs = doc_t.tabs.borrow().clone();
                    for tab in tabs {
                        if tab.pending_request.borrow().is_some() {
                            cancel_pending_request(&doc_t, &tab);
                        }
                    }
                }
                render_current_inspector(&doc_t);
            });
        }
        {
            let doc_send = doc.clone();
            doc.inspector_send.connect_clicked(move |_| {
                if let Some(tab) = current_tab(&doc_send) {
                    decide_request(&doc_send, &tab, ai::RequestDecision::Confirm);
                }
            });
            let doc_cancel = doc.clone();
            doc.inspector_cancel.connect_clicked(move |_| {
                if let Some(tab) = current_tab(&doc_cancel) {
                    decide_request(&doc_cancel, &tab, ai::RequestDecision::Cancel);
                }
            });
        }

        // The question override (UX-08): the toggle flips the next
        // turn's scope — the chip AND the placeholder say so (the scope
        // is never a guess, DEC-0057 §4.2).
        {
            let doc_q = doc.clone();
            doc.question_toggle.connect_toggled(move |toggle| {
                let question = toggle.is_active();
                // The literals ride the call site (the xgettext
                // extraction contract); the entry says what it is FOR
                // — the input never lies about its scope.
                if question {
                    i18n::placeholder(&doc_q.instruct_entry, "Ask a question\u{2026}");
                } else {
                    i18n::placeholder(&doc_q.instruct_entry, "Instruct the AI\u{2026}");
                }
                // The toggle is a live affordance: turning the override
                // ON shows the entry (the user is about to ask); OFF
                // restores the hasSelection rule. The intent menu remains
                // selection-only and is hidden while Question mode is active.
                refresh_instruct_bar_state(&doc_q, current_has_selection(&doc_q));
                if question {
                    reveal_panel(&doc_q);
                }
                update_panel_chip(&doc_q);
            });
        }

        // Recipe results use the same main-context-only rule as the other
        // editor rounds. The active run id and step id make late results
        // harmless even when the user starts another flow afterwards.
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = recipe_rx.try_recv() {
                    handle_recipe_result(&doc, msg);
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        // Drain request snapshots on the GTK main context. A snapshot for
        // a background tab is retained there, but never painted over the
        // incoming tab's inspector.
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(snapshot) = request_rx.try_recv() {
                    record_request_snapshot(&doc, snapshot);
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        doc.toast.set_child(Some(&doc.stack));
        doc.split.set_content(Some(&doc.toast));
        toolbar.set_content(Some(&doc.split));
        window.set_content(Some(&toolbar));

        // The view toggle cycles Source → Rendered → Inline → Source. The
        // button label states the NEXT view. Inline reuses the source
        // TextBuffer and only adds invisible syntax tags; Rendered remains
        // the static widget-tree preview.
        let doc_for_toggle = doc.clone();
        toggle_button.connect_clicked(move |button| {
            let next = doc_for_toggle.view_mode.get().next();
            match next {
                EditorView::Source | EditorView::Inline => {
                    doc_for_toggle.stack.set_visible_child_name("source");
                }
                EditorView::Rendered => {
                    let source = match current_text(&doc_for_toggle) {
                        Some(source) => source,
                        None => return,
                    };
                    let blocks = render::parse_markdown(&source);
                    let fresh = render::build_rendered(&blocks);
                    while let Some(old) = doc_for_toggle.rendered.first_child() {
                        doc_for_toggle.rendered.remove(&old);
                    }
                    while let Some(child) = fresh.first_child() {
                        fresh.remove(&child);
                        doc_for_toggle.rendered.append(&child);
                    }
                    doc_for_toggle.stack.set_visible_child_name("rendered");
                    eprintln!(
                        "[re-gestalt] editor: rendered view ({} blocks)",
                        blocks.len()
                    );
                }
            }
            doc_for_toggle.view_mode.set(next);
            refresh_markdown(&doc_for_toggle);
            // Keep each msgid as a literal at the i18n call: build.rs's
            // xgettext pass extracts these calls, not values returned by a
            // helper. The button always names the NEXT view.
            match next {
                EditorView::Rendered => {
                    i18n::button(button, "Rendered");
                    i18n::tooltip(button, "Switch to the rendered view");
                }
                EditorView::Inline => {
                    i18n::button(button, "Inline");
                    i18n::tooltip(button, "Switch to inline rendered editing");
                }
                EditorView::Source => {
                    i18n::button(button, "Source");
                    i18n::tooltip(button, "Switch back to the source editor");
                }
            }
        });

        // --- Instruct → propose → diff → accept/reject. The AI
        // round-trip runs on relm4's tokio runtime (relm4::spawn — the
        // bridge, measured: reqwest needs the tokio reactor, glib's
        // spawn_local has none); the RESULT crosses to the main thread
        // over an mpsc channel a glib timeout drains (glib 0.22 removed
        // MainContext::channel — measured; this is the tray's pattern,
        // the same cross-thread rule: only main-context code touches the
        // Rc widgets).
        // The stable tab target travels with the result: a proposal
        // belongs to the document it was proposed on — landing after a
        // tab switch is stale, recorded rather than spliced.
        let (tx, rx) = std::sync::mpsc::channel::<ProposeMsg>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = rx.try_recv() {
                    let ProposeMsg {
                        outcome,
                        generation,
                        start,
                        end,
                        source,
                        original_source,
                        target,
                        instruction,
                        model,
                        contract,
                    } = msg;
                    let route = route_request_result(
                        &doc.instruct_round,
                        &target,
                        generation,
                        current_tab(&doc).map(|tab| tab.id),
                    );
                    let current_round = route.complete_round;
                    let current_target = route.land_on_current_tab;
                    finish_request_round(&doc, &target, generation);
                    if current_round {
                        doc.inflight.set(false);
                        doc.propose_button.set_sensitive(true);
                        refresh_current_instruct_bar_state(&doc);
                        refresh_ai_controls(&doc);
                        if current_target {
                            doc.instruct_preview.set_visible(false);
                        }
                    }
                    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
                        if current_round && current_target {
                            set_instruct_status(
                                &doc,
                                &i18n::msg("Request cancelled before sending."),
                                false,
                            );
                        }
                        continue;
                    }
                    if !current_round || !current_target {
                        // A newer round or another visible tab owns the UI.
                        // Preserve the old result only on its source thread.
                        record_unlanded(&doc, &target, &instruction, &model, outcome, (start, end));
                        continue;
                    }
                    let Some(tab) = current_target_tab(&doc, &target) else {
                        eprintln!("[re-gestalt] editor: proposal for another tab \u{2014} dropped");
                        // UX-07: the round still happened against ITS
                        // document — the thread records it there (the
                        // proposal never reached the screen: unanswered;
                        // an error records as errored).
                        record_unlanded(&doc, &target, &instruction, &model, outcome, (start, end));
                        continue;
                    };
                    match outcome {
                        Ok(proposal) => {
                            // UX-F3: the proposal is the landing tab's
                            // own — the round landed on its tab (the
                            // check above), so the slot it replaces and
                            // the slot it fills are the SAME tab's.
                            // UX-07: a proposal replacing another one
                            // was never answered — record the old one
                            // before it goes.
                            if let Some(old) = tab.proposal.borrow_mut().take() {
                                record_pending(&doc, &old, Outcome::Unanswered);
                            }
                            let thread_key = tab_history_key(&tab);
                            let review =
                                diff_review::DiffReview::new(&source, &proposal.replacement);
                            let pending = PendingProposal {
                                id: uuid::Uuid::new_v4().to_string(),
                                contract,
                                proposal,
                                review,
                                start,
                                end,
                                original_source,
                                recipe: None,
                                instruction,
                                model,
                                thread_key,
                                scope: history::Scope::Selection,
                                // Resolve the current accepted head at Accept;
                                // a proposal alone must not create graph nodes.
                                graph_parents: Vec::new(),
                            };
                            eprintln!(
                                "[re-gestalt] editor: proposal for offsets {start}..{end} ({} hunks)",
                                pending.proposal.diff.len()
                            );
                            render_diff(&doc, &pending);
                            *tab.proposal.borrow_mut() = Some(pending);
                            doc.diff_panel.set_visible(true);
                            // UX-05: a proposal that arrived while the
                            // panel was collapsed signals on the toggle
                            // (no silent state); with the panel open the
                            // diff review is right there (no signal).
                            refresh_panel_signal(&doc);
                            set_instruct_status(&doc, "", false);
                        }
                        Err(e) => {
                            // The edit contract's explicit failure case:
                            // the model produced no usable JSON
                            // object — name it, never guess. Other
                            // errors (network, API) show verbatim.
                            let text = if e.contains(ai::INVALID_EDIT_RESPONSE) {
                                i18n::msg(
                                    "The AI returned no usable edit proposal \u{2014} try a clearer instruction.",
                                )
                            } else {
                                e.clone()
                            };
                            eprintln!("[re-gestalt] editor: propose failed: {text}");
                            set_instruct_status(&doc, &text, true);
                            // UX-07: the failed round records on the
                            // thread (Errored) — one bad round never
                            // loses the thread.
                            let mut turn = history::pending_turn(
                                history::Scope::Selection,
                                &instruction,
                                &model,
                            );
                            history::set_error(&mut turn, &e);
                            record_turn(&doc, &tab_history_key(&tab), turn);
                        }
                    }
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        // The chat round (UX-08): the same bridge — the answer crosses
        // to the main thread over an mpsc channel a glib timeout drains
        // (only main-context code touches the Rc widgets).
        let (chat_tx, chat_rx) = std::sync::mpsc::channel::<ChatMsg>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = chat_rx.try_recv() {
                    let ChatMsg {
                        outcome,
                        generation,
                        target,
                        instruction,
                        model,
                        ephemeral,
                    } = msg;
                    let route = route_request_result(
                        &doc.instruct_round,
                        &target,
                        generation,
                        current_tab(&doc).map(|tab| tab.id),
                    );
                    let current_round = route.complete_round;
                    let current_target = route.land_on_current_tab;
                    finish_request_round(&doc, &target, generation);
                    if current_round {
                        doc.inflight.set(false);
                        doc.propose_button.set_sensitive(true);
                        refresh_current_instruct_bar_state(&doc);
                        refresh_ai_controls(&doc);
                        if current_target {
                            doc.instruct_preview.set_visible(false);
                        }
                    }
                    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
                        if current_round && current_target {
                            set_instruct_status(
                                &doc,
                                &i18n::msg("Request cancelled before sending."),
                                false,
                            );
                        }
                        continue;
                    }
                    if !current_round || !current_target {
                        if !ephemeral {
                            record_unlanded_chat(&doc, &target, &instruction, &model, outcome);
                        }
                        continue;
                    }
                    let Some(tab) = current_target_tab(&doc, &target) else {
                        eprintln!(
                            "[re-gestalt] editor: answer for another tab \u{2014} the thread \
                             records it on its OWN document"
                        );
                        // UX-07's rule (UX-08 applies it): the round
                        // still happened against ITS document — the
                        // answer arrived but was never seen
                        // (Unanswered); an error records as errored.
                        if !ephemeral {
                            record_unlanded_chat(&doc, &target, &instruction, &model, outcome);
                        }
                        continue;
                    };
                    let mut turn =
                        history::pending_turn(history::Scope::Question, &instruction, &model);
                    match outcome {
                        Ok(answer) => {
                            // The answer is delivered (Unanswered —
                            // Copy is the user's act; applying never
                            // happens, DEC-0057 §7).
                            history::set_answer(&mut turn, answer);
                            if ephemeral {
                                set_instruct_status(
                                    &doc,
                                    &i18n::msg("Ephemeral /btw answer \u{2014} not saved"),
                                    false,
                                );
                                show_transient_answer(&doc, &turn, &target);
                                continue;
                            }
                            set_instruct_status(&doc, "", false);
                        }
                        Err(e) => {
                            let text = e.clone();
                            eprintln!("[re-gestalt] editor: chat failed: {text}");
                            set_instruct_status(&doc, &text, true);
                            if ephemeral {
                                continue;
                            }
                            history::set_error(&mut turn, &e);
                        }
                    }
                    // The thread records the Question turn; the detail
                    // re-shows the result (the list follows via the
                    // record).
                    let key = tab_history_key(&tab);
                    show_turn_detail(&doc, &turn, tab.id);
                    record_turn(&doc, &key, turn);
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        // AW-B03 critique uses the same inspector and single-round guard, but
        // its answer stays in the read-only critique surface rather than the
        // ordinary chat history (which has an explicit insertion action).
        let (critique_tx, critique_rx) = std::sync::mpsc::channel::<CritiqueMsg>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = critique_rx.try_recv() {
                    handle_critique_result(&doc, msg);
                }
                gtk::glib::ControlFlow::Continue
            });
        }
        {
            let doc_for_ask = doc.clone();
            let tx_for_ask = critique_tx.clone();
            doc.critique_ui.ask.connect_clicked(move |_| {
                run_critique_request(&doc_for_ask, &tx_for_ask);
            });
        }

        // AW-B01 variant rounds use the same inspector and stable tab/round
        // routing as the other editor requests. The variant book is the branch
        // history; the ordinary AI thread remains reserved for edit/chat turns.
        let (variant_tx, variant_rx) = std::sync::mpsc::channel::<VariantMsg>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = variant_rx.try_recv() {
                    let VariantMsg {
                        outcome,
                        generation,
                        target,
                        instruction,
                        model,
                        mode,
                        parent_id,
                        source_text,
                        document_text,
                    } = msg;
                    let route = route_request_result(
                        &doc.instruct_round,
                        &target,
                        generation,
                        current_tab(&doc).map(|tab| tab.id),
                    );
                    let current_round = route.complete_round;
                    let current_target = route.land_on_current_tab;
                    finish_request_round(&doc, &target, generation);
                    if current_round {
                        doc.inflight.set(false);
                        doc.propose_button.set_sensitive(true);
                        refresh_current_instruct_bar_state(&doc);
                        refresh_ai_controls(&doc);
                    }
                    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
                        if current_round && current_target {
                            set_variant_status(&doc, "Request cancelled before sending.", false);
                        }
                        continue;
                    }
                    if !current_round {
                        continue;
                    }
                    let Some(tab) = tab_by_id(&doc, target.id) else {
                        eprintln!("[re-gestalt] editor: variant result for a closed tab");
                        continue;
                    };
                    match outcome {
                        Ok(generated) => {
                            let count = generated.len();
                            let graph_round: Vec<(String, String)> = generated
                                .iter()
                                .map(|item| (item.label.clone(), item.text.clone()))
                                .collect();
                            let result = tab.variant_book.borrow_mut().add_generated(
                                parent_id,
                                &source_text,
                                mode,
                                generated,
                            );
                            match result {
                                Ok(ids) => {
                                    for (id, (label, text)) in ids.iter().copied().zip(graph_round)
                                    {
                                        record_variant_graph(
                                            &tab,
                                            id,
                                            parent_id,
                                            &label,
                                            &text,
                                            &document_text,
                                        );
                                    }
                                    tab.selected_variant.set(ids.first().copied());
                                    if current_target {
                                        render_variant_ui(&doc);
                                        set_variant_status(&doc, "Variants generated", false);
                                    }
                                    eprintln!(
                                        "[re-gestalt] editor: generated {} variant(s) for tab {}",
                                        count, target.id
                                    );
                                }
                                Err(error) => {
                                    if current_target {
                                        set_variant_status(&doc, &error, true);
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            if current_target {
                                set_variant_status(&doc, &error, true);
                            }
                            // A failed variant round is meta-history, not a
                            // document edit and never a proposal.
                            let mut turn = history::pending_turn(
                                history::Scope::Question,
                                &instruction,
                                &model,
                            );
                            history::set_error(&mut turn, &error);
                            record_turn(&doc, &tab_history_key(&tab), turn);
                        }
                    }
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        // Generate a root round from the selection (or whole document), or a
        // sub-variant round from the selected variant's current editable text.
        // Both paths use the same exact-request inspector and append nodes.
        let run_variants =
            move |doc: &Rc<EditorDoc>, tx: &std::sync::mpsc::Sender<VariantMsg>, branch: bool| {
                if editor_ai_busy(doc) {
                    return;
                }
                let Some(tab) = current_tab(doc) else {
                    return;
                };
                let mode = if doc.variant_ui.dialectical.is_active() {
                    VariantMode::Dialectical
                } else {
                    VariantMode::Distinct
                };
                let notes = doc.variant_ui.notes.text().trim().to_string();
                let document = buffer_text(&tab.buffer);
                let document_text = document.clone();
                let (parent_id, source) = if branch {
                    let Some(parent_id) = tab.selected_variant.get() else {
                        set_variant_status(doc, "Select a variant to branch.", true);
                        return;
                    };
                    let source = buffer_text(&doc.variant_ui.editor.buffer());
                    if source.trim().is_empty() {
                        set_variant_status(doc, "The selected variant is empty.", true);
                        return;
                    }
                    (Some(parent_id), source)
                } else {
                    let selection = selected_buffer_text(&tab);
                    let source = variants::source_from_selection(selection.as_deref(), &document)
                        .to_string();
                    if source.trim().is_empty() && notes.is_empty() {
                        set_variant_status(doc, "Notes or source text required.", true);
                        return;
                    }
                    (None, source)
                };
                let target = TabTarget::new(&tab);
                let config = match config_for_step(WorkflowStep::Variants) {
                    Ok(config) => config,
                    Err(error) => {
                        set_variant_status(doc, &error, true);
                        return;
                    }
                };
                let model = config.model.clone();
                let instruction = if notes.is_empty() {
                    "Generate variants".to_string()
                } else {
                    notes.clone()
                };
                let selections = round_selections(doc, tab.id);
                doc.inflight.set(true);
                doc.propose_button.set_sensitive(false);
                set_variant_status(doc, "Asking the AI\u{2026}", false);
                refresh_ai_controls(doc);
                let inspector = begin_request_round(doc, &tab);
                let generation = tab.request_generation.get();
                doc.instruct_round.set(Some(RequestRound {
                    tab_id: tab.id,
                    generation,
                }));
                let tx = tx.clone();
                relm4::spawn(async move {
                    let outcome = ai::generate_variants_with_inspector(
                        &config,
                        &selections,
                        &source,
                        &notes,
                        mode,
                        inspector,
                    )
                    .await;
                    let _ = tx.send(VariantMsg {
                        outcome,
                        generation,
                        target,
                        instruction,
                        model,
                        mode,
                        parent_id,
                        source_text: source,
                        document_text,
                    });
                });
            };
        {
            let doc_for_generate = doc.clone();
            let tx_for_generate = variant_tx.clone();
            doc.variant_ui.generate.connect_clicked(move |_| {
                run_variants(&doc_for_generate, &tx_for_generate, false);
            });
        }
        {
            let doc_for_branch = doc.clone();
            let tx_for_branch = variant_tx.clone();
            doc.variant_ui.branch.connect_clicked(move |_| {
                run_variants(&doc_for_branch, &tx_for_branch, true);
            });
        }

        // AW-B05 uses the same cross-thread bridge as the other editor AI
        // flows. Only the main context touches the Rc widgets and session.
        let (tournament_tx, tournament_rx) = std::sync::mpsc::channel::<TournamentMsg>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = tournament_rx.try_recv() {
                    handle_tournament_result(&doc, msg);
                }
                gtk::glib::ControlFlow::Continue
            });
        }
        {
            let doc = doc.clone();
            let tx = tournament_tx.clone();
            let generate = doc.tournament_ui.generate.clone();
            generate.connect_clicked(move |_| {
                start_tournament_generation(&doc, &tx);
            });
        }
        {
            let doc = doc.clone();
            let compare = doc.tournament_ui.compare.clone();
            compare.connect_clicked(move |_| {
                let session = doc.tournament_state.borrow().clone();
                let Some(mut session) = session else {
                    return;
                };
                let weights = match doc.tournament_ui.weights() {
                    Ok(weights) => weights,
                    Err(error) => {
                        doc.tournament_ui.set_error(&error);
                        return;
                    }
                };
                let scores = match doc.tournament_ui.read_scores(&session.tournament) {
                    Ok(scores) => scores,
                    Err(error) => {
                        doc.tournament_ui.set_error(&error);
                        return;
                    }
                };
                if let Err(error) = session.tournament.compare(weights, &scores) {
                    doc.tournament_ui.set_error(&error);
                    return;
                }
                session.scores = scores;
                *doc.tournament_state.borrow_mut() = Some(session);
                render_tournament(&doc);
                let round = doc
                    .tournament_state
                    .borrow()
                    .as_ref()
                    .map(|session| session.tournament.current_round_number())
                    .unwrap_or(0);
                if round == 1 {
                    doc.tournament_ui
                        .set_status("Ranked — recombine the best two for round two", false);
                } else {
                    doc.tournament_ui
                        .set_status("Ranked — explicitly choose which variant continues", false);
                }
            });
        }
        {
            let doc = doc.clone();
            let tx = tournament_tx.clone();
            let recombine = doc.tournament_ui.recombine.clone();
            recombine.connect_clicked(move |_| {
                start_tournament_recombination(&doc, &tx);
            });
        }

        // The live deltas ride their OWN channel into the preview
        // label (the same tray bridge). One channel per flow for the
        // window's lifetime — the label is CLEARED at each round start,
        // so rounds never mix.
        let (idelta_tx, idelta_rx) = std::sync::mpsc::channel::<String>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                // Follow the tail unless the user scrolled up (their
                // position is respected — the plan's edge case). The
                // decision is made ONCE per tick (before appending), so a
                // burst of chunks does not fight a stale adjustment.
                let follow = doc.instruct_preview.is_at_bottom();
                let mut appended = false;
                while let Ok(chunk) = idelta_rx.try_recv() {
                    doc.instruct_preview.append_text(&chunk);
                    doc.instruct_preview.set_visible(true);
                    appended = true;
                }
                if appended && follow {
                    doc.instruct_preview.follow_tail();
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        let idelta_for_propose = idelta_tx.clone();
        let doc_for_propose = doc.clone();
        let tx_for_propose = tx.clone();
        let chat_tx_for_propose = chat_tx.clone();
        // The scope router (DEC-0057 §4.2): ONE entry, TWO contracts —
        // the question override routes the round to the chat call
        // (Question); otherwise the selection routes it to the edit
        // contract (Selection) and no selection is the no-selection
        // status (the gate's honesty, UX-02).
        let propose = move |doc: &Rc<EditorDoc>,
                            tx: &std::sync::mpsc::Sender<ProposeMsg>,
                            chat_tx: &std::sync::mpsc::Sender<ChatMsg>,
                            contract_override: Option<usize>| {
            if editor_ai_busy(doc) {
                return; // one round at a time across all editor AI flows
            }
            let instruction = doc.instruct_entry.text().trim().to_string();
            if instruction.is_empty() {
                return;
            }
            // Buffer iter offsets are CHARACTER offsets (gtk semantics —
            // measured 2026-12-16), so the content windows below are cut
            // in the char domain too.
            let tab = match current_tab(doc) {
                Some(tab) => tab,
                None => return,
            };
            let target = TabTarget::new(&tab);
            // The selection gate (UX-02): a collapsed selection or none
            // is the no-selection case — the status line says so instead
            // of the round dying silently (the audit's F04 dead end).
            let sel_offsets = tab
                .buffer
                .selection_bounds()
                .map(|(s, e)| (s.offset(), e.offset()));
            let chars: Vec<char> = buffer_text(&tab.buffer).chars().collect();
            let content: String = chars.iter().collect();
            let tags = context_tags_from_buffer(&tab.buffer);
            let ephemeral_question = crate::side_channel::parse_btw(&instruction, &content);
            let ephemeral = ephemeral_question.is_some();

            if doc.question_toggle.is_active() || ephemeral {
                // --- The Question round (UX-08): the chat call — free
                // text, never JSON, never applied to the document
                // (DEC-0057 §7). The context: the selection (the
                // question is ABOUT it) or the whole document; the
                // thread history rides along (the multi-turn value).
                let (context, freeze) = match instruct_gate(sel_offsets) {
                    Some((s, e)) if e <= chars.len() => {
                        match tags.project_selection(&content, crate::context::TextSpan::new(s, e))
                        {
                            Ok(projected) => {
                                let (before, after) = context_around(
                                    &projected.document,
                                    projected.start,
                                    projected.end,
                                );
                                (
                                    chat_context(Some((&projected.selection, &before, &after)), ""),
                                    projected.freeze,
                                )
                            }
                            Err(error) => {
                                set_instruct_status(doc, &error, true);
                                return;
                            }
                        }
                    }
                    _ => match tags.project(&content) {
                        Ok(projected) => (chat_context(None, &projected.text), projected.freeze),
                        Err(error) => {
                            set_instruct_status(doc, &error, true);
                            return;
                        }
                    },
                };
                let ephemeral_question = ephemeral_question.map(|mut question| {
                    question.context = context.clone();
                    question
                });
                doc.inflight.set(true);
                doc.propose_button.set_sensitive(false);
                refresh_instruct_bar_state(doc, current_has_selection(doc));
                refresh_ai_controls(doc);
                set_instruct_status(doc, "Asking the AI\u{2026}", false);
                doc.instruct_preview.clear();
                doc.instruct_preview.set_visible(false);
                // Resolve the question step immediately before transport.
                // A damaged routing file fails the round honestly instead of
                // silently sending to the global default model.
                let config = match config_for_step(WorkflowStep::Question) {
                    Ok(config) => config,
                    Err(error) => {
                        doc.inflight.set(false);
                        doc.propose_button.set_sensitive(true);
                        refresh_ai_controls(doc);
                        set_instruct_status(doc, &error, true);
                        return;
                    }
                };
                let model = config.model.clone();
                // Ordinary questions use the persistent thread. A /btw
                // question deliberately uses an empty history and never
                // reads or writes that thread unless the user later opts in.
                let (round_instruction, history_lines) = if let Some(question) = ephemeral_question
                {
                    (question.question, Vec::new())
                } else {
                    let key = tab_history_key(&tab);
                    let history_lines = {
                        let dir = history::history_dir();
                        let mut threads = doc.threads.borrow_mut();
                        let thread = threads.entry(key.clone()).or_insert_with(|| {
                            dir.as_ref()
                                .and_then(|d| history::read_history(d, &key))
                                .unwrap_or_default()
                        });
                        history::history_context(&thread.turns)
                    };
                    (instruction.clone(), history_lines)
                };
                let chat_tx = chat_tx.clone();
                // Stream the answer live into the preview (the UX-04
                // idiom — the same pump as the edit round).
                let delta_tx = idelta_for_propose.clone();
                // The thinking controls (AW-04): the round reads the
                // state at send time (owned — no borrow across await).
                let mut selections = round_selections(doc, tab.id);
                selections.freeze = freeze;
                let inspector = begin_request_round(doc, &tab);
                let generation = tab.request_generation.get();
                doc.instruct_round.set(Some(RequestRound {
                    tab_id: tab.id,
                    generation,
                }));
                relm4::spawn(async move {
                    let outcome = ai::send_chat_with_inspector(
                        &config,
                        &selections,
                        &history_lines,
                        &context,
                        &round_instruction,
                        Some(delta_tx),
                        inspector,
                    )
                    .await;
                    let _ = chat_tx.send(ChatMsg {
                        outcome,
                        generation,
                        target,
                        instruction: round_instruction,
                        model,
                        ephemeral,
                    });
                });
                return;
            }

            let (sel_start, sel_end) = match instruct_gate(sel_offsets) {
                Some((s, e)) => (s, e),
                None => {
                    set_instruct_status(
                        doc,
                        "Select text first \u{2014} or use Plan mode for the whole document",
                        true,
                    );
                    return;
                }
            };
            if sel_end > chars.len() {
                return; // the buffer moved under us — drop, never guess
            }
            let projected = match tags
                .project_selection(&content, crate::context::TextSpan::new(sel_start, sel_end))
            {
                Ok(projected) => projected,
                Err(error) => {
                    set_instruct_status(doc, &error, true);
                    return;
                }
            };
            let selection = projected.selection.clone();
            let original_source = chars[sel_start..sel_end].iter().collect::<String>();
            let (before, after) =
                context_around(&projected.document, projected.start, projected.end);
            let budget = contracts::change_budget_at(doc.budget.get());
            let contract_index = contract_override.unwrap_or(doc.contract.get());
            let selected_contract = match edit_contract_for_round(
                contract_index,
                budget,
                doc.compression.get(),
                contract_override.is_some(),
            ) {
                Ok(contract) => contract,
                Err(error) => {
                    set_instruct_status(doc, &error, true);
                    return;
                }
            };
            doc.inflight.set(true);
            doc.propose_button.set_sensitive(false);
            refresh_instruct_bar_state(doc, current_has_selection(doc));
            refresh_ai_controls(doc);
            set_instruct_status(doc, "Asking the AI\u{2026}", false);
            doc.instruct_preview.clear();
            doc.instruct_preview.set_visible(false);
            let config = match config_for_step(WorkflowStep::Transform) {
                Ok(config) => config,
                Err(error) => {
                    doc.inflight.set(false);
                    doc.propose_button.set_sensitive(true);
                    refresh_ai_controls(doc);
                    set_instruct_status(doc, &error, true);
                    return;
                }
            };
            let model = config.model.clone();
            let tx = tx.clone();
            // Stream the suggestion live into the preview.
            let delta_tx = idelta_for_propose.clone();
            // The thinking controls (AW-04): the round reads the state
            // at send time (owned — no borrow across await). The edit
            // contract belongs to this targeted edit round only; plan and
            // question rounds do not silently inherit an unvalidated one.
            let request_contract = selected_contract.clone();
            let mut selections = round_selections(doc, tab.id);
            selections.freeze = projected.freeze;
            selections.contract = selected_contract;
            let inspector = begin_request_round(doc, &tab);
            let generation = tab.request_generation.get();
            doc.instruct_round.set(Some(RequestRound {
                tab_id: tab.id,
                generation,
            }));
            relm4::spawn(async move {
                let outcome = ai::propose_edit_stream_with_inspector(
                    &config,
                    &selections,
                    ai::EditRound::new(&selection, &before, &after, &instruction),
                    Some(delta_tx),
                    inspector,
                )
                .await;
                let _ = tx.send(ProposeMsg {
                    outcome,
                    generation,
                    start: sel_start,
                    end: sel_end,
                    source: selection,
                    original_source,
                    target,
                    instruction,
                    model,
                    contract: request_contract,
                });
            });
        };
        // A local intent action is an explicit edit request with a one-off
        // contract override. It never changes the manual picker's state, and
        // both it and the entry's Propose button use the very same proposer.
        // No second AI request path or automatic document write is introduced.
        let IntentMenu {
            popover: intent_popover,
            actions: intent_actions,
        } = intent_menu;
        for (choice_index, name, action) in intent_actions {
            let doc_for_intent = doc.clone();
            let popover_for_intent = intent_popover.clone();
            let propose_for_intent = propose.clone();
            let tx_for_intent = tx.clone();
            let chat_tx_for_intent = chat_tx.clone();
            action.connect_clicked(move |_| {
                if doc_for_intent.inflight.get()
                    || doc_for_intent.question_toggle.is_active()
                    || !current_has_selection(&doc_for_intent)
                {
                    return;
                }
                doc_for_intent.instruct_entry.set_text(&i18n::tr(&name));
                popover_for_intent.popdown();
                propose_for_intent(
                    &doc_for_intent,
                    &tx_for_intent,
                    &chat_tx_for_intent,
                    Some(choice_index),
                );
            });
        }
        let propose_for_button = propose.clone();
        doc.propose_button.connect_clicked(move |_| {
            propose_for_button(
                &doc_for_propose,
                &tx_for_propose,
                &chat_tx_for_propose,
                None,
            );
        });
        let doc_for_enter = doc.clone();
        let tx_for_enter = tx.clone();
        let chat_tx_for_enter = chat_tx.clone();
        let propose_for_keys = propose.clone();
        let chat_tx_for_keys = chat_tx.clone();
        let propose_for_enter = propose;
        doc.instruct_entry.connect_activate(move |_| {
            // Enter in the instruction entry = the same propose (the
            // form submit — the scope router decides the contract).
            propose_for_enter(&doc_for_enter, &tx_for_enter, &chat_tx_for_enter, None);
        });

        // Granular approval is separate from the whole-proposal actions. No
        // per-change button writes the buffer; Apply approved is the explicit
        // write for the accepted subset.
        let doc_for_apply_approved = doc.clone();
        doc.diff_apply_approved.connect_clicked(move |_| {
            apply_approved_proposal(&doc_for_apply_approved);
        });

        // Accept: splice EXACTLY the captured range (a later selection
        // never redirects it), then caret after the replacement. Reject:
        // change nothing.
        let doc_for_accept = doc.clone();
        accept_button.connect_clicked(move |_| accept_proposal(&doc_for_accept));
        let doc_for_reject = doc.clone();
        reject_button.connect_clicked(move |_| {
            // The user's explicit decision (UX-07): Rejected — the
            // thread names it, the next round course-corrects. UX-F3:
            // the reject acts on the CURRENT tab's proposal (the panel
            // shows that tab's).
            if let Some(tab) = current_tab(&doc_for_reject) {
                drop_proposal(&doc_for_reject, &tab, Outcome::Rejected);
            }
        });

        // Undo/Redo: the header pair and the accelerators below
        // drive the CURRENT tab's snapshot stack.
        let doc_for_undo = doc.clone();
        undo_button.connect_clicked(move |_| undo_tab(&doc_for_undo));
        let doc_for_redo = doc.clone();
        redo_button.connect_clicked(move |_| redo_tab(&doc_for_redo));

        // The has-selection reveal (the hasSelection bar) is wired
        // per TAB now (add_tab) — only the current tab's selection
        // shows the shared bar.

        // --- Plan mode. The checklist: per-edit status chip,
        // per-edit diff, accept/reject, apply-all-unique. Every apply
        // goes THROUGH the resolver against the CURRENT text (never a
        // stored range) and re-resolves the remaining anchors — a stale
        // anchor surfaces as unclear instead of corrupting the text
        // ("stale anchors stay unclear").
        let (plan_tx, plan_rx) = std::sync::mpsc::channel::<PlanMsg>();
        // The plan round streams into the plan bar's preview.
        let (pdelta_tx, pdelta_rx) = std::sync::mpsc::channel::<String>();
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                // Follow the tail unless the user scrolled up (the same
                // respect-the-position rule as the instruct preview).
                let follow = doc.plan_preview.is_at_bottom();
                let mut appended = false;
                while let Ok(chunk) = pdelta_rx.try_recv() {
                    doc.plan_preview.append_text(&chunk);
                    doc.plan_preview.set_visible(true);
                    appended = true;
                }
                if appended && follow {
                    doc.plan_preview.follow_tail();
                }
                gtk::glib::ControlFlow::Continue
            });
        }
        {
            let doc = doc.clone();
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                while let Ok(msg) = plan_rx.try_recv() {
                    let PlanMsg {
                        outcome,
                        generation,
                        target,
                        instruction,
                        model,
                    } = msg;
                    let route = route_request_result(
                        &doc.plan_round,
                        &target,
                        generation,
                        current_tab(&doc).map(|tab| tab.id),
                    );
                    let current_round = route.complete_round;
                    let current_target = route.land_on_current_tab;
                    finish_request_round(&doc, &target, generation);
                    if current_round {
                        doc.plan_busy.set(false);
                        refresh_ai_controls(&doc);
                        if current_target {
                            doc.plan_preview.set_visible(false);
                        }
                    }
                    if matches!(&outcome, Err(error) if error == ai::REQUEST_CANCELLED) {
                        if current_round && current_target {
                            set_plan_status(
                                &doc,
                                &i18n::msg("Request cancelled before sending."),
                                false,
                            );
                        }
                        continue;
                    }
                    if !current_round || !current_target {
                        record_unlanded_plan(&doc, &target, &instruction, &model, outcome);
                        continue;
                    }
                    let Some(tab) = current_target_tab(&doc, &target) else {
                        eprintln!("[re-gestalt] editor: plan for another tab \u{2014} dropped");
                        // UX-07: the round still happened against ITS
                        // document — record it there (the plan never
                        // reached the screen: unanswered; an error
                        // records as errored).
                        record_unlanded_plan(&doc, &target, &instruction, &model, outcome);
                        continue;
                    };
                    match outcome {
                        Ok(edits) => {
                            eprintln!(
                                "[re-gestalt] editor: plan resolved ({} edits, {} unique)",
                                edits.len(),
                                edits.iter().filter(|e| e.status == "unique").count()
                            );
                            // UX-07: the plan round records on the
                            // thread — delivered = Unanswered; applying
                            // its edits accepts it (record_plan_applied).
                            let key = tab_history_key(&tab);
                            let mut turn = history::pending_turn(
                                history::Scope::Document,
                                &instruction,
                                &model,
                            );
                            history::set_plan(&mut turn, edits.clone());
                            record_turn(&doc, &key, turn);
                            *doc.plan_edits.borrow_mut() = edits;
                            render_plan(&doc);
                        }
                        Err(e) => {
                            let text = if e.contains(ai::INVALID_EDIT_RESPONSE) {
                                i18n::msg(
                                    "The AI returned no usable edit proposal \u{2014} try a clearer instruction.",
                                )
                            } else {
                                e.clone()
                            };
                            eprintln!("[re-gestalt] editor: plan failed: {text}");
                            set_plan_status(&doc, &text, true);
                            render_plan(&doc);
                            // UX-07: the failed round records on the
                            // thread (Errored) — one bad round never
                            // loses the thread.
                            let mut turn = history::pending_turn(
                                history::Scope::Document,
                                &instruction,
                                &model,
                            );
                            history::set_error(&mut turn, &e);
                            record_turn(&doc, &tab_history_key(&tab), turn);
                        }
                    }
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        let doc_for_plan_toggle = doc.clone();
        let plan_button = plan_toggle.clone();
        plan_button.connect_toggled(move |button| {
            let on = button.is_active();
            doc_for_plan_toggle.plan_mode.set(on);
            if !on {
                // Off clears the checklist (the togglePlan contract).
                doc_for_plan_toggle.plan_edits.borrow_mut().clear();
                doc_for_plan_toggle.plan_input.set_text("");
            }
            render_plan(&doc_for_plan_toggle);
            // UX-05: plan mode is a flow — the panel reveals so the
            // plan surfaces are reachable (idempotent when already open).
            if on {
                reveal_panel(&doc_for_plan_toggle);
            }
        });

        let pdelta_for_run = pdelta_tx.clone();
        let run_plan = move |doc: &Rc<EditorDoc>, tx: &std::sync::mpsc::Sender<PlanMsg>| {
            if editor_ai_busy(doc) {
                return; // one round at a time across all editor AI flows
            }
            let instruction = doc.plan_input.text().trim().to_string();
            if instruction.is_empty() {
                return;
            }
            let tab = match current_tab(doc) {
                Some(tab) => tab,
                None => return,
            };
            let target = TabTarget::new(&tab);
            let document = buffer_text(&tab.buffer);
            let projected = match context_tags_from_buffer(&tab.buffer).project(&document) {
                Ok(projected) => projected,
                Err(error) => {
                    set_plan_status(doc, &error, true);
                    return;
                }
            };
            doc.plan_busy.set(true);
            doc.plan_run.set_sensitive(false);
            refresh_ai_controls(doc);
            set_plan_status(doc, "Asking the AI\u{2026}", false);
            doc.plan_preview.clear();
            doc.plan_preview.set_visible(false);
            // Resolve the plan step immediately before transport. Failure
            // restores the busy controls and never falls back silently.
            let config = match config_for_step(WorkflowStep::Plan) {
                Ok(config) => config,
                Err(error) => {
                    doc.plan_busy.set(false);
                    doc.plan_run.set_sensitive(true);
                    refresh_ai_controls(doc);
                    set_plan_status(doc, &error, true);
                    return;
                }
            };
            let model = config.model.clone();
            let tx = tx.clone();
            // Stream the plan live into the preview.
            let delta_tx = pdelta_for_run.clone();
            // The thinking controls (AW-04): the round reads the state
            // at send time (owned — no borrow across await).
            let mut selections = round_selections(doc, tab.id);
            selections.freeze = projected.freeze.clone();
            let inspector = begin_request_round(doc, &tab);
            let generation = tab.request_generation.get();
            doc.plan_round.set(Some(RequestRound {
                tab_id: tab.id,
                generation,
            }));
            relm4::spawn(async move {
                let outcome = ai::propose_plan_stream_with_inspector_and_projection(
                    &config,
                    &selections,
                    &projected,
                    &document,
                    &instruction,
                    Some(delta_tx),
                    inspector,
                )
                .await;
                let _ = tx.send(PlanMsg {
                    outcome,
                    generation,
                    target,
                    instruction,
                    model,
                });
            });
            render_plan(doc); // re-paint the busy sensitivity
        };
        let run_for_button = run_plan.clone();
        let doc_for_plan_run = doc.clone();
        let plan_tx_for_run = plan_tx.clone();
        doc.plan_run.connect_clicked(move |_| {
            run_for_button(&doc_for_plan_run, &plan_tx_for_run);
        });
        let doc_for_plan_enter = doc.clone();
        let plan_tx_for_enter = plan_tx;
        let run_for_enter = run_plan;
        doc.plan_input.connect_activate(move |_| {
            // Enter in the plan instruction = Create plan (the
            // form submit).
            run_for_enter(&doc_for_plan_enter, &plan_tx_for_enter);
        });

        let doc_for_apply_all = doc.clone();
        doc.plan_apply_all
            .connect_clicked(move |_| apply_all_unique(&doc_for_apply_all));

        // --- Search & replace wiring. The query/case live in the state;
        // every change re-runs the search over the CURRENT buffer (the
        // document stays small — an editor card, not a file viewer). ---
        let doc_for_query = doc.clone();
        doc.search_entry.connect_changed(move |_| {
            let doc = &doc_for_query;
            doc.search_state.borrow_mut().query = doc.search_entry.text().to_string();
            refresh_search(doc, false, false);
        });
        let doc_for_case = doc.clone();
        doc.case_toggle.connect_toggled(move |toggle| {
            let doc = &doc_for_case;
            doc.search_state.borrow_mut().case_sensitive = toggle.is_active();
            refresh_search(doc, false, false);
        });
        let doc_for_search_enter = doc.clone();
        doc.search_entry
            .connect_activate(move |_| move_current_match(&doc_for_search_enter, true));
        let doc_for_replace_enter = doc.clone();
        doc.replace_entry
            .connect_activate(move |_| replace_current(&doc_for_replace_enter));
        let doc_for_prev_btn = doc.clone();
        prev_button.connect_clicked(move |_| move_current_match(&doc_for_prev_btn, false));
        let doc_for_next_btn = doc.clone();
        next_button.connect_clicked(move |_| move_current_match(&doc_for_next_btn, true));
        let doc_for_close_btn = doc.clone();
        close_button.connect_clicked(move |_| close_search(&doc_for_close_btn));
        let doc_for_replace_btn = doc.clone();
        doc.replace_button
            .connect_clicked(move |_| replace_current(&doc_for_replace_btn));
        let doc_for_replace_all_btn = doc.clone();
        doc.replace_all_button
            .connect_clicked(move |_| replace_all_occurrences(&doc_for_replace_all_btn));

        // Tab switching: the window-level AI surfaces belong to
        // the document they were resolved against — switching drops them
        // (the same staleness rule as any edit), and the title follows the
        // incoming tab. (Inside switch-page `current_page()` is STILL the
        // old page — measured; resolve the incoming PAGE by identity because
        // removal can temporarily desynchronize the index and tabs vector.)
        // UX-F3 exception: the pending proposal SURVIVES the switch —
        // it is the tab's own object; the incoming tab's proposal
        // re-shows (read from that resolved page, never through current_tab).
        let doc_for_switch = doc.clone();
        doc.notebook.connect_switch_page(move |_nb, page, _num| {
            let doc = &doc_for_switch;
            if !doc.plan_edits.borrow().is_empty() {
                doc.plan_edits.borrow_mut().clear();
                render_plan(doc);
            }
            if doc.tournament_state.borrow().is_some() || doc.tournament_busy.get() {
                clear_tournament(doc);
                doc.tournament_toggle.set_active(false);
            }
            set_instruct_status(doc, "", false);
            clear_shared_instruction_inputs(doc);
            let incoming_tab = tab_for_page(doc, page);
            doc.tone_preview_state
                .borrow_mut()
                .invalidate_detected_for_tab_switch(incoming_tab.as_ref().map(|tab| tab.id));
            render_tone_preview(doc);
            reset_styleguide_for_tab_switch(doc, incoming_tab.as_ref().map(|tab| tab.id));
            set_context_status(doc, "", false);
            set_critique_status(doc, "", false);
            render_critique_for_tab(doc, incoming_tab.as_deref());
            let incoming_has_selection = incoming_tab.as_ref().is_some_and(|tab| {
                tab.buffer
                    .selection_bounds()
                    .is_some_and(|(start, end)| end.offset() > start.offset())
            });
            refresh_instruct_bar_state(doc, incoming_has_selection);
            // The re-show area belonged to the outgoing document's
            // thread (UX-F1: the Insert act must never ride a stale
            // detail into another document — the same staleness rule
            // as the search surface; the list repaints below).
            clear_turn_detail(doc);
            // The search state belonged to the outgoing document (the
            // same staleness rule as the proposal/plan surfaces).
            close_search(doc);
            if let Some(tab) = incoming_tab.clone() {
                apply_editor_title(doc, tab.path.borrow().as_deref(), tab.dirty.get());
            }
            // Undo/Redo are PER TAB — the incoming tab's stacks
            // drive the buttons, resolved by page identity above.
            refresh_undo_ui_for_tab(doc, incoming_tab.as_deref());
            // The chip follows the incoming tab's selection state
            // (UX-05): what the next turn acts on is the NEW tab's.
            update_panel_chip_for_tab(doc, incoming_tab.as_deref());
            // UX-F3: the incoming tab's proposal re-shows (diff + the
            // Accept/Reject pair), or the panel hides — the outgoing
            // tab's proposal rides its tab, never dropped by the
            // switch. The signal reads the INCOMING tab's state (the
            // measured switch-page rule: current_page() is the OLD
            // page inside this handler).
            let incoming_proposal = incoming_tab
                .as_ref()
                .and_then(|tab| tab.proposal.borrow().clone());
            let incoming_has_proposal = incoming_proposal.is_some();
            match incoming_proposal {
                Some(pending) => {
                    render_diff(doc, &pending);
                    doc.diff_panel.set_visible(true);
                }
                None => doc.diff_panel.set_visible(false),
            }
            set_panel_signal(
                &doc.panel_toggle,
                proposal_waits(!doc.split.shows_sidebar(), incoming_has_proposal),
            );
            // The thread follows the tab (UX-08): the incoming
            // document's conversation (the lazy disk load — a switch
            // never loses the thread). Use the resolved page, not the
            // outgoing current_page() inside this signal.
            render_thread_list_for_tab(doc, incoming_tab.as_deref());
            // AW-11 follows the same incoming-page identity rule: the
            // inspector shows this tab's current prepared request, if any.
            render_inspector_for_tab(doc, incoming_tab.as_deref());
            // AW-B01 branch books and the editable variant view follow the
            // incoming document, never the outgoing tab's selection. Inside
            // switch-page `current_page()` still names the outgoing page.
            render_variant_ui_for_tab(doc, incoming_tab.as_deref());
            render_rationale_for_tab(doc, incoming_tab.as_deref());
        });

        // The first tab: the window always shows at least one document
        // (a blank Untitled carries the placeholder hint; close_tab_now
        // keeps that invariant when the last tab goes).
        add_tab(&doc, None, "");

        // --- The actions. Open routes through the decision table
        // (open_target) via land_opened — the single landing path the
        // recent list and drag & drop share (NR-42).
        let doc_for_open = doc.clone();
        open_button.connect_clicked(move |_| {
            let doc_for_result = doc_for_open.clone();
            let chooser_parent = doc_for_result.window.clone();
            editor::present_open_chooser(&chooser_parent, move |outcome| match outcome {
                Ok(Some(file)) => land_opened(&doc_for_result, file),
                Ok(None) => {}
                Err(e) => present_error(&doc_for_result.window, "Could not open", &e),
            });
        });

        // --- Drag & drop (NR-42): the window accepts file drops.
        // The target type is GDK's file list — GTK deserializes
        // text/uri-list with glib's canonical parser, so EVERY
        // dropped file arrives (a G_TYPE_FILE target would silently
        // keep only the first) and a non-file drag never even enters
        // (the enter stage filters on the target type). COPY only: a
        // drop never claims the source's file. Each path routes
        // through open_path — the same guards as every other open; a
        // refusal is the honest alert.
        let drop_target = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        let doc_for_drop = doc.clone();
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Ok(file_list) = value.get::<gtk::gdk::FileList>() else {
                return false;
            };
            let files = file_list.files();
            // The emitted drop probe (NR-42 verification): acceptance
            // is logged like every other editor action.
            eprintln!(
                "[re-gestalt] editor: drop accepted ({} file(s))",
                files.len()
            );
            for file in files {
                match file.path() {
                    Some(path) => open_path(&doc_for_drop, &path.to_string_lossy()),
                    None => present_error(
                        &doc_for_drop.window,
                        "Could not open",
                        "the dropped item is not a local file",
                    ),
                }
            }
            true
        });
        doc.window.add_controller(drop_target);

        let doc_for_save = doc.clone();
        save_button.connect_clicked(move |_| save_document(&doc_for_save));
        let doc_for_save_as = doc.clone();
        save_as_button.connect_clicked(move |_| {
            if let Some(content) = current_text(&doc_for_save_as) {
                present_save_as(&doc_for_save_as, content);
            }
        });

        // Close = hide (never destroy — the same document is waiting on
        // the next tray "Editor"). Dirty first asks (the discard guard);
        // the header button routes through the same guarded close.
        let doc_for_close = doc.clone();
        window.connect_close_request(move |win| {
            let doc = doc_for_close.clone();
            let win = win.clone();
            let dirty = any_dirty(&doc);
            confirm_discard(&doc.window, dirty, move || {
                eprintln!("[re-gestalt] editor: window hidden");
                win.hide();
            });
            // Stop either way: the default destroy never runs — the guard
            // (or its cancel) decides.
            Propagation::Stop
        });
        let win_for_button = window.clone();
        close_button.connect_clicked(move |_| win_for_button.close());

        // Ctrl+S (the editor accelerator; Ctrl+Shift+S = save-as —
        // the same pair everywhere). The keyvals resolve once (gdk4 0.11:
        // the key constants module is private).
        let key_s = gtk::gdk::Key::from_name("s");
        let key_upper_s = gtk::gdk::Key::from_name("S");
        let key_z = gtk::gdk::Key::from_name("z");
        let key_upper_z = gtk::gdk::Key::from_name("Z");
        let key_y = gtk::gdk::Key::from_name("y");
        let key_upper_y = gtk::gdk::Key::from_name("Y");
        let key_t = gtk::gdk::Key::from_name("t");
        let key_upper_t = gtk::gdk::Key::from_name("T");
        let key_w = gtk::gdk::Key::from_name("w");
        let key_upper_w = gtk::gdk::Key::from_name("W");
        let key_i = gtk::gdk::Key::from_name("i");
        let key_upper_i = gtk::gdk::Key::from_name("I");
        let key_a = gtk::gdk::Key::from_name("a");
        let key_upper_a = gtk::gdk::Key::from_name("A");
        let key_f = gtk::gdk::Key::from_name("f");
        let key_upper_f = gtk::gdk::Key::from_name("F");
        let key_h = gtk::gdk::Key::from_name("h");
        let key_upper_h = gtk::gdk::Key::from_name("H");
        let key_f3 = gtk::gdk::Key::from_name("F3");
        let tx_for_keys = tx.clone();
        let doc_for_keys = doc.clone();
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed(move |_ctrl, key, _code, state| {
            let control = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let is_s = key_s.is_some_and(|k| k == key) || key_upper_s.is_some_and(|k| k == key);
            if control && is_s {
                if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                    if let Some(content) = current_text(&doc_for_keys) {
                        present_save_as(&doc_for_keys, content);
                    }
                } else {
                    save_document(&doc_for_keys);
                }
                Propagation::Stop
            } else if control
                && state.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                && (key_a.is_some_and(|k| k == key) || key_upper_a.is_some_and(|k| k == key))
            {
                // Ctrl+Shift+A: the assistant handoff (NR-44) — the
                // selection (or the whole document) rides to the
                // assistant as an explicit text source.
                handoff_to_assistant(&doc_for_keys);
                Propagation::Stop
            } else if control
                && (key_z.is_some_and(|k| k == key) || key_upper_z.is_some_and(|k| k == key))
            {
                // Ctrl+Z = undo, Ctrl+Shift+Z = redo (the editor
                // accelerator pair).
                if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                    redo_tab(&doc_for_keys);
                } else {
                    undo_tab(&doc_for_keys);
                }
                Propagation::Stop
            } else if control
                && (key_y.is_some_and(|k| k == key) || key_upper_y.is_some_and(|k| k == key))
            {
                redo_tab(&doc_for_keys);
                Propagation::Stop
            } else if control
                && (key_t.is_some_and(|k| k == key) || key_upper_t.is_some_and(|k| k == key))
            {
                // Ctrl+T = a new blank tab.
                add_tab(&doc_for_keys, None, "");
                Propagation::Stop
            } else if control
                && (key_w.is_some_and(|k| k == key) || key_upper_w.is_some_and(|k| k == key))
            {
                // Ctrl+W closes the CURRENT tab through the SAME dirty
                // guard as the tab close button (unsaved text is never
                // dropped silently; the last tab leaves a fresh blank).
                if let Some(tab) = current_tab(&doc_for_keys) {
                    let doc_c = doc_for_keys.clone();
                    let parent = doc_c.window.clone();
                    let dirty = tab.dirty.get();
                    confirm_discard(&parent, dirty, move || close_tab_now(&doc_c, &tab));
                }
                Propagation::Stop
            } else if control
                && (key_f.is_some_and(|k| k == key) || key_upper_f.is_some_and(|k| k == key))
            {
                // Ctrl+F = search (the entry prefills from the selection).
                open_search(&doc_for_keys, false);
                Propagation::Stop
            } else if control
                && (key_h.is_some_and(|k| k == key) || key_upper_h.is_some_and(|k| k == key))
            {
                // Ctrl+H = search + replace (the replace field focused).
                open_search(&doc_for_keys, true);
                Propagation::Stop
            } else if !control
                && !state.contains(gtk::gdk::ModifierType::ALT_MASK)
                && key_f3.is_some_and(|k| k == key)
            {
                // F3 / Shift+F3 walk the matches (wraps at both ends).
                let forward = !state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
                move_current_match(&doc_for_keys, forward);
                Propagation::Stop
            } else if control && key == gtk::gdk::Key::Tab {
                // Ctrl+Tab / Ctrl+Shift+Tab cycle the tabs (wrap; the
                // notebook also keeps its Ctrl+Page_Up/Down default).
                let n = doc_for_keys.notebook.n_pages();
                if n > 1 {
                    let cur = doc_for_keys.notebook.current_page().unwrap_or(0);
                    let next = if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                        (cur + n - 1) % n
                    } else {
                        (cur + 1) % n
                    };
                    doc_for_keys.notebook.set_current_page(Some(next));
                }
                Propagation::Stop
            } else if control
                && (key_i.is_some_and(|k| k == key) || key_upper_i.is_some_and(|k| k == key))
            {
                if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                    // Ctrl+Shift+I = plan mode: flip the header toggle
                    // (its toggled handler reveals the bar exactly like
                    // a click) and focus the input. UX-05: the panel
                    // reveals so the plan surfaces are reachable (the
                    // explicit reveal covers the already-on case, where
                    // set_active is a no-op).
                    doc_for_keys.plan_toggle.set_active(true);
                    reveal_panel(&doc_for_keys);
                    doc_for_keys.plan_input.grab_focus();
                } else {
                    // Ctrl+I = instruct: reveal the bar (writing the
                    // instruction first is fine) and focus the entry.
                    // UX-05: the panel reveals first, so the entry is
                    // visible when it takes focus.
                    doc_for_keys.instruct_bar.set_visible(true);
                    refresh_intent_menu_state(&doc_for_keys, current_has_selection(&doc_for_keys));
                    reveal_panel(&doc_for_keys);
                    doc_for_keys.instruct_entry.grab_focus();
                }
                Propagation::Stop
            } else if control && key == gtk::gdk::Key::Return {
                // Ctrl+Enter = propose from anywhere (Enter in the
                // entry runs the same closure — the scope router
                // decides the contract).
                propose_for_keys(&doc_for_keys, &tx_for_keys, &chat_tx_for_keys, None);
                Propagation::Stop
            } else if state.contains(gtk::gdk::ModifierType::ALT_MASK)
                && !control
                && (key_y.is_some_and(|k| k == key) || key_upper_y.is_some_and(|k| k == key))
            {
                // Alt+Y accepts the CURRENT tab's PENDING proposal
                // (UX-F3: the proposal is per tab; the Ctrl+Y redo
                // branch runs first, so the two never collide).
                if current_proposal(&doc_for_keys).is_some() {
                    accept_proposal(&doc_for_keys);
                }
                Propagation::Stop
            } else if key == gtk::gdk::Key::Escape {
                // Escape closes what is on screen, topmost first: the
                // search bar, then the pending proposal, then the plan
                // checklist, then the AI panel. With none of them, the
                // key is the user's.
                if doc_for_keys.search_bar.is_visible() {
                    close_search(&doc_for_keys);
                    if let Some(tab) = current_tab(&doc_for_keys) {
                        tab.view.grab_focus();
                    }
                    Propagation::Stop
                } else if current_proposal(&doc_for_keys).is_some() {
                    // Escape = the user's explicit reject (UX-07) —
                    // of the CURRENT tab's proposal (UX-F3).
                    if let Some(tab) = current_tab(&doc_for_keys) {
                        drop_proposal(&doc_for_keys, &tab, Outcome::Rejected);
                    }
                    Propagation::Stop
                } else if !doc_for_keys.plan_edits.borrow().is_empty() {
                    doc_for_keys.plan_edits.borrow_mut().clear();
                    render_plan(&doc_for_keys);
                    Propagation::Stop
                } else if doc_for_keys.split.shows_sidebar() {
                    // UX-05: Escape backs the AI panel out too — the
                    // keyboard-only path to collapse it; focus returns to
                    // the text.
                    doc_for_keys.split.set_show_sidebar(false);
                    if let Some(tab) = current_tab(&doc_for_keys) {
                        tab.view.grab_focus();
                    }
                    Propagation::Stop
                } else {
                    Propagation::Proceed
                }
            } else if state.contains(gtk::gdk::ModifierType::ALT_MASK)
                && !control
                && (key_a.is_some_and(|k| k == key) || key_upper_a.is_some_and(|k| k == key))
            {
                // Alt+A = Apply all unique, gated by the button's own
                // sensitivity (nothing applicable, nothing happens).
                if doc_for_keys.plan_apply_all.is_sensitive() {
                    apply_all_unique(&doc_for_keys);
                }
                Propagation::Stop
            } else {
                Propagation::Proceed
            }
        });
        window.add_controller(key_controller);

        app.add_window(&window);
        // The crash-recovery offer (NR-43): once per window, on the
        // first map — the dialog rides the SHOWN window (never before;
        // hide/show re-maps are guarded by the flag).
        let doc_for_map = doc.clone();
        *state.borrow_mut() = Some(doc);
        eprintln!("[re-gestalt] editor: window created");
        window.connect_map(move |_win| {
            if doc_for_map.recovery_offered.get() {
                return;
            }
            doc_for_map.recovery_offered.set(true);
            offer_recovery(&doc_for_map);
        });
    }

    // present(): show + raise + focus (the trigger UX).
    if let Some(doc) = state.borrow().as_ref() {
        doc.window.present();
    }
}

/// The editor window if the window exists yet — main()'s assistant-window
/// search excludes it (onboarding, assistant and editor are the
/// three app windows).
pub fn editor_window(state: &EditorState) -> Option<adw::ApplicationWindow> {
    state.borrow().as_ref().map(|doc| doc.window.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_contract_has_explicit_precedence_and_100_is_a_noop() {
        let compressed =
            edit_contract_for_round(0, contracts::ChangeBudget::Moderate, Some(75), false)
                .unwrap()
                .unwrap();
        assert_eq!(compressed.id, "compress-75");
        assert_eq!(compressed.budget, None);

        let hundred =
            edit_contract_for_round(1, contracts::ChangeBudget::Minimal, Some(100), false)
                .unwrap()
                .unwrap();
        assert_eq!(hundred.id, "shorten-25");
        assert_eq!(hundred.budget, Some(contracts::ChangeBudget::Minimal));

        let explicit = edit_contract_for_round(1, contracts::ChangeBudget::Minimal, Some(75), true)
            .unwrap()
            .unwrap();
        assert_eq!(explicit.id, "shorten-25");
        assert!(
            edit_contract_for_round(0, contracts::ChangeBudget::Minimal, Some(49), false).is_err()
        );
    }

    #[test]
    fn tab_lookup_does_not_reuse_a_closed_tabs_index() {
        let tabs = vec![11_u64, 22, 33];
        assert_eq!(position_by_id(&tabs, 22, |id| *id), Some(1));

        // Closing the first tab shifts the surviving tab to index zero.
        // Its stable id still resolves to itself, while the closed id is
        // gone instead of aliasing whichever tab took the old position.
        let surviving = vec![22_u64, 33];
        assert_eq!(position_by_id(&surviving, 22, |id| *id), Some(0));
        assert_eq!(position_by_id(&surviving, 11, |id| *id), None);
    }

    #[test]
    fn result_target_requires_the_same_current_tab_identity() {
        assert!(target_matches_current_id(22, Some(22)));
        // A different tab at the old index is not the source document.
        assert!(!target_matches_current_id(22, Some(33)));
        // Close-before-result: no current source tab means no landing.
        assert!(!target_matches_current_id(22, None));
    }

    #[test]
    fn recipe_approval_identity_rejects_stopped_or_replaced_runs() {
        let run = recipes::RecipeRun {
            id: "run-1".to_string(),
            recipe_id: "recipe-1".to_string(),
            step_index: 1,
            resume_index: 2,
            status: recipes::RecipeRunStatus::AwaitingApproval,
            awaiting_step_id: Some("step-1".to_string()),
            reports: Vec::new(),
        };
        let target = TabTarget {
            id: 7,
            thread_key: "thread-7".to_string(),
        };
        let proposal = RecipeProposal {
            run_id: "run-1".to_string(),
            step_id: "step-1".to_string(),
            tab_id: 7,
            protected_passages: Vec::new(),
        };
        assert!(recipe_approval_matches(&run, &target, &proposal));

        let mut stopped = run.clone();
        stopped.status = recipes::RecipeRunStatus::Stopped;
        assert!(!recipe_approval_matches(&stopped, &target, &proposal));
        let mut replaced = run.clone();
        replaced.id = "run-2".to_string();
        assert!(!recipe_approval_matches(&replaced, &target, &proposal));
        let mut other_tab = target.clone();
        other_tab.id = 8;
        assert!(!recipe_approval_matches(&run, &other_tab, &proposal));
        let mut other_step = proposal.clone();
        other_step.step_id = "step-2".to_string();
        assert!(!recipe_approval_matches(&run, &target, &other_step));
    }

    #[test]
    fn accepted_recipe_source_tracks_the_replacement_character_range() {
        let source = RecipeSource {
            document: "before \u{e4} tail".to_string(),
            start: 7,
            end: 8,
            explicit_selection: true,
        };
        let next = recipe_source_after_replacement(
            &source,
            source.start,
            "\u{3b2}\u{3b3}",
            "before \u{3b2}\u{3b3} tail".to_string(),
        );
        assert_eq!(next.document, "before \u{3b2}\u{3b3} tail");
        assert_eq!((next.start, next.end), (7, 9));
        assert!(next.explicit_selection);

        let deleted =
            recipe_source_after_replacement(&source, source.start, "", "before  tail".to_string());
        assert_eq!((deleted.start, deleted.end), (7, 7));
        assert!(deleted.explicit_selection);
        // Every following recipe step rejects this source before assembling a
        // request. A collapsed caret or whole-document fallback is never used.
        assert!(recipe_source_empty(&deleted));
        assert!(!recipe_source_empty(&next));
        let whole_document = RecipeSource {
            document: deleted.document.clone(),
            start: 0,
            end: deleted.document.chars().count(),
            explicit_selection: false,
        };
        assert!(!recipe_source_empty(&whole_document));

        // No-selection recipes capture the whole document. Deleting that whole
        // range must not turn the next critique/structure step into an empty
        // request disguised as a whole-document request.
        let deleted_whole = recipe_source_after_replacement(&whole_document, 0, "", String::new());
        assert_eq!(deleted_whole.document, "");
        assert!(recipe_source_empty(&deleted_whole));
    }

    #[test]
    fn empty_recipe_projection_is_rejected_before_any_step() {
        assert!(ensure_nonempty_recipe_source("").is_err());
        assert!(ensure_nonempty_recipe_source(" \n\t").is_err());
        assert!(ensure_nonempty_recipe_source("non-empty").is_ok());
    }

    #[test]
    fn contract_validation_rows_include_every_violation() {
        let report = contracts::validate(
            &contracts::shorten_contract(),
            "Value 1 and more text.",
            "Value 2",
        );
        let rows = contract_report_rows(&report);
        assert_eq!(rows.len(), report.rules.len());
        assert!(
            rows.iter()
                .any(|row| row.rule_id == "numbers-verbatim" && row.status == RuleStatus::Violated)
        );
        assert!(
            rows.iter()
                .any(|row| row.status == RuleStatus::IntentNotVerified)
        );
    }

    #[test]
    fn approved_subset_write_guard_rejects_only_partial_violations() {
        let contract = contracts::shorten_contract();
        let report = contracts::validate(&contract, "Value 1 and more text.", "Value 2");
        assert!(report.has_violations());
        assert!(!approved_subset_can_write(Some(&report), true));
        assert!(approved_subset_can_write(Some(&report), false));
        assert!(approved_subset_can_write(None, true));
    }

    #[test]
    fn the_handoff_choice_gives_the_selection_the_priority() {
        assert_eq!(handoff_choice(Some("selected"), "whole doc"), "selected");
    }

    #[test]
    fn no_selection_hands_off_the_whole_document() {
        assert_eq!(handoff_choice(None, "whole doc"), "whole doc");
    }

    #[test]
    fn a_collapsed_selection_hands_off_the_whole_document() {
        // The empty-selection edge: a selection that spans nothing IS
        // no selection (the caller never even reaches handoff_choice
        // with a collapsed range — this pins the decision either way).
        assert_eq!(handoff_choice(Some(""), "whole doc"), "whole doc");
    }

    #[test]
    fn the_panel_reveals_when_a_flow_surface_appears() {
        // UX-05: a flow surface becoming visible makes the panel
        // reachable — the panel reveals so the surface is never hidden
        // behind a collapsed panel.
        assert!(panel_reveals(true, false));
        assert!(panel_reveals(false, true));
        assert!(panel_reveals(true, true));
        // No flow surface — no reveal (the panel stays as the user left
        // it; the toggle collapses it).
        assert!(!panel_reveals(false, false));
    }

    #[test]
    fn a_proposal_waiting_behind_a_collapsed_panel_signals() {
        // UX-05 edge: no silent state — a proposal that arrives while
        // the panel is collapsed signals on the toggle. With the panel
        // open, the diff review is right there (no signal).
        assert!(proposal_waits(false, true));
        assert!(!proposal_waits(true, true));
        assert!(!proposal_waits(false, false));
        assert!(!proposal_waits(true, false));
    }

    #[test]
    fn the_instruct_gate_lets_a_spanning_selection_through() {
        // A selection that spans text reaches the round (UX-02).
        assert_eq!(instruct_gate(Some((2, 7))), Some((2, 7)));
    }

    #[test]
    fn the_instruct_gate_treats_a_collapsed_selection_as_no_selection() {
        // The collapsed edge (the audit's F04): start == end spans
        // nothing — the gate returns None, the caller shows the message.
        assert_eq!(instruct_gate(Some((3, 3))), None);
    }

    #[test]
    fn the_instruct_gate_treats_no_selection_as_no_selection() {
        assert_eq!(instruct_gate(None), None);
    }

    #[test]
    fn the_instruct_gate_rejects_a_reversed_range() {
        // end < start is not a valid span (defensive — the buffer never
        // yields one, but the gate pins the contract).
        assert_eq!(instruct_gate(Some((7, 2))), None);
    }

    #[test]
    fn context_masks_compress_into_character_spans() {
        let spans = spans_from_mask(&[false, true, true, false, true]);
        assert_eq!(
            spans,
            vec![
                crate::context::TextSpan::new(1, 3),
                crate::context::TextSpan::new(4, 5),
            ]
        );
        assert!(spans_from_mask(&[false, false]).is_empty());
    }

    #[test]
    fn context_around_gives_the_neighbouring_lines() {
        let content = "a\nb\nSEL\nd\ne\n";
        let start = content.find("SEL").unwrap();
        let end = start + 3;
        let (before, after) = context_around(content, start, end);
        assert_eq!(before, "a\nb");
        assert_eq!(
            after,
            &content[end..][content[end..].find('\n').unwrap() + 1..]
        );
    }

    #[test]
    fn context_at_the_document_edges_stays_empty_on_that_side() {
        let content = "SEL first\nsecond\n";
        let (before, after) = context_around(content, 0, 9);
        assert_eq!(before, "");
        assert_eq!(after, "second\n");

        let content = "first\nSEL last";
        let start = content.find("SEL").unwrap();
        let (before, after) = context_around(content, start, content.len());
        assert_eq!(before, "first");
        assert_eq!(after, "");
    }

    #[test]
    fn context_caps_at_ten_lines_per_side() {
        // 25 lines, the selection on the thirteenth (line index 12): 12
        // candidate lines per side, the window keeps the ten closest (the
        // CONTEXT_LINES contract).
        let lines: Vec<String> = (0..25).map(|i| format!("line{i}")).collect();
        let content = lines.join("\n") + "\n";
        let start = content.find("line12").unwrap();
        let end = start + 6;
        let (before, after) = context_around(&content, start, end);
        assert_eq!(
            before,
            (2..12)
                .map(|i| format!("line{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            after,
            (13..23)
                .map(|i| format!("line{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // Exactly ten lines kept per side (the trailing empty split piece
        // is cut by the cap — the ported shape of the computation).
        assert_eq!(before.split('\n').count(), 10);
        assert_eq!(after.split('\n').count(), 10);
    }

    #[test]
    fn a_multiline_selection_exposes_only_its_bordering_lines() {
        let content = "top\none\ntwo\nthree\nbottom\n";
        let start = content.find("one").unwrap();
        let end = content.find("three").unwrap() + 5;
        let (before, after) = context_around(content, start, end);
        assert_eq!(before, "top");
        assert_eq!(after, "bottom\n");
    }

    #[test]
    fn selection_offsets_are_characters_not_bytes() {
        // gtk text-buffer offsets count characters — a multibyte line
        // before the selection must not shift the window (the char-domain
        // contract of context_around). The literals stay as \u escapes so
        // the language audit (AGENTS.md) sees no raw non-ASCII in source.
        let content = "\u{e4}\u{f6}\u{fc} \u{2014} \u{fc}\u{2026}\nSEL\nend\n";
        let start = "\u{e4}\u{f6}\u{fc} \u{2014} \u{fc}\u{2026}\n"
            .chars()
            .count();
        let end = start + 3;
        let (before, after) = context_around(content, start, end);
        assert_eq!(before, "\u{e4}\u{f6}\u{fc} \u{2014} \u{fc}\u{2026}");
        assert_eq!(after, "end\n");
    }

    #[test]
    fn title_shows_the_file_name_not_the_directory() {
        assert_eq!(
            editor_title(Some("/home/user/notes/todo.md"), false),
            "todo.md \u{2014} re.gestalt Editor"
        );
    }

    #[test]
    fn title_marks_unsaved_changes() {
        assert_eq!(
            editor_title(Some("a.md"), true),
            "a.md \u{2022} \u{2014} re.gestalt Editor"
        );
    }

    #[test]
    fn title_falls_back_to_untitled() {
        assert_eq!(
            editor_title(None, false),
            "Untitled \u{2014} re.gestalt Editor"
        );
        assert!(editor_title(None, true).starts_with("Untitled \u{2022}"));
    }

    #[test]
    fn save_target_writes_a_known_path_choosers_the_unknown_one() {
        match save_target(Some("/tmp/x.md")) {
            SaveTarget::Write(p) => assert_eq!(p, "/tmp/x.md"),
            SaveTarget::SaveAs => panic!("known path must write directly"),
        }
        assert!(matches!(save_target(None), SaveTarget::SaveAs));
    }

    #[test]
    fn tab_strip_label_shows_the_name_and_the_dirty_dot() {
        assert_eq!(tab_label_text(Some("/tmp/todo.md"), false), "todo.md");
        assert_eq!(
            tab_label_text(Some("/tmp/todo.md"), true),
            "todo.md \u{2022}"
        );
        assert_eq!(tab_label_text(None, false), "Untitled");
        // Never the directory (the window title rule, same on the strip).
        assert!(!tab_label_text(Some("/home/user/x/y.md"), false).contains('/'));
    }

    #[test]
    fn a_gate_snapshot_clears_the_redo_branch() {
        let mut stack = SnapshotStack::default();
        stack.gate("v1".to_string());
        assert_eq!(stack.undo("v2".to_string()), Some("v1".to_string()));
        assert_eq!(stack.redo.as_slice(), &["v2".to_string()]);
        // A fresh change forks the text: the redo branch is dead.
        stack.gate("typed".to_string());
        assert!(stack.redo.is_empty());
        assert_eq!(stack.undo("typed2".to_string()), Some("typed".to_string()));
    }

    #[test]
    fn the_snapshot_history_is_bounded_but_keeps_the_recent_states() {
        let mut stack = SnapshotStack::default();
        for i in 0..(SNAPSHOT_CAP + 25) {
            stack.gate(format!("v{i}"));
        }
        assert_eq!(stack.undo.len(), SNAPSHOT_CAP);
        // The OLDEST entries fell off; the recent states are intact.
        assert_eq!(
            stack.undo(SNAPSHOT_CAP.to_string()),
            Some(format!("v{}", SNAPSHOT_CAP + 24))
        );
    }

    #[test]
    fn opening_a_file_switches_reuses_blank_or_opens_new() {
        let paths = vec![Some("/a.md".to_string()), None, Some("/b.md".to_string())];
        // Already open: the existing tab wins, never a second copy.
        assert!(matches!(
            open_target(&paths, "/b.md", false),
            OpenTarget::Switch(2)
        ));
        // The current tab is the blank start tab: load in place (no tab
        // spam from the first Open).
        assert!(matches!(
            open_target(&paths, "/c.md", true),
            OpenTarget::InPlace
        ));
        // Anything else: a new tab.
        assert!(matches!(
            open_target(&paths, "/c.md", false),
            OpenTarget::New
        ));
    }

    #[test]
    fn save_as_rejects_an_open_destination_identity_without_requiring_a_graph() {
        let open = vec![
            (1_u64, "path:/a.md".to_string()),
            (2_u64, "path:/b.md".to_string()),
        ];
        // The destination tab may have no persisted graph yet; its open-tab
        // identity is still enough to reject the Save-As before the write.
        assert!(save_as_destination_conflict(&open, 1, "path:/b.md"));
        assert!(!save_as_destination_conflict(&open, 1, "path:/a.md"));
        assert!(!save_as_destination_conflict(&open, 1, "path:/c.md"));
    }

    #[test]
    fn find_matches_returns_non_overlapping_character_offsets() {
        // "aa" in "aaa": the scan is left-to-right and never overlaps —
        // one match at 0..2; the trailing single "a" cannot form another.
        assert_eq!(find_matches("aaa", "aa", true), vec![(0, 2)]);
        // "aa" in "aaaa": two non-overlapping matches, never a third.
        assert_eq!(find_matches("aaaa", "aa", true), vec![(0, 2), (2, 4)]);
        assert_eq!(
            find_matches("hello world hello", "hello", true),
            vec![(0, 5), (12, 17)]
        );
        // A match spanning a line boundary still counts (the offsets are
        // buffer offsets, not line-relative).
        assert_eq!(find_matches("ab\ncd", "b\nc", true), vec![(1, 4)]);
    }

    #[test]
    fn find_matches_is_case_insensitive_when_asked() {
        assert_eq!(
            find_matches("Hello HELLO hello", "hello", false),
            vec![(0, 5), (6, 11), (12, 17)]
        );
        // The case-sensitive scan keeps the case exactly.
        assert_eq!(
            find_matches("Hello HELLO hello", "hello", true),
            vec![(12, 17)]
        );
    }

    #[test]
    fn an_empty_query_never_matches() {
        assert!(find_matches("anything", "", true).is_empty());
        assert!(find_matches("", "", false).is_empty());
    }

    #[test]
    fn find_matches_works_in_the_character_domain() {
        // gtk offsets count CHARACTERS: a multibyte prefix must not shift
        // the matches (the literals stay as \u escapes — the language
        // audit sees no raw non-ASCII in source).
        let text = "\u{e4}\u{f6}\u{fc} bar foo";
        let prefix = "\u{e4}\u{f6}\u{fc} ".chars().count();
        let matches = find_matches(text, "bar", true);
        assert_eq!(matches, vec![(prefix, prefix + 3)]);
        // A needle longer than the text matches nothing.
        assert!(find_matches("ab", "abc", true).is_empty());
    }

    #[test]
    fn the_fold_pins_the_german_surface() {
        // UX-03: full case-folding semantics - eszett -> "ss", long-s ->
        // "s", A-umlaut -> a-umlaut.
        let folded = |s: &str| fold_str(s).into_iter().collect::<String>();
        assert_eq!(folded("Stra\u{00df}e"), "strasse");
        assert_eq!(folded("STRASSE"), "strasse");
        assert_eq!(folded("\u{017f}"), "s");
        assert_eq!(folded("\u{00c4}"), "\u{00e4}");
    }

    #[test]
    fn strasse_and_strasse_meet_case_insensitively() {
        // The audit's F09 promise: the owner's own text matches their
        // own query. "Strasse" (6 chars) meets "STRASSE" (7 chars) - the
        // eszett expansion shifts the folded lengths, the offsets stay in
        // the character domain.
        assert_eq!(
            find_matches("Stra\u{00df}e", "STRASSE", false),
            vec![(0, 6)]
        );
        assert_eq!(
            find_matches("STRASSE", "Stra\u{00df}e", false),
            vec![(0, 7)]
        );
        // The lowercased variant meets too.
        assert_eq!(
            find_matches("stra\u{00df}e", "STRASSE", false),
            vec![(0, 6)]
        );
    }

    #[test]
    fn umlauts_fold_case_insensitively() {
        // A-umlaut <-> a-umlaut meet (per-char lowercase, no expansion).
        assert_eq!(
            find_matches("\u{00c4}rger", "\u{00e4}rger", false),
            vec![(0, 5)]
        );
        assert_eq!(find_matches("\u{00e4}", "\u{00c4}", false), vec![(0, 1)]);
    }

    #[test]
    fn accent_sensitivity_is_preserved() {
        // Folding lowercases - it does NOT strip accents. "A" must not
        // meet "a-umlaut" (the guard against a future over-fold).
        assert!(find_matches("\u{00e4}", "A", false).is_empty());
        assert!(find_matches("A", "\u{00e4}", false).is_empty());
    }

    #[test]
    fn long_s_folds_to_s() {
        // Long-s (U+017F - old German texts) meets "s": the old
        // spelling of "Frost" (with a long-s) meets "Frost".
        assert_eq!(find_matches("Fro\u{017f}t", "Frost", false), vec![(0, 5)]);
    }

    #[test]
    fn an_expansion_split_across_a_match_boundary_does_not_re_match() {
        // The non-overlap contract in the CHAR domain with eszett -> ss:
        // needle "s" meets the eszett in "a-szett" ONCE - the scan must
        // not re-match the second folded "s" of the same expansion
        // (which would map to the same original range twice).
        assert_eq!(find_matches("a\u{00df}", "s", false), vec![(1, 2)]);
        // "ss" meets the eszett once, mapping to the whole eszett.
        assert_eq!(find_matches("a\u{00df}b", "ss", false), vec![(1, 2)]);
    }

    #[test]
    fn replace_all_replaces_every_match_and_counts() {
        let (text, count) = replace_all("one two one three one", "one", "1", true);
        assert_eq!(text, "1 two 1 three 1");
        assert_eq!(count, 3);
        // The case-insensitive pass replaces the case variants too.
        let (text, count) = replace_all("Ab ab AB", "ab", "x", false);
        assert_eq!(text, "x x x");
        assert_eq!(count, 3);
        // An empty replacement deletes the matches (the count stays the
        // replacements that happened).
        let (text, count) = replace_all("a-b-c", "-", "", true);
        assert_eq!(text, "abc");
        assert_eq!(count, 2);
    }

    #[test]
    fn replace_all_without_matches_changes_nothing() {
        let (text, count) = replace_all("hello", "zzz", "x", true);
        assert_eq!(text, "hello");
        assert_eq!(count, 0);
        // An empty query replaces nothing (the search contract).
        let (text, count) = replace_all("hello", "", "x", true);
        assert_eq!(text, "hello");
        assert_eq!(count, 0);
    }

    #[test]
    fn splice_at_chars_replaces_the_character_range() {
        assert_eq!(
            splice_at_chars("hello world", 6, 11, "there"),
            "hello there"
        );
        assert_eq!(splice_at_chars("abc", 0, 3, ""), "");
        assert_eq!(splice_at_chars("abc", 0, 0, "X"), "Xabc");
        // Multibyte: the range counts characters, never bytes.
        assert_eq!(
            splice_at_chars("\u{e4}\u{f6}\u{fc} bar", 4, 7, "baz"),
            "\u{e4}\u{f6}\u{fc} baz"
        );
    }

    #[test]
    fn next_current_wraps_at_both_ends() {
        assert_eq!(next_current(0, 5, true), 1);
        assert_eq!(next_current(4, 5, true), 0);
        assert_eq!(next_current(0, 5, false), 4);
        assert_eq!(next_current(2, 1, true), 0);
        // No matches: the index stays put (nothing to navigate).
        assert_eq!(next_current(3, 0, true), 0);
    }

    #[test]
    fn first_match_at_or_after_finds_the_next_occurrence() {
        let matches = vec![(0, 3), (10, 13), (25, 28)];
        assert_eq!(first_match_at_or_after(&matches, 0), Some(0));
        assert_eq!(first_match_at_or_after(&matches, 3), Some(1));
        assert_eq!(first_match_at_or_after(&matches, 10), Some(1));
        assert_eq!(first_match_at_or_after(&matches, 28), None);
        assert_eq!(first_match_at_or_after(&[], 0), None);
    }

    #[test]
    fn markdown_spans_tag_headings_emphasis_code_and_strikethrough() {
        let text = "# Title\n\n**bold** *ital* ~~gone~~ `code`\n";
        let spans = markdown_spans(text);
        // The heading span stops before the trailing newline (the line
        // gap never stretches); the inline spans cover their markers.
        assert!(spans.contains(&(0, 7, MdKind::Heading)));
        assert!(spans.contains(&(9, 17, MdKind::Bold)));
        assert!(spans.contains(&(18, 24, MdKind::Italic)));
        assert!(spans.contains(&(25, 33, MdKind::Strike)));
        assert!(spans.contains(&(34, 40, MdKind::Code)));
    }

    #[test]
    fn markdown_spans_tag_links_and_list_markers() {
        let text = "- first\n- second\n\n1. ordered\n\n[link](http://x.y) tail\n";
        let spans = markdown_spans(text);
        // The unordered markers and the ordered one ("1.").
        assert!(spans.contains(&(0, 1, MdKind::ListMarker)));
        assert!(spans.contains(&(8, 9, MdKind::ListMarker)));
        assert!(spans.contains(&(18, 20, MdKind::ListMarker)));
        // The link text and the URL split out of the bracketed run.
        assert!(spans.contains(&(31, 35, MdKind::LinkText)));
        assert!(spans.contains(&(37, 47, MdKind::LinkUrl)));
    }

    #[test]
    fn markdown_spans_nest_bold_inside_italic() {
        // "***both***" parses as emphasis wrapping strong (measured from
        // the parser): both spans, the inner range carries both kinds.
        let spans = markdown_spans("***both***\n");
        assert!(spans.contains(&(0, 10, MdKind::Italic)));
        assert!(spans.contains(&(1, 9, MdKind::Bold)));
    }

    #[test]
    fn markdown_spans_tag_code_blocks_and_setext_headings() {
        let text = "```rust\nfn main() {}\n```\n";
        let spans = markdown_spans(text);
        // The fenced block covers both fences (the parser's range).
        assert!(spans.contains(&(0, 24, MdKind::CodeBlock)));
        // A setext heading tags both lines minus the trailing newline.
        let spans = markdown_spans("Title\n=====\n\ntext\n");
        assert!(spans.contains(&(0, 11, MdKind::Heading)));
    }

    #[test]
    fn markdown_spans_tasklist_items_keep_their_markers() {
        let text = "- [ ] task item\n- [x] done\n";
        let spans = markdown_spans(text);
        assert!(spans.contains(&(0, 1, MdKind::ListMarker)));
        assert!(spans.contains(&(16, 17, MdKind::ListMarker)));
    }

    #[test]
    fn markdown_spans_handle_reference_links_and_odd_urls() {
        // A reference-style link carries no inline URL — the text still
        // tags; the '(' inside a URL must not shift the URL span.
        let spans = markdown_spans("[text][ref]\n\n[ref]: http://x.y\n");
        assert!(spans.contains(&(1, 5, MdKind::LinkText)));
        assert!(!spans.iter().any(|(_, _, k)| *k == MdKind::LinkUrl));
        let spans = markdown_spans("[x](http://en.wikipedia.org/wiki/Foo_(bar)) tail\n");
        assert!(spans.contains(&(1, 2, MdKind::LinkText)));
        assert!(spans.contains(&(4, 42, MdKind::LinkUrl)));
        // Nested brackets in the link text do not shift the scan.
        let spans = markdown_spans("[a[b]](url) tail\n");
        assert!(spans.contains(&(1, 5, MdKind::LinkText)));
        assert!(spans.contains(&(7, 10, MdKind::LinkUrl)));
    }

    #[test]
    fn markdown_spans_work_in_the_character_domain() {
        // A multibyte prefix must not shift the spans (the literals
        // stay as \u escapes — the language audit sees no raw
        // non-ASCII in source).
        let text = "\u{e4}\u{f6}\u{fc} **fett**\n";
        let spans = markdown_spans(text);
        // The three-character prefix plus the space = 4 characters
        // before the marker run.
        assert!(spans.contains(&(4, 12, MdKind::Bold)));
    }

    #[test]
    fn markdown_spans_drop_empty_ranges() {
        // An empty document yields no spans; the retain pass keeps the
        // output free of zero-width tags.
        assert!(markdown_spans("").is_empty());
        assert!(markdown_spans("\n\n").is_empty());
        for (s, e, _) in markdown_spans("# **a** `b`\n- [x] c\n") {
            assert!(e > s, "empty span at {s}");
        }
    }

    #[test]
    fn list_marker_span_scans_the_item_first_line() {
        let chars: Vec<char> = "  - indented\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), Some((2, 3)));
        // Unordered variants.
        let chars: Vec<char> = "* star\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), Some((0, 1)));
        let chars: Vec<char> = "+ plus\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), Some((0, 1)));
        // Ordered variants: digits + '.' or ')'.
        let chars: Vec<char> = "10) x\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), Some((0, 3)));
        // No marker: a dash without the space is not a marker; a letter
        // line is not a list item.
        let chars: Vec<char> = "-item\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), None);
        let chars: Vec<char> = "text\n".chars().collect();
        assert_eq!(list_marker_span(&chars, 0), None);
        // Out of bounds stays honest.
        assert_eq!(list_marker_span(&[], 0), None);
    }

    // --- NR-42: the recent-list bookkeeping ---

    #[test]
    fn recent_add_prepends_to_an_empty_list() {
        assert_eq!(
            recent_add(&[], "/a.md", RECENT_CAP),
            vec!["/a.md".to_string()]
        );
    }

    #[test]
    fn recent_add_moves_an_existing_entry_to_the_front_without_duplicates() {
        let recent = vec![
            "/a.md".to_string(),
            "/b.md".to_string(),
            "/c.md".to_string(),
        ];
        assert_eq!(
            recent_add(&recent, "/c.md", RECENT_CAP),
            vec![
                "/c.md".to_string(),
                "/a.md".to_string(),
                "/b.md".to_string(),
            ]
        );
        // Re-adding the front entry is a no-op reorder.
        assert_eq!(
            recent_add(&recent, "/a.md", RECENT_CAP),
            vec![
                "/a.md".to_string(),
                "/b.md".to_string(),
                "/c.md".to_string()
            ]
        );
    }

    #[test]
    fn recent_add_caps_and_drops_the_oldest_tail() {
        let recent: Vec<String> = (1..=RECENT_CAP).map(|i| format!("/{i}.md")).collect();
        let updated = recent_add(&recent, "/11.md", RECENT_CAP);
        assert_eq!(updated.len(), RECENT_CAP);
        assert_eq!(updated[0], "/11.md");
        assert_eq!(updated[1], "/1.md");
        // The oldest tail fell off: the cap keeps the ten newest.
        assert!(!updated.contains(&"/10.md".to_string()));
    }

    #[test]
    fn recent_add_with_a_zero_cap_is_empty_and_a_short_list_is_untouched() {
        assert!(recent_add(&["/a.md".to_string()], "/b.md", 0).is_empty());
        let recent = vec!["/a.md".to_string(), "/b.md".to_string()];
        assert_eq!(
            recent_add(&recent, "/c.md", 10),
            vec![
                "/c.md".to_string(),
                "/a.md".to_string(),
                "/b.md".to_string()
            ]
        );
    }

    // --- UX-08: the thread UI's pure decisions (the emitted-event
    // probes — the house pattern: the suite stays display-free). ---

    #[test]
    fn the_scope_chip_states_the_question_override() {
        // The override wins (DEC-0057 §4.2): a question round is a
        // question whatever the selection says — the scope is never a
        // guess.
        assert_eq!(chip_decision(Some(42), true), ChipState::Question);
        assert_eq!(chip_decision(None, true), ChipState::Question);
    }

    #[test]
    fn the_scope_chip_states_the_selection_with_its_size() {
        assert_eq!(chip_decision(Some(42), false), ChipState::Selection(42));
    }

    #[test]
    fn the_scope_chip_states_the_whole_document_without_selection() {
        assert_eq!(chip_decision(None, false), ChipState::Document);
    }

    #[test]
    fn only_the_confirmed_clear_response_clears() {
        // The Clear-history probe: Cancel (and Escape via
        // close_response) never deletes — only the confirmed "clear"
        // does.
        assert!(clear_history_confirmed("clear"));
        assert!(!clear_history_confirmed("cancel"));
        assert!(!clear_history_confirmed(""));
    }

    #[test]
    fn the_chat_context_carries_the_selection_or_the_document() {
        // DEC-0057 §4.3: the selection (with its neighbourhood) when
        // text is selected — the question is ABOUT it; the whole
        // document otherwise.
        let with = chat_context(Some(("SEL", "before", "after")), "");
        assert!(with.contains("SEL"));
        assert!(with.contains("before"));
        assert!(with.contains("after"));
        let without = chat_context(None, "the whole document");
        assert_eq!(without, "the whole document");
    }

    // --- UX-F2: the occurrence rows' pure decisions. ---

    #[test]
    fn the_occurrence_line_numbers_the_offset() {
        let doc = "first\nsecond\nthird\n";
        // "first\n" = 0..6, "second\n" = 6..13, "third\n" = 13..19;
        // the newlines sit at 5, 12, 18.
        assert_eq!(occurrence_line(doc, 0), 1);
        assert_eq!(occurrence_line(doc, 6), 2); // "second" starts at 6
        assert_eq!(occurrence_line(doc, 12), 2); // the newline after "second"
        assert_eq!(occurrence_line(doc, 13), 3); // "third" starts at 13
        // The tail (past the final newline) is the empty line 4 —
        // honest, though occurrences never land there.
        assert_eq!(occurrence_line(doc, doc.len()), 4);
    }

    #[test]
    fn the_occurrence_snippet_carries_the_line_trimmed() {
        let doc = "first\n  indented line  \nthird\n";
        assert_eq!(occurrence_snippet(doc, 0), "first");
        assert_eq!(occurrence_snippet(doc, 8), "indented line");
        assert_eq!(occurrence_snippet(doc, 25), "third");
        // The tail offset carries the empty line — honest.
        assert_eq!(occurrence_snippet(doc, doc.len()), "");
    }

    #[test]
    fn delayed_fallback_snapshot_cannot_replace_a_newer_round() {
        let fallback = ai::RequestSnapshot {
            body: b"{}".to_vec(),
            tab_id: Some(7),
            sequence: 2,
            generation: 1,
            attempt: ai::RequestAttempt::NonStreaming,
        };
        assert!(snapshot_is_current(&fallback, 7, 1, 1));
        assert!(!snapshot_is_current(&fallback, 7, 2, 0));
        assert!(!snapshot_is_current(&fallback, 7, 1, 2));
        assert!(!snapshot_is_current(&fallback, 8, 1, 0));
    }

    #[test]
    fn cancel_remains_allowed_after_confirm() {
        assert!(!request_decision_is_duplicate(
            false,
            ai::RequestDecision::Confirm
        ));
        assert!(request_decision_is_duplicate(
            true,
            ai::RequestDecision::Confirm
        ));
        assert!(!request_decision_is_duplicate(
            true,
            ai::RequestDecision::Cancel
        ));
    }

    #[test]
    fn stale_result_leaves_the_newer_round_untouched() {
        let target = TabTarget {
            id: 7,
            thread_key: "thread-7".to_string(),
        };
        let newer = RequestRound {
            tab_id: 7,
            generation: 5,
        };
        let active = Cell::new(Some(newer));

        let route = route_request_result(&active, &target, 4, Some(7));

        assert_eq!(
            route,
            RequestResultRoute {
                complete_round: false,
                land_on_current_tab: false,
            }
        );
        assert_eq!(active.get(), Some(newer));
    }

    #[test]
    fn background_or_closed_result_finishes_its_round_without_landing() {
        let target = TabTarget {
            id: 7,
            thread_key: "thread-7".to_string(),
        };

        for current_tab_id in [Some(8), None] {
            let active = Cell::new(Some(RequestRound::new(&target, 4)));
            let route = route_request_result(&active, &target, 4, current_tab_id);

            assert_eq!(
                route,
                RequestResultRoute {
                    complete_round: true,
                    land_on_current_tab: false,
                }
            );
            assert_eq!(active.get(), None);
        }
    }

    #[test]
    fn current_result_lands_only_on_its_own_tab() {
        let target = TabTarget {
            id: 7,
            thread_key: "thread-7".to_string(),
        };
        let active = Cell::new(Some(RequestRound::new(&target, 4)));

        let route = route_request_result(&active, &target, 4, Some(7));

        assert_eq!(
            route,
            RequestResultRoute {
                complete_round: true,
                land_on_current_tab: true,
            }
        );
        assert_eq!(active.get(), None);
    }
}
