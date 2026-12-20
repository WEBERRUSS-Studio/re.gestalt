// re.gestalt — native GTK4 + libadwaita build.
//
// The assistant UI. The trigger presents the assistant window
// (the policy); this file owns what the user sees and does there:
// the prompt input (Enter = send, Shift+Enter = a new line — the original
// CustomTextarea contract), the model select, the saved-prompt sheets
// (the library), the streaming response card (ai.rs's delta
// channel), the clipboard write (the answer lands in the clipboard and
// the USER pastes it — never auto-paste), and the status bar
// (elapsed · tok/s, the live rate while streaming).
//
// Capture consumption (the handoff): every assistant activation
// stores its CaptureOutcome; the component drains it on activate and
// says the source out loud (SelectedManual → "From your clipboard …",
// The capture is never silently attributed). Refusals show
// their honest line here.
//
// The trigger wiring. The user's GNOME custom
// shortcut launches the binary; GApplication's single-instance D-Bus name
// forwards the activation to the running instance, whose activate handler
// owns the policy (the decision table `activate_policy`): first run →
// onboarding; the --background startup activation → suppressed; every later
// activation (a forwarded trigger, a tray Open/Editor) → capture the user's
// copy (the Clipboard) + present the assistant
// window. Liveness: trust GApplication, no liveness-ack/
// takeover protocol.
//
// Onboarding (first run). The contract carries over:
// the first run always shows the onboarding window (even a --background
// launch, and the tray Open/Editor paths route here via activate), "Get
// started" or closing the window completes the first run, and the window
// is hidden — never destroyed. The store is the interim JSON fallback
// (~/.config/com.gestalt.re/settings.json — native's own) until the
// settings migrate to GSettings.
//
// Window chrome: the AdwToolbarView +
// HeaderBar-as-content pattern (set_titlebar on an AdwApplicationWindow
// aborts on the first map — libadwaita 1.10, measured 2026-12-15).
//
// The tray (SNI/AppIndicator) — ksni, Open / Editor / Quit
// menu, "re.gestalt" tooltip, keep-alive, 30 s registration retry.
//
// Single instance via the app_id's D-Bus name
// (com.gestalt.re): the activate handler owns the visibility policy
// (--background suppresses the startup activation only; a forwarded
// trigger shows the window), and there is no liveness protocol.

// The gtk_v4_10 libadwaita feature (UX-05 — AdwOverlaySplitView, the
// collapsible AI panel the owner chose) enables gtk-rs's v4_10 cfg, which
// marks Widget::hide deprecated (used in the init + onboarding paths). The
// runtime is GTK 4.24 — it works; migrating to set_visible is separate
// future work. The allow keeps the `-D warnings` gate green.
#![allow(deprecated)]

use adw::prelude::*;
use gtk::glib::{self, ControlFlow, Propagation};
use ksni::TrayMethods;
use re_gestalt::ai::{self, AIConfig, PromptOptions, PromptResult};
use re_gestalt::capture::{self, CaptureOutcome};
use re_gestalt::editor_win::{self, EditorState};
use re_gestalt::i18n;
use re_gestalt::prompts::{self, SavedPrompt};
use relm4::prelude::*;
use std::cell::{Cell, RefCell};

use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender as MpscSender};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// The text-transformation contract (the frontend's SYSTEM_PROMPT,
// ported verbatim): the model returns ONLY the modified text — no
// explanations, no lead-ins, no meta-commentary; the input's own style
// and formatting are preserved.
// ---------------------------------------------------------------------------

const SYSTEM_PROMPT: &str = "You are a text transformation AI. Your task is to take a block of selected text and apply the given instruction to it. Return ONLY the modified text, with no explanations, no introductions, no lead-ins, no conversation, no placeholders, no surrounding quotes, and no quotation marks. The reply is the transformed text itself and nothing else: when the instruction asks for a correction, e.g. \"correct the text\" or \"fix the grammar\", the reply is the corrected text alone - no explanation of what changed, no change list or summary of edits, no notes, no preamble or closing remark, no meta-commentary about the task or the corrections. Preserve the input's own style and formatting: keep the markdown or plain-text structure the input already uses, and never add bold, italics, headings, lists, code blocks, or any other emphasis the input did not contain. Match the input's tone, language, and conventions.";

// ---------------------------------------------------------------------------
// The activate policy — a pure decision table
// ---------------------------------------------------------------------------

/// What an app activation does. The decision is pure so the trigger contract
/// is unit-testable without GTK (the pattern); the activate
/// handler below is the side effects.
#[derive(Debug, PartialEq, Eq)]
enum ActivatePolicy {
    /// First run: show the onboarding window, no capture — the assistant is
    /// not up yet, and the contract shows onboarding even on a
    /// --background launch.
    Onboarding,
    /// The hidden autostart launch (--background, the FIRST activation):
    /// nothing shows; the app waits for the trigger (`--background`).
    Suppressed,
    /// A trigger (shortcut → binary → GApplication forward) or a tray
    /// Open/Editor: capture the user's copy, then
    /// present the assistant window.
    Assistant,
}

fn activate_policy(background: bool, activate_count: usize, first_run: bool) -> ActivatePolicy {
    if first_run {
        ActivatePolicy::Onboarding
    } else if background && activate_count == 1 {
        ActivatePolicy::Suppressed
    } else {
        ActivatePolicy::Assistant
    }
}

// ---------------------------------------------------------------------------
// The pure UI contracts — unit-testable without GTK
// ---------------------------------------------------------------------------

/// The captured text of a successful outcome (the `selectedText`):
/// `None` for every refusal.
fn capture_text(outcome: &CaptureOutcome) -> Option<String> {
    match outcome {
        CaptureOutcome::Selected(text) | CaptureOutcome::SelectedManual(text) => Some(text.clone()),
        CaptureOutcome::None
        | CaptureOutcome::FreshnessUnconfirmed
        | CaptureOutcome::ManualCopyRequired
        | CaptureOutcome::Failed(_) => None,
    }
}

/// The refusal presentation: the alert card's wording, mapped
/// to the native dialog (heading + body). The kinds: `no_text` /
/// `manual_copy` / `error` — the same actionable answers carry over. The
/// `no_text` sub is Linux-adapted: the string ("Select text and
/// double-tap again.") names the macOS trigger; the native trigger is the
/// custom shortcut, and the copy step is mandatory here.
#[derive(Debug, PartialEq, Eq)]
enum RefusalKind {
    /// Nothing marked / the copy proved nothing — the target had no
    /// selection (or the copy was empty).
    NoText,
    /// The clipboard did not change since the app last consumed or wrote
    /// it — the user's own Copy is the next step. A state, not
    /// a failure.
    ManualCopy,
    /// Capture infrastructure failed — the reason names itself.
    Error,
}

#[derive(Debug, PartialEq, Eq)]
struct RefusalPresentation {
    kind: RefusalKind,
    heading: String,
    body: String,
}

/// The refusal presentation for a capture outcome; `None` for a successful
/// capture. Pure (the error-code contract: "the UI never guesses").
fn refusal_presentation(outcome: &CaptureOutcome) -> Option<RefusalPresentation> {
    match outcome {
        CaptureOutcome::Selected(_) | CaptureOutcome::SelectedManual(_) => None,
        CaptureOutcome::None | CaptureOutcome::FreshnessUnconfirmed => Some(RefusalPresentation {
            kind: RefusalKind::NoText,
            heading: i18n::msg("No text selection detected."),
            body: i18n::msg(
                "The copy was empty — select the text, press Ctrl+C, then trigger again.",
            ),
        }),
        CaptureOutcome::ManualCopyRequired => Some(RefusalPresentation {
            kind: RefusalKind::ManualCopy,
            heading: i18n::msg("Copy the text yourself first."),
            body: i18n::msg("Select the text, press Ctrl+C in that app, then trigger again."),
        }),
        CaptureOutcome::Failed(reason) => Some(RefusalPresentation {
            kind: RefusalKind::Error,
            heading: i18n::msg("Error"),
            body: reason.clone(),
        }),
    }
}

/// The capture source note ("the prompt says which, never
/// silently"). The native Linux capture path is always the user's own copy
/// (`capture()` maps a fresh copy to `SelectedManual` — `Selected` is the
/// retired platform-gesture path), so the note names the clipboard. The
/// original string's macOS clause ("this app could not copy for you") describes
/// a failure mode that cannot happen on the single platform, so
/// the native note drops it.
fn capture_note(outcome: &CaptureOutcome) -> Option<(String, Vec<(String, String)>)> {
    match outcome {
        CaptureOutcome::SelectedManual(text) => Some((
            i18n::msg("From your clipboard ({count} characters)"),
            vec![("count".to_string(), text.chars().count().to_string())],
        )),
        _ => None,
    }
}

/// The status-bar stats (the `formatStats` port): "2.4 s · 12 tok/s";
/// providers without usage reporting show the elapsed time only. The
/// locale-aware decimal separator comes with gettext.
fn format_stats(result: &PromptResult) -> String {
    let seconds = result.elapsed_ms as f64 / 1000.0;
    let mut parts = vec![format!("{:.1} s", seconds)];
    if let Some(tok) = result.completion_tokens.filter(|t| *t > 0) {
        parts.push(if seconds > 0.0 {
            format!("{} tok/s", (tok as f64 / seconds).round() as usize)
        } else {
            format!("{tok} tok")
        });
    }
    parts.join(" · ")
}

/// The model select's options: the current selection always present, then
/// the fetched models (the `modelOptions` — a Set dedup).
fn model_options(selected: &str, available: &[String]) -> Vec<String> {
    let mut options = vec![selected.to_string()];
    for m in available {
        if m != selected && !options.contains(m) {
            options.push(m.clone());
        }
    }
    options
}

/// Resolve the assistant's question step without losing the model explicitly
/// selected in its header. The per-step override wins; otherwise the selected
/// global model remains the fallback even if a store write failed.
fn assistant_request_config(
    config: &AIConfig,
    selected_model: &str,
    routing: &re_gestalt::model_routing::ModelRouting,
) -> AIConfig {
    let mut config = config.clone();
    config.model = selected_model.to_string();
    routing.resolve(config, re_gestalt::model_routing::WorkflowStep::Question)
}

/// The live output rate: ≈4 chars per token, time-to-first-byte
/// included in the perceived rate. Below 50 ms the rate is not yet
/// meaningful (the guard) — 0 means "not shown".
fn live_rate(chars: usize, elapsed: Duration) -> usize {
    let secs = elapsed.as_secs_f64();
    if secs > 0.05 {
        (chars as f64 / 4.0 / secs).round() as usize
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// The assistant UI
// ---------------------------------------------------------------------------

/// The widget handles the update loop drives. Built imperatively (the
/// onboarding pattern): relm4 0.11's view! has no named child
/// bindings (measured 2026-12-15: `name = widget` parses as a setter call),
/// and this UI is genuinely imperative — streaming appends, on-demand
/// sheets, per-row closures.
struct AssistantWidgets {
    /// The chrome (ToolbarView + HeaderBar) — the view! references it as
    /// the window's content (the pattern, built imperatively
    /// for the toolbar button references).
    toolbar: adw::ToolbarView,
    prompt_input: gtk::TextView,
    placeholder: gtk::Label,
    send_button: gtk::Button,
    status_label: gtk::Label,
    rate_label: gtk::Label,
    model_dropdown: gtk::DropDown,
    note_label: gtk::Label,
    response_box: gtk::Box,
    response_label: gtk::Label,
    /// The saved-prompts sheet (built on demand; the list is rebuilt in
    /// place on delete — the delete-in-place contract).
    saved_sheet: Option<adw::Window>,
    saved_list: Option<gtk::Box>,
}

struct App {
    // The shared handoffs from main(): the trigger-capture outcome
    // and the clipboard (Arc: the AI task writes the answer through
    // the SAME baseline).
    trigger_capture: Rc<RefCell<Option<CaptureOutcome>>>,
    clipboard: Arc<capture::Clipboard>,
    // The AI config — the interim defaults until GSettings + the
    // settings dialog own the bridge (the contract).
    ai_config: AIConfig,
    /// The settings store: the model select writes through it.
    store: re_gestalt::settings::Store,
    /// The settings dialog: one instance, presented again on
    /// every Open (the rows write live — nothing to rebuild after a close).
    settings_win: Option<adw::PreferencesDialog>,
    /// The debug-log viewer: the same single-instance pattern.
    log_viewer: Option<re_gestalt::logger::LogViewer>,
    // The window (the sheets' transient parent).
    root: adw::ApplicationWindow,

    // Prompt state.
    prompt_text: String,
    captured_text: Option<String>,
    capture_note: Option<(String, Vec<(String, String)>)>,

    // The refusal dialog: the dialog of the CURRENT round only —
    // a replacement (or a dismissal) removes the pending auto-dismiss timer
    // first, so a stale dialog can never outlive its trigger.
    refusal_dialog: Option<adw::AlertDialog>,
    /// The pending auto-dismiss timer. Shared (RefCell): the timer's own
    /// closure takes the id out before it ends — SourceId::remove() panics
    /// on a source that already fired (glib 0.22 measured 2026-12-16), so
    /// the fired source must never be removed, and a still-pending one
    /// must.
    refusal_timer: Rc<RefCell<Option<glib::SourceId>>>,
    /// The refusal round generation: show/dismiss bump it; the dialog's
    /// response handler and the timer closure check theirs before sending
    /// (a programmatic close() ACTIVATES the close response — measured
    /// 2026-12-16 — and without the guard the replaced dialog's response
    /// would dismiss the replacement's dialog through the queued message).
    refusal_gen: Rc<Cell<u64>>,

    // Response state.
    ai_response: String,
    is_processing: bool,
    show_response: bool,
    status_text: String,
    /// The last render arguments of `status_text` (the msgid template's
    /// `{name}` placeholders — a locale switch re-renders the
    /// status from the template with the same data).
    status_args: Vec<(String, String)>,
    status_visible: bool,

    // Streaming.
    stream_chars: usize,
    stream_started: Option<Instant>,
    /// The 50 ms pump's stop flag (Arc: the pump closure owns a copy).
    pump_active: Arc<AtomicBool>,

    // Model select.
    selected_model: String,
    available_models: Vec<String>,
    model_error: String,

    // Saved prompts (the library).
    saved_prompts: Vec<SavedPrompt>,

    widgets: AssistantWidgets,
}

#[derive(Debug)]
enum Msg {
    /// A trigger (or tray Open/Editor) delivered its capture outcome.
    Triggered(CaptureOutcome),
    /// The editor handed off a text source (NR-44): the selection (or
    /// the whole document) arrives as explicit text — no capture, no
    /// clipboard read (DEC-0054).
    Handoff(String),
    /// The prompt buffer changed (the Send sensitivity + the placeholder).
    PromptTextChanged,
    /// Send the prompt (Enter or the button).
    Send,
    /// Copy the response (the card's button — the retry when the
    /// automatic write failed).
    CopyResponse,
    /// Clear the response card.
    ClearResponse,
    /// The model select changed to the given option index.
    ModelSelected(usize),
    /// The model list fetch resolved.
    ModelsLoaded(Result<Vec<String>, String>),
    /// A streaming delta arrived.
    StreamDelta(String),
    /// The request resolved (generation + the clipboard write).
    StreamDone(StreamCompletion),
    /// The 50 ms pump tick (the live rate).
    StreamTick,
    /// Open the save-prompt sheet.
    OpenSaveSheet,
    /// Save the current prompt under the given name.
    SavePrompt(String),
    /// Open the saved-prompts sheet.
    OpenSavedSheet,
    /// Use the saved prompt at the given index.
    UseSavedPrompt(usize),
    /// Delete the saved prompt at the given index.
    DeleteSavedPrompt(usize),
    /// Dismiss the refusal dialog (the button, Escape — the overlay
    /// closed on both).
    DismissRefusal,
    /// The refusal dialog's auto-dismiss timer fired (the timing:
    /// refusals 3 s, errors 5 s).
    RefusalTimedOut,
    /// Open (or present) the settings dialog.
    OpenSettings,
    /// A settings row wrote the store — reload the AI config from it
    /// (the settings→AIConfig bridge the note promised).
    SettingsChanged,
    /// Open (or present) the debug-log viewer.
    OpenLogViewer,
    /// The header's editor switch (NR-46; DEC-0056): route into the
    /// editor through the registered entry — the onboarding gate first.
    OpenEditor,
}

/// How a send resolved (the `sendPrompt`'s three outcomes): success,
/// generation succeeded but the clipboard write failed (the card keeps the
/// text; the status names the real failure instead of blaming the provider),
/// or the request itself failed.
#[derive(Debug)]
enum StreamCompletion {
    Done(PromptResult),
    ClipboardFailed { result: PromptResult, error: String },
    Failed(String),
}

#[relm4::component]
impl SimpleComponent for App {
    type Init = (Rc<RefCell<Option<CaptureOutcome>>>, Arc<capture::Clipboard>);
    type Input = Msg;
    type Output = ();

    view! {
        #[wrap(Some)]
        set_window = &adw::ApplicationWindow {
            set_title: Some("re.gestalt"),
            set_default_size: (460, 380),
            // The chrome: the ToolbarView with the HeaderBar
            // as top bar is the window's CONTENT — never gtk's titlebar
            // (AdwApplicationWindow aborts on the first size_allocate when
            // the titlebar was replaced; libadwaita 1.10, measured).
            #[wrap(Some)]
            set_content = &model.widgets.toolbar.clone(),
        },
    }

    fn init(
        (trigger_capture, clipboard): Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        // The settings bridge — endpoint/key/model/temperature/
        // max_tokens come from the store (GSettings, JSON fallback),
        // not the compiled-in defaults. The store stays on the model:
        // the model select PERSISTS through it.
        let store = re_gestalt::settings::Store::open();
        let ai_config = store.ai_config();
        let selected_model = ai_config.model.clone();

        let widgets = build_ui(&root, &sender);

        // The editor→assistant handoff bridge (NR-44; DEC-0054): the
        // editor is a lib module — it cannot see this Msg, so the
        // bridge is one registered closure carrying the sender. The
        // payload rides as explicit text (no clipboard round-trip).
        let sender_for_handoff = sender.clone();
        re_gestalt::editor_win::set_ask_assistant(move |text| {
            sender_for_handoff.input(Msg::Handoff(text));
        });

        // The model sync bridge (UX-01): the editor's header selector
        // persists to the SAME key (`keys::MODEL`) — the watch keeps this
        // window's cached config + dropdown honest (the assistant caches
        // ai_config; the editor re-reads the store per round, so only
        // this side can go stale). SettingsChanged re-reads everything
        // and rebuilds the select — idempotent, so the assistant's OWN
        // write re-firing the watch is a no-op (the ModelSelected
        // equality guard breaks the loop). The JSON fallback has no
        // change signal — the settings dialog's callback covers it.
        let sender_for_model = sender.clone();
        store.watch_string(re_gestalt::settings::keys::MODEL, move |_| {
            sender_for_model.input(Msg::SettingsChanged);
        });

        let model = App {
            trigger_capture,
            clipboard,
            ai_config,
            store,
            // The clone shares the window handle (the macro's view code
            // references the `root` binding — measured 2026-12-16).
            root: root.clone(),
            prompt_text: String::new(),
            captured_text: None,
            capture_note: None,
            status_args: Vec::new(),
            refusal_dialog: None,
            refusal_timer: Rc::new(RefCell::new(None)),
            refusal_gen: Rc::new(Cell::new(0)),
            ai_response: String::new(),
            is_processing: false,
            show_response: false,
            status_text: String::new(),
            status_visible: false,
            stream_chars: 0,
            stream_started: None,
            pump_active: Arc::new(AtomicBool::new(false)),
            selected_model,
            available_models: Vec::new(),
            model_error: String::new(),
            saved_prompts: Vec::new(),
            settings_win: None,
            log_viewer: None,
            widgets,
        };
        let widgets_out = view_output!();

        // Close = hide, never destroy (the contract: the next trigger
        // presents the same window without a reload; the onboarding
        // pattern). Stop prevents the default destroy. An open refusal
        // dialog dies with the window: AdwDialog does not hide with
        // its parent, so a pending dialog would otherwise float over a
        // hidden window until its timer fires.
        let sender_close = sender.clone();
        model.root.connect_close_request(move |win| {
            sender_close.input(Msg::DismissRefusal);
            win.hide();
            Propagation::Stop
        });

        // The activate handoff: main()'s activate handler runs FIRST
        // (connected before app.run) and stores the outcome; this handler —
        // connected during startup, i.e. before the first activate — drains
        // it. Onboarding/Suppressed activations store None: nothing to
        // deliver (and a stale outcome can never leak into a later round).
        let trigger_for_activate = model.trigger_capture.clone();
        let sender_for_activate = sender.clone();
        relm4::main_application().connect_activate(move |_app| {
            if let Some(outcome) = trigger_for_activate.borrow_mut().take() {
                sender_for_activate.input(Msg::Triggered(outcome));
            }
        });

        // The model list (the onMount load). The interim config has
        // no API key until the settings migrate — the fetch fails honestly and the
        // select keeps the configured model (the modelOptions
        // contract: the selection is always present).
        let config = model.ai_config.clone();
        let sender_models = sender.clone();
        relm4::spawn(async move {
            sender_models.input(Msg::ModelsLoaded(ai::fetch_models(&config).await));
        });

        ComponentParts {
            model,
            widgets: widgets_out,
        }
    }

    fn update(&mut self, msg: Msg, sender: ComponentSender<Self>) {
        match msg {
            Msg::Triggered(outcome) => {
                // A new trigger resets the round (the contract: capture
                // is the complete transaction — it is never repeated on
                // send, and a refusal must not leave the previous round's
                // attribution behind). The previous round's refusal dialog
                // dies with it.
                self.captured_text = None;
                self.capture_note = None;
                self.dismiss_refusal_dialog();
                match refusal_presentation(&outcome) {
                    Some(p) => {
                        eprintln!(
                            "[re-gestalt] assistant: trigger refused: {} — {}",
                            p.heading, p.body
                        );
                        self.show_refusal_dialog(&p, &sender);
                    }
                    None => {
                        self.captured_text = capture_text(&outcome);
                        self.capture_note = capture_note(&outcome);
                        let chars = self
                            .captured_text
                            .as_ref()
                            .map(|t| t.chars().count())
                            .unwrap_or(0);
                        eprintln!("[re-gestalt] assistant: trigger captured ({chars} characters)");
                    }
                }
                self.refresh();
                self.focus_prompt();
            }
            Msg::Handoff(text) => {
                // The internal handoff (NR-44; DEC-0054): the round
                // resets like any trigger, but there is NO capture —
                // the text source is explicit, so the refusal/fallback
                // paths never fire (they only ever fire on real
                // captures). The answer still lands in the clipboard as
                // shipped — the paste stays the user's act.
                self.captured_text = Some(text.clone());
                self.capture_note = None;
                self.dismiss_refusal_dialog();
                let chars = text.chars().count();
                eprintln!("[re-gestalt] assistant: editor handoff ({chars} characters)");
                self.root.present();
                self.refresh();
                self.focus_prompt();
            }
            Msg::PromptTextChanged => {
                let buffer = self.widgets.prompt_input.buffer();
                let (start, end) = buffer.bounds();
                self.prompt_text = buffer.text(&start, &end, true).to_string();
                // The placeholder: visible while the buffer is empty (GTK4's
                // TextView has no placeholder — the overlay label is the idiom).
                self.widgets
                    .placeholder
                    .set_visible(self.prompt_text.is_empty());
                self.refresh();
            }
            Msg::Send => {
                if self.is_processing {
                    return;
                }
                // The buffer is authoritative (the model copy may lag one
                // queued message).
                let buffer = self.widgets.prompt_input.buffer();
                let (start, end) = buffer.bounds();
                let prompt = buffer.text(&start, &end, true).trim().to_string();
                if prompt.is_empty() {
                    return;
                }
                self.prompt_text = prompt.clone();

                // The captured text rides the request — and SURVIVES a
                // failed round (the contract: "your text selection is
                // unchanged"; the user fixes the prompt and resends). The
                // next trigger resets it (the capture is the complete
                // transaction — never repeated on send).
                let text = self.captured_text.clone().unwrap_or_default();
                let config = match re_gestalt::model_routing::load() {
                    Ok(routing) => {
                        assistant_request_config(&self.ai_config, &self.selected_model, &routing)
                    }
                    Err(error) => {
                        eprintln!("[re-gestalt] assistant: routing could not be loaded: {error}");
                        self.set_status(
                            &i18n::msg("Routing could not be loaded: {error}"),
                            vec![("error".to_string(), error)],
                        );
                        self.refresh();
                        return;
                    }
                };
                self.is_processing = true;
                self.ai_response.clear();
                self.show_response = false;
                self.set_status(&i18n::msg("Processing…"), Vec::new());
                self.stream_chars = 0;
                self.stream_started = Some(Instant::now());
                self.refresh();

                // The request (the library): the deltas stream through
                // an unbounded channel; the 50 ms pump feeds them into the
                // message loop.
                let (delta_tx, delta_rx) = mpsc::channel();
                let opts = PromptOptions {
                    text,
                    prompt,
                    system_prompt: Some(SYSTEM_PROMPT.to_string()),
                    // The resolved config is the single model source: the
                    // header selection is the fallback, the Question routing
                    // override is the explicit final value.
                    model: None,
                    temperature: None,
                    max_tokens: None,
                    // The writing controls (DEC-0058): nothing selected
                    // yet — the no-op fence keeps the request identical
                    // until the preset waves (AW-04/06/07) wire the UI.
                    selections: re_gestalt::prompt_build::PromptSelections::default(),
                };
                let clipboard = self.clipboard.clone();
                let sender_req = sender.clone();
                relm4::spawn(async move {
                    let completion = match ai::send_prompt(&config, opts, delta_tx).await {
                        Ok(result) => {
                            // The answer is written to the clipboard
                            // (the user pastes it — the app never
                            // injects a paste). The write records the
                            // baseline: the answer can never come
                            // back as the next "selection".
                            match clipboard.write(&result.content) {
                                Ok(()) => StreamCompletion::Done(result),
                                Err(e) => StreamCompletion::ClipboardFailed { result, error: e },
                            }
                        }
                        Err(e) => StreamCompletion::Failed(e),
                    };
                    sender_req.input(Msg::StreamDone(completion));
                });

                // The pump: deltas + the live rate (one 50 ms timeout; it
                // stops via the flag when the request resolves — a few
                // undrained deltas are harmless: the final content replaces
                // the accumulation, and the StreamDelta handler ignores
                // deltas after the round ended).
                let active = Arc::new(AtomicBool::new(true));
                self.pump_active = active.clone();
                let active_pump = active;
                let sender_pump = sender.clone();
                glib::timeout_add_local(Duration::from_millis(50), move || {
                    if !active_pump.load(Ordering::Relaxed) {
                        return ControlFlow::Break;
                    }
                    while let Ok(delta) = delta_rx.try_recv() {
                        sender_pump.input(Msg::StreamDelta(delta));
                    }
                    sender_pump.input(Msg::StreamTick);
                    ControlFlow::Continue
                });
            }
            Msg::CopyResponse => {
                // Via the backend clipboard — the same path the
                // automatic write uses; the button is the retry when that
                // write failed (the contract).
                match self.clipboard.write(&self.ai_response) {
                    Ok(()) => {
                        self.set_status(&i18n::msg("Copied to clipboard"), Vec::new());
                    }
                    Err(e) => {
                        eprintln!("[re-gestalt] assistant: copy failed: {e}");
                        re_gestalt::logger::log("warn", &format!("assistant: copy failed: {e}"));
                        self.set_status(&e, Vec::new());
                    }
                }
                self.refresh();
            }
            Msg::ClearResponse => {
                self.show_response = false;
                self.ai_response.clear();
                self.refresh();
            }
            Msg::ModelSelected(idx) => {
                let options = model_options(&self.selected_model, &self.available_models);
                if let Some(m) = options.get(idx).filter(|m| **m != self.selected_model) {
                    self.selected_model = m.clone();
                    // The selection persists (the store's
                    // set_string contract).
                    if let Err(e) = self
                        .store
                        .set_string(re_gestalt::settings::keys::MODEL, &self.selected_model)
                    {
                        eprintln!("[re-gestalt] settings: could not persist model: {e}");
                    }
                    // The select shows the new selection (the programmatic
                    // set re-fires the notify — the equality guard above
                    // makes that a no-op).
                    self.widgets.model_dropdown.set_selected(idx as u32);
                    self.refresh();
                }
            }
            Msg::ModelsLoaded(result) => {
                match result {
                    Ok(models) => {
                        self.available_models = models;
                        self.model_error.clear();
                    }
                    Err(e) => {
                        self.available_models.clear();
                        self.model_error = e.clone();
                        eprintln!("[re-gestalt] assistant: model list: {e}");
                        re_gestalt::logger::log("warn", &format!("assistant: model list: {e}"));
                    }
                }
                self.rebuild_model_select();
                self.refresh();
            }
            Msg::StreamDelta(delta) => {
                if !self.is_processing || delta.is_empty() {
                    return;
                }
                self.stream_chars += delta.chars().count();
                self.ai_response.push_str(&delta);
                // The response card is the single result surface: it fills
                // live (the contract).
                self.show_response = true;
                self.refresh();
            }
            Msg::StreamDone(completion) => {
                self.pump_active.store(false, Ordering::Relaxed);
                self.is_processing = false;
                self.stream_started = None;
                match completion {
                    StreamCompletion::Done(result) => {
                        self.ai_response = result.content.clone();
                        self.show_response = true;
                        self.set_status(
                            &i18n::msg("Copied to clipboard · {stats}"),
                            vec![("stats".to_string(), format_stats(&result))],
                        );
                    }
                    StreamCompletion::ClipboardFailed { result, error } => {
                        // A generated answer means the request itself
                        // succeeded — only the clipboard write failed: the
                        // card keeps the text and the status names the real
                        // failure instead of blaming the provider.
                        self.ai_response = result.content;
                        self.show_response = true;
                        self.set_status(&error, Vec::new());
                    }
                    StreamCompletion::Failed(e) => {
                        eprintln!("[re-gestalt] assistant: request failed: {e}");
                        re_gestalt::logger::log(
                            "error",
                            &format!("assistant: request failed: {e}"),
                        );
                        self.show_response = false;
                        self.set_status(
                            &i18n::msg(
                                "The AI request failed — your text selection is unchanged. Check your API settings (provider, model, URL, key) and try again.",
                            ),
                            Vec::new(),
                        );
                    }
                }
                self.refresh();
            }
            Msg::StreamTick => {
                if !self.is_processing {
                    return;
                }
                if let Some(started) = self.stream_started {
                    let rate = live_rate(self.stream_chars, started.elapsed());
                    if rate > 0 {
                        i18n::label_fmt(
                            &self.widgets.rate_label,
                            "≈ {rate} tok/s",
                            vec![("rate".to_string(), rate.to_string())],
                        );
                        self.widgets.rate_label.set_visible(true);
                    }
                }
            }
            Msg::OpenSaveSheet => self.open_save_sheet(&sender),
            Msg::SavePrompt(name) => {
                // The library call: the sheet is already closed by
                // the button's handler; a failure names itself in the status.
                match prompts::save_prompt(&name, &self.prompt_text) {
                    Ok(id) => eprintln!("[re-gestalt] prompts: saved \"{name}\" ({id})"),
                    Err(e) => {
                        eprintln!("[re-gestalt] prompts: save failed: {e}");
                        self.set_status(&e, Vec::new());
                    }
                }
                self.refresh();
            }
            Msg::OpenSavedSheet => self.open_saved_sheet(&sender),
            Msg::UseSavedPrompt(idx) => {
                if let Some(p) = self.saved_prompts.get(idx) {
                    let text = p.prompt_text.clone();
                    self.prompt_text = text.clone();
                    self.widgets.prompt_input.buffer().set_text(&text);
                    // The buffer change queues PromptTextChanged (the
                    // sensitivity + placeholder sync).
                }
                if let Some(sheet) = self.widgets.saved_sheet.take() {
                    sheet.destroy();
                }
                self.widgets.saved_list = None;
                self.refresh();
                self.focus_prompt();
            }
            Msg::DeleteSavedPrompt(idx) => {
                if let Some(p) = self.saved_prompts.get(idx) {
                    let id = p.id.clone();
                    match prompts::delete_prompt(&id) {
                        Ok(true) => {
                            self.saved_prompts.remove(idx);
                            // Rebuild the open sheet in place (the
                            // delete-in-place contract).
                            if let Some(list) = self.widgets.saved_list.clone() {
                                fill_saved_list(&list, &self.saved_prompts, &sender);
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            eprintln!("[re-gestalt] prompts: delete failed: {e}");
                            self.set_status(&e, Vec::new());
                        }
                    }
                }
                self.refresh();
            }
            Msg::OpenSettings => {
                if let Some(dlg) = self.settings_win.as_ref() {
                    dlg.present(Some(&self.root));
                    return;
                }
                let sender_for_settings = sender.clone();
                let dlg = re_gestalt::settings_win::open(
                    &relm4::main_application(),
                    &self.root,
                    move || sender_for_settings.input(Msg::SettingsChanged),
                );
                self.settings_win = Some(dlg);
            }
            Msg::OpenLogViewer => match self.log_viewer.as_ref() {
                Some(v) => {
                    v.refresh();
                    v.window().present();
                }
                None => {
                    let v = re_gestalt::logger::LogViewer::new(
                        relm4::main_application().upcast_ref::<gtk::Application>(),
                        &self.root,
                    );
                    v.window().present();
                    self.log_viewer = Some(v);
                }
            },
            Msg::OpenEditor => {
                // The in-app switch (NR-46; DEC-0056): the registered
                // entry logic — the onboarding gate first, then the
                // editor window. The tray "Editor" runs the SAME logic
                // (one closure — the two entries cannot drift apart).
                eprintln!("[re-gestalt] assistant: editor switch (header button)");
                request_open_editor();
            }
            Msg::SettingsChanged => {
                self.ai_config = self.store.ai_config();
                self.selected_model = self.ai_config.model.clone();
                self.rebuild_model_select();
                self.refresh();
            }
            Msg::DismissRefusal | Msg::RefusalTimedOut => {
                // Both dismissal paths (button/Escape, the auto-dismiss
                // timer) unify here: the dialog of the current round dies,
                // the pending timer goes with it. The timer's own closure
                // logs the timeout (it knows it is the current round).
                self.dismiss_refusal_dialog();
            }
        }
    }
}

impl App {
    /// The status line as a msgid template + arguments: the model
    /// never stores a half-rendered sentence. A DATA string (an error
    /// text) passes through `tr` unchanged — a msgid miss is identity.
    fn set_status(&mut self, msgid: &str, args: Vec<(String, String)>) {
        self.status_text = msgid.to_string();
        self.status_args = args;
        self.status_visible = true;
    }

    /// Push the model state into the widgets (the single refresh point —
    /// every handler ends here).
    fn refresh(&self) {
        let w = &self.widgets;

        // The capture source note (said out loud above the prompt;
        // the text itself is never shown, so the note is the only attribution).
        match &self.capture_note {
            Some((msgid, args)) => {
                i18n::label_fmt(&w.note_label, msgid, args.clone());
                w.note_label.set_visible(true);
            }
            None => w.note_label.set_visible(false),
        }

        // The input + send.
        w.prompt_input.set_editable(!self.is_processing);
        w.send_button
            .set_sensitive(!self.is_processing && !self.prompt_text.trim().is_empty());
        if self.is_processing {
            i18n::button(&w.send_button, "Sending…");
        } else {
            i18n::button(&w.send_button, "Send");
        }

        // The status + the live rate.
        if self.status_visible && !self.status_text.is_empty() {
            i18n::label_fmt(&w.status_label, &self.status_text, self.status_args.clone());
            w.status_label.set_visible(true);
        } else {
            w.status_label.set_visible(false);
        }
        if !self.is_processing {
            w.rate_label.set_visible(false);
        }

        // The response card.
        w.response_box.set_visible(self.show_response);
        if self.show_response {
            w.response_label.set_label(&self.ai_response);
        }

        // The model select's tooltip (the modelError contract).
        if self.model_error.is_empty() {
            i18n::tooltip(&w.model_dropdown, "Model");
        } else {
            i18n::tooltip_fmt(
                &w.model_dropdown,
                "Models could not be loaded: {error}",
                vec![("error".to_string(), self.model_error.clone())],
            );
        }
    }

    /// Rebuild the model select from the current selection + fetched models
    /// (the `modelOptions`: the selection is always present).
    fn rebuild_model_select(&self) {
        let options = model_options(&self.selected_model, &self.available_models);
        let refs: Vec<&str> = options.iter().map(|s| s.as_str()).collect();
        let list = gtk::StringList::new(&refs);
        self.widgets.model_dropdown.set_model(Some(&list));
        if let Some(idx) = options.iter().position(|m| *m == self.selected_model) {
            self.widgets.model_dropdown.set_selected(idx as u32);
        }
    }

    /// The "cursor straight into the prompt" (the webview needed
    /// retries; the GTK focus request survives the pending map, and the
    /// 150 ms retry is the same insurance the original build uses).
    fn focus_prompt(&self) {
        self.widgets.prompt_input.grab_focus();
        let input = self.widgets.prompt_input.clone();
        glib::timeout_add_local_once(Duration::from_millis(150), move || {
            input.grab_focus();
        });
    }

    /// The refusal dialog: the native dialog carrying the original
    /// card's wording (heading + body). AdwAlertDialog is an AdwDialog (a
    /// GtkWidget, not a GtkWindow — measured 2026-12-16: set_modal/
    /// set_transient_for are the GtkWindow API and don't apply, and
    /// AdwDialog has no "modal" property — present carries the parent).
    /// The dismissal contract carries over from the overlay: the
    /// button and Escape (close_response maps the native close to the
    /// dismiss response — no key controller needed), plus the auto-dismiss
    /// timer (refusals 3 s, errors 5 s — the scheduleAlertDismiss
    /// timing). The window itself stays (UX delta: the original build hid the
    /// window when the alert dismissed; the native window keeps the
    /// assistant usable — insert mode is one keystroke away). A replacement
    /// or a dismissal removes the pending timer first: a stale dialog can
    /// never outlive its trigger.
    fn show_refusal_dialog(&mut self, p: &RefusalPresentation, sender: &ComponentSender<App>) {
        self.dismiss_refusal_dialog(); // bumps the generation: old callbacks go quiet
        let round = self.refusal_gen.get();

        let dlg = adw::AlertDialog::new(None, None);
        i18n::dialog(
            &dlg,
            &p.heading,
            &p.body,
            &[i18n::resp("dismiss", "Dismiss")],
        );
        dlg.set_default_response(Some("dismiss"));
        dlg.set_close_response("dismiss");
        // Measured 2026-12-16: AdwDialog has NO "modal"/"destroy-with-parent"
        // properties (set_property panics: "property 'modal' not found") —
        // the parent relationship + blocking presentation come from
        // present(Some(&root)); the widget is released when the last Rust
        // reference goes (dismiss_refusal_dialog).

        // Every dismissal path (button, Escape via close_response) unifies
        // through the message loop; the timer fires the same message. The
        // None filter means "any response id" (gtk4-rs order: the optional
        // response-id filter comes first, measured 2026-12-16). The
        // generation guard: a programmatic close() ACTIVATES the close
        // response (measured) — the replaced dialog's response must never
        // reach the loop of a newer round (the live test proved the queued
        // DismissRefusal otherwise kills the replacement's dialog).
        let sender_response = sender.clone();
        let round_response = self.refusal_gen.clone();
        dlg.connect_response(None, move |_dlg, response| {
            if round_response.get() != round {
                return;
            }
            eprintln!("[re-gestalt] assistant: refusal dismissed ({response})");
            sender_response.input(Msg::DismissRefusal);
        });
        let seconds = match p.kind {
            RefusalKind::Error => 5,
            RefusalKind::NoText | RefusalKind::ManualCopy => 3,
        };
        let sender_timer = sender.clone();
        let round_timer = self.refusal_gen.clone();
        let timer_slot = self.refusal_timer.clone();
        let source = glib::timeout_add_local_once(Duration::from_secs(seconds), move || {
            // The fired one-shot destroys itself: take the id out of the
            // slot WITHOUT remove() — removing a non-existent source
            // panics (glib 0.22 SourceId::remove, measured 2026-12-16).
            timer_slot.borrow_mut().take();
            if round_timer.get() != round {
                return;
            }
            eprintln!("[re-gestalt] assistant: refusal auto-dismissed (timed out)");
            sender_timer.input(Msg::RefusalTimedOut);
        });

        *self.refusal_timer.borrow_mut() = Some(source);
        self.refusal_dialog = Some(dlg.clone());
        dlg.present(Some(&self.root));
    }

    /// Kills the current refusal dialog + its pending timer (idempotent).
    /// The generation bumps FIRST: the programmatic close() activates the
    /// close response, and the guard keeps that response out of the message
    /// loop (it would otherwise dismiss the NEXT round's dialog). A pending
    /// timer is removed; a fired one already left the slot (its own closure
    /// took it — remove() on a fired source panics, measured).
    fn dismiss_refusal_dialog(&mut self) {
        self.refusal_gen.set(self.refusal_gen.get() + 1);
        if let Some(id) = self.refusal_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(dlg) = self.refusal_dialog.take() {
            dlg.close();
        }
    }

    fn open_save_sheet(&self, sender: &ComponentSender<App>) {
        let sheet = adw::Window::new();
        i18n::window_title(&sheet, "Save Prompt", &[]);
        sheet.set_modal(true);
        sheet.set_transient_for(Some(&self.root));
        sheet.set_default_size(340, 170);

        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
        box_.set_margin_all(16);
        let entry = gtk::Entry::new();
        i18n::placeholder(&entry, "Prompt Name");
        box_.append(&entry);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::new();
        i18n::button(&cancel, "Cancel");
        let save = gtk::Button::new();
        i18n::button(&save, "Save");
        save.add_css_class("suggested-action");
        save.set_sensitive(false);

        let sheet_for_cancel = sheet.clone();
        cancel.connect_clicked(move |_| sheet_for_cancel.destroy());
        // The save action: the name rides the message (the library call runs
        // on the main thread in the handler); the sheet closes on the click
        // either way (the prompt text survives — a failed save names itself
        // in the status and the sheet can be reopened).
        let sender_save = sender.clone();
        let sheet_for_save = sheet.clone();
        let entry_for_save = entry.clone();
        save.connect_clicked(move |_| {
            let name = entry_for_save.text().trim().to_string();
            if !name.is_empty() {
                sender_save.input(Msg::SavePrompt(name));
                sheet_for_save.destroy();
            }
        });

        let save_for_toggle = save.clone();
        entry.connect_changed(move |e| save_for_toggle.set_sensitive(!e.text().trim().is_empty()));

        actions.append(&cancel);
        actions.append(&save);
        box_.append(&actions);
        sheet.set_child(Some(&box_));
        sheet.present();
        entry.grab_focus();
    }

    fn open_saved_sheet(&mut self, sender: &ComponentSender<App>) {
        match prompts::list_prompts(None) {
            Ok(list) => self.saved_prompts = list,
            Err(e) => {
                eprintln!("[re-gestalt] prompts: list failed: {e}");
                return;
            }
        }

        let sheet = adw::Window::new();
        i18n::window_title(&sheet, "Saved Prompts", &[]);
        sheet.set_modal(true);
        sheet.set_transient_for(Some(&self.root));
        sheet.set_default_size(400, 420);

        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
        box_.set_margin_all(16);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scroll.set_vexpand(true);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        list.set_valign(gtk::Align::Start);
        fill_saved_list(&list, &self.saved_prompts, sender);
        scroll.set_child(Some(&list));
        box_.append(&scroll);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let close = gtk::Button::new();
        i18n::button(&close, "Close");
        let sheet_for_close = sheet.clone();
        close.connect_clicked(move |_| sheet_for_close.destroy());
        actions.append(&close);
        box_.append(&actions);

        sheet.set_child(Some(&box_));
        self.widgets.saved_sheet = Some(sheet.clone());
        self.widgets.saved_list = Some(list);
        sheet.present();
    }
}

/// Fill the saved-prompts list (rebuilt in place on delete). The rows are
/// explicit Use/Delete buttons — the `role=button` rows relied on
/// click + keydown handlers; the GTK buttons carry the same contract with
/// keyboard access for free.
fn fill_saved_list(list: &gtk::Box, prompts: &[SavedPrompt], sender: &ComponentSender<App>) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }

    if prompts.is_empty() {
        let empty = gtk::Label::new(None);
        i18n::label(
            &empty,
            "No saved prompts yet. Use the first toolbar icon to save the current prompt.",
        );
        empty.add_css_class("dim-label");
        empty.set_wrap(true);
        list.append(&empty);
        return;
    }

    for (i, p) in prompts.iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let name = gtk::Label::new(Some(&p.name));
        name.set_hexpand(true);
        name.set_xalign(0.0);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let use_button = gtk::Button::new();
        i18n::button(&use_button, "Use");
        let sender_use = sender.clone();
        use_button.connect_clicked(move |_| sender_use.input(Msg::UseSavedPrompt(i)));

        let delete_button = gtk::Button::from_icon_name("user-trash-symbolic");
        i18n::tooltip(&delete_button, "Delete");
        let sender_delete = sender.clone();
        delete_button.connect_clicked(move |_| sender_delete.input(Msg::DeleteSavedPrompt(i)));

        row.append(&name);
        row.append(&use_button);
        row.append(&delete_button);
        list.append(&row);
    }
}

/// Build the assistant UI: the chrome (AdwToolbarView + HeaderBar — the
/// toolbar pattern) and the content (the capture note, the prompt
/// input, the response card, the status bar). The toolbar rides the widget
/// handles — the view! references it as the window's content.
fn build_ui(_root: &adw::ApplicationWindow, sender: &ComponentSender<App>) -> AssistantWidgets {
    // --- The chrome: the HeaderBar carries the prompt-library actions
    // (the toolbar: save + saved prompts; settings/log). pack_end stacks
    // toward the edge: the first pack ends
    // up rightmost, so the saved button is packed first to keep the
    // original left-to-right order (save, saved).
    let header = adw::HeaderBar::new();
    // The editor switch (NR-46; DEC-0056): the in-app way into the
    // editor — the lead position (the editor window's own header leads
    // with its document actions); the tray "Editor" stays the second
    // entry. The tooltip carries the action (the in-app documentation
    // pattern).
    let editor_button = gtk::Button::from_icon_name("document-edit-symbolic");
    i18n::tooltip(&editor_button, "Open the editor");
    header.pack_start(&editor_button);
    let saved_button = gtk::Button::from_icon_name("user-bookmarks-symbolic");
    i18n::tooltip(&saved_button, "Saved prompts");
    let save_button = gtk::Button::from_icon_name("document-save-symbolic");
    i18n::tooltip(&save_button, "Save prompt");
    let settings_button = gtk::Button::from_icon_name("preferences-system-symbolic");
    i18n::tooltip(&settings_button, "Settings");
    header.pack_end(&saved_button);
    header.pack_end(&save_button);
    header.pack_end(&settings_button);

    let sender_editor = sender.clone();
    editor_button.connect_clicked(move |_| sender_editor.input(Msg::OpenEditor));
    let sender_save = sender.clone();
    save_button.connect_clicked(move |_| sender_save.input(Msg::OpenSaveSheet));
    let sender_saved = sender.clone();
    saved_button.connect_clicked(move |_| sender_saved.input(Msg::OpenSavedSheet));
    let sender_settings = sender.clone();
    settings_button.connect_clicked(move |_| sender_settings.input(Msg::OpenSettings));
    let log_button = gtk::Button::from_icon_name("utilities-log-viewer-symbolic");
    i18n::tooltip(&log_button, "Debug Logs");
    header.pack_end(&log_button);
    let sender_logs = sender.clone();
    log_button.connect_clicked(move |_| sender_logs.input(Msg::OpenLogViewer));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);

    // --- The content ---
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_all(16);

    // The capture source note (said out loud above the prompt;
    // the text itself is never shown, so the note is the only attribution).
    let note_label = gtk::Label::new(None);
    note_label.add_css_class("dim-label");
    note_label.set_wrap(true);
    note_label.set_xalign(0.0);
    note_label.set_visible(false);
    content.append(&note_label);

    // The prompt input (the CustomTextarea contract: Enter = send,
    // Shift+Enter = a new line). GTK4's TextView has no placeholder — the
    // overlay label is the idiom (toggled by the buffer's changed signal).
    let prompt_input = gtk::TextView::new();
    prompt_input.set_wrap_mode(gtk::WrapMode::WordChar);
    prompt_input.set_accepts_tab(false);
    prompt_input.set_top_margin(8);
    prompt_input.set_left_margin(8);

    let placeholder = gtk::Label::new(None);
    i18n::label(&placeholder, "What would you like to do...");
    placeholder.add_css_class("dim-label");
    placeholder.set_halign(gtk::Align::Start);
    placeholder.set_valign(gtk::Align::Start);
    placeholder.set_margin_start(10);
    placeholder.set_margin_top(8);

    let prompt_overlay = gtk::Overlay::new();
    prompt_overlay.set_child(Some(&prompt_input));
    prompt_overlay.add_overlay(&placeholder);

    let prompt_scroll = gtk::ScrolledWindow::new();
    prompt_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    prompt_scroll.set_min_content_height(72);
    prompt_scroll.set_child(Some(&prompt_overlay));
    content.append(&prompt_scroll);

    // Enter = send, Shift+Enter = a new line (the key-pressed handler runs
    // before the TextView's default handling: Stop inhibits the newline).
    // The keyvals resolve once here — gdk4 0.11 keeps the constants module
    // private (measured 2026-12-16), from_name maps the names at build time.
    let sender_enter = sender.clone();
    let enter_return = gtk::gdk::Key::from_name("Return");
    let enter_keypad = gtk::gdk::Key::from_name("KP_Enter");
    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed(move |_ctrl, key, _code, state| {
        let is_enter =
            enter_return.is_some_and(|k| k == key) || enter_keypad.is_some_and(|k| k == key);
        let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
        if is_enter && !shift {
            sender_enter.input(Msg::Send);
            Propagation::Stop
        } else {
            Propagation::Proceed
        }
    });
    prompt_input.add_controller(key_controller);

    // The buffer: the Send sensitivity + the placeholder sync.
    let sender_buffer = sender.clone();
    prompt_input.buffer().connect_changed(move |_| {
        sender_buffer.input(Msg::PromptTextChanged);
    });

    // The response card (the single result surface: it fills live).
    let response_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    response_box.set_visible(false);
    let response_heading = gtk::Label::new(None);
    i18n::label(&response_heading, "Response:");
    response_heading.add_css_class("dim-label");
    response_heading.set_xalign(0.0);
    response_box.append(&response_heading);
    let response_scroll = gtk::ScrolledWindow::new();
    response_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    response_scroll.set_min_content_height(72);
    response_scroll.set_max_content_height(220);
    let response_label = gtk::Label::new(None);
    response_label.set_wrap(true);
    response_label.set_xalign(0.0);
    response_label.set_yalign(0.0);
    response_label.set_selectable(true);
    response_scroll.set_child(Some(&response_label));
    response_box.append(&response_scroll);
    let response_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    response_actions.set_halign(gtk::Align::End);
    let clear_button = gtk::Button::new();
    i18n::button(&clear_button, "Clear");
    let sender_clear = sender.clone();
    clear_button.connect_clicked(move |_| sender_clear.input(Msg::ClearResponse));
    let copy_button = gtk::Button::new();
    i18n::button(&copy_button, "Copy Response");
    copy_button.add_css_class("suggested-action");
    let sender_copy = sender.clone();
    copy_button.connect_clicked(move |_| sender_copy.input(Msg::CopyResponse));
    response_actions.append(&clear_button);
    response_actions.append(&copy_button);
    response_box.append(&response_actions);
    content.append(&response_box);

    // The status bar: status · live rate · model select · send.
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let status_label = gtk::Label::new(None);
    status_label.add_css_class("dim-label");
    status_label.set_hexpand(true);
    status_label.set_xalign(0.0);
    status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status_label.set_visible(false);
    let rate_label = gtk::Label::new(None);
    rate_label.add_css_class("dim-label");
    rate_label.set_visible(false);
    i18n::tooltip(
        &rate_label,
        "Live output speed while the response streams (≈4 chars per token)",
    );
    let model_dropdown = gtk::DropDown::from_strings(&[]);
    i18n::tooltip(&model_dropdown, "Model");
    let sender_model = sender.clone();
    model_dropdown.connect_selected_notify(move |dd| {
        sender_model.input(Msg::ModelSelected(dd.selected() as usize));
    });
    let send_button = gtk::Button::new();
    i18n::button(&send_button, "Send");
    send_button.add_css_class("suggested-action");
    let sender_send = sender.clone();
    send_button.connect_clicked(move |_| sender_send.input(Msg::Send));
    footer.append(&status_label);
    footer.append(&rate_label);
    footer.append(&model_dropdown);
    footer.append(&send_button);
    content.append(&footer);

    toolbar.set_content(Some(&content));

    AssistantWidgets {
        toolbar,
        prompt_input,
        placeholder,
        send_button,
        status_label,
        rate_label,
        model_dropdown,
        note_label,
        response_box,
        response_label,
        saved_sheet: None,
        saved_list: None,
    }
}

// ---------------------------------------------------------------------------
// The interim settings store
// ---------------------------------------------------------------------------

/// The first-run gate (`first_run_completed`
/// unset). The store is GSettings when the app's embedded schema
/// resolves (dconf behind it), the interim JSON file otherwise — the
/// store answers either way, and "unset" is a first run on both.
fn needs_onboarding() -> bool {
    let store = re_gestalt::settings::Store::open();
    store.bool(re_gestalt::settings::keys::FIRST_RUN_COMPLETED) != Some(true)
}

// ---------------------------------------------------------------------------
// The assistant→editor switch (NR-46; DEC-0056) — the bin-side bridge
// ---------------------------------------------------------------------------

/// The editor-entry decision (pure): the first run routes to onboarding,
/// every other entry opens the editor window — the contract every entry
/// point respects (pinned by the tests below).
enum EditorEntry {
    Onboarding,
    Editor,
}

fn editor_entry(needs_onboarding: bool) -> EditorEntry {
    if needs_onboarding {
        EditorEntry::Onboarding
    } else {
        EditorEntry::Editor
    }
}

type OpenEditorFn = Rc<dyn Fn()>;

thread_local! {
    /// The registered editor-entry closure: main() wires it at startup
    /// with the EditorState + the onboarding gate. The assistant
    /// component cannot reach main()'s state, so ONE closure is the
    /// bridge — the mirror of DEC-0054's editor→assistant shape.
    static OPEN_EDITOR: RefCell<Option<OpenEditorFn>> = RefCell::new(None);
}

/// Register the editor entry (main(), at startup — before any window).
fn set_open_editor(f: impl Fn() + 'static) {
    let g: OpenEditorFn = Rc::new(f);
    OPEN_EDITOR.with(|slot| *slot.borrow_mut() = Some(g));
}

/// Request the editor entry — the assistant header button and the tray
/// drain both run it (NR-46: ONE logic, two entries). No registration:
/// an honest probe — main() always registers at startup.
fn request_open_editor() {
    let f = OPEN_EDITOR.with(|slot| slot.borrow().clone());
    match f {
        Some(f) => f(),
        None => eprintln!("[re-gestalt] assistant: editor switch: no entry registered"),
    }
}

/// Completes the first run (`first_run_completed` set to true),
/// persisted + logged. A failure is never fatal (the contract: a
/// rejected hide must not leave the window stuck silently):
/// the window still closes, and the next launch simply shows onboarding
/// again. The log names the backend — the store choice is visible.
fn complete_first_run_logged() {
    let store = re_gestalt::settings::Store::open();
    match store.set_bool(re_gestalt::settings::keys::FIRST_RUN_COMPLETED, true) {
        Ok(()) => eprintln!(
            "[re-gestalt] onboarding: first run completed (store: {})",
            store.backend_name()
        ),
        Err(e) => eprintln!(
            "[re-gestalt] onboarding: could not persist first-run: {e} — it will show again on the next launch"
        ),
    }
}

// ---------------------------------------------------------------------------
// The onboarding window
// ---------------------------------------------------------------------------

/// One "how it works" step: a number and a wrapping text label.
fn step_row(num: &str, text: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let n = gtk::Label::new(Some(num));
    n.set_width_chars(2);
    n.set_xalign(1.0);
    n.set_valign(gtk::Align::Start);
    let t = gtk::Label::new(None);
    i18n::label(&t, text); // the step copy is registered -> live switch
    t.set_wrap(true);
    t.set_xalign(0.0);
    t.set_selectable(true);
    row.append(&n);
    row.append(&t);
    row
}

/// Builds the onboarding content (the Linux/GNOME flow — there is
/// no per-app permission to grant; the view is the three-step "how it works"
/// card). UX delta to the original build: step 1 shows the binary path
/// inline (selectable) instead of pointing at Settings → General.
fn build_onboarding_content(win: &adw::ApplicationWindow) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
    box_.set_margin_all(24);

    let heading = gtk::Label::new(None);
    i18n::label(&heading, "Welcome to re.gestalt");
    heading.add_css_class("title-4");
    heading.set_halign(gtk::Align::Start);
    heading.set_wrap(true);
    heading.set_xalign(0.0);
    box_.append(&heading);

    let subtitle = gtk::Label::new(None);
    i18n::label(&subtitle, "Three steps — first, create your shortcut:");
    subtitle.set_halign(gtk::Align::Start);
    subtitle.set_wrap(true);
    subtitle.set_xalign(0.0);
    box_.append(&subtitle);

    // Step 1: the shortcut command — the binary path inline.
    let step1 = gtk::Box::new(gtk::Orientation::Vertical, 4);
    step1.append(&step_row(
        "1.",
        "Create a GNOME custom shortcut (Settings → Keyboard → Custom Shortcuts) with its Command set to:",
    ));
    let path_text = match std::env::current_exe() {
        Ok(exe) => exe.display().to_string(),
        Err(_) => i18n::tr("the re-gestalt binary"),
    };
    let path_label = gtk::Label::new(Some(&path_text));
    path_label.add_css_class("monospace");
    path_label.set_selectable(true);
    path_label.set_wrap(true);
    path_label.set_xalign(0.0);
    path_label.set_halign(gtk::Align::Start);
    path_label.set_margin_start(24);
    step1.append(&path_label);
    box_.append(&step1);

    box_.append(&step_row(
        "2.",
        "Select text in any application and copy it (Ctrl+C).",
    ));
    box_.append(&step_row(
        "3.",
        "Press your shortcut to open the prompt, type your request, press Enter — the answer goes to your clipboard; paste it where you need it.",
    ));

    let tray_note = gtk::Label::new(None);
    i18n::label(
        &tray_note,
        "The tray icon needs the \"AppIndicator Support\" GNOME extension — the shortcut works even without it.",
    );
    tray_note.add_css_class("dim-label");
    tray_note.set_wrap(true);
    tray_note.set_xalign(0.0);
    box_.append(&tray_note);

    // "Get started" — the primary action: complete the first run and
    // hide (never destroy).
    let button = gtk::Button::new();
    i18n::button(&button, "Get started");
    button.add_css_class("suggested-action");
    button.set_halign(gtk::Align::End);
    let win_for_button = win.clone();
    button.connect_clicked(move |_| {
        complete_first_run_logged();
        win_for_button.hide();
    });
    box_.append(&button);

    let hint = gtk::Label::new(None);
    i18n::label(&hint, "This window appears only on the first run.");
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    box_.append(&hint);

    box_
}

/// Creates the onboarding window (once) and presents it. The window is kept
/// alive by the application (`add_window`) and by the caller's state, so a
/// later tray "Open" re-presents the same instance — the contract:
/// hidden on close, never destroyed, shown again later without a reload.
fn show_onboarding(app: &gtk::Application, state: &Rc<RefCell<Option<adw::ApplicationWindow>>>) {
    let mut borrow = state.borrow_mut();
    if borrow.is_none() {
        let win = adw::ApplicationWindow::builder()
            .application(app)
            .default_width(460)
            .default_height(520)
            .build();
        i18n::window_title(&win, "Welcome to re.gestalt", &[]);

        let content = build_onboarding_content(&win);
        win.set_content(Some(&content));

        // Closing (×) completes the first run too — the contract: the
        // user dismissing the window is the completion signal (there is no
        // permission to wait for on GNOME). Stop prevents the
        // default destroy: the window is hidden, not destroyed.
        win.connect_close_request(|w| {
            complete_first_run_logged();
            w.hide();
            Propagation::Stop
        });

        app.add_window(&win);
        *borrow = Some(win);
    }
    let win = borrow.as_ref().expect("onboarding window just created");
    win.present();
    eprintln!("[re-gestalt] onboarding: shown (first run)");
    re_gestalt::logger::log("info", "onboarding: shown (first run)");
}

/// Autostart callers can opt out of opening a window on startup — the
/// original contract (`--background`). A startup policy, read
/// from the process args, not a GOption: the trigger never passes flags.
fn is_background_launch(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--background")
}

/// A tray menu action, bridged from the ksni service (a tokio worker thread)
/// to the GTK main thread.
#[derive(Debug)]
enum TrayCmd {
    Open,
    Editor,
    Quit,
}

/// Keep-alive for the tray (the contract: the TrayIcon lives in a
/// static). Dropping the Handle would unregister the item.
static TRAY_HANDLE: OnceLock<ksni::Handle<TrayItem>> = OnceLock::new();

struct TrayItem {
    tx: MpscSender<TrayCmd>,
}

impl ksni::Tray for TrayItem {
    fn id(&self) -> String {
        "re-gestalt".into()
    }

    fn icon_name(&self) -> String {
        // The themed icon name; the icon file ships with the packaging.
        // Until then a watcher without the icon shows its fallback.
        "re-gestalt".into()
    }

    fn title(&self) -> String {
        "re.gestalt".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        // The activate callbacks receive the tray as `this: &mut Self` (the
        // ksni contract) and hand work to the main thread via the channel —
        // never blocking here (the menu would freeze).
        vec![
            StandardItem {
                label: i18n::tr("Open re.gestalt"),
                activate: Box::new(|this: &mut Self| {
                    this.tx.send(TrayCmd::Open).ok();
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: i18n::tr("Editor"),
                // The "editor" item opens the editor mode of the
                // main window. Natively it is its own window: the
                // tray drain opens/presents it (the first run still routes
                // to onboarding).
                activate: Box::new(|this: &mut Self| {
                    this.tx.send(TrayCmd::Editor).ok();
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: i18n::tr("Quit"),
                icon_name: "application-exit".into(),
                activate: Box::new(|this: &mut Self| {
                    this.tx.send(TrayCmd::Quit).ok();
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Run the explicit headless boundary before the panic hook, clipboard,
/// settings store or RelmApplication is initialized. The return code is kept
/// here so tests can exercise the process contract without starting GTK.
fn run_headless(args: &[String]) -> i32 {
    let command = match re_gestalt::cli::parse_headless_args(args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("re-gestalt: {error}");
            return 1;
        }
    };
    let re_gestalt::cli::CliCommand::Run(options) = command else {
        print!("{}", re_gestalt::cli::HELP);
        return 0;
    };
    let input = match re_gestalt::cli::read_stdin() {
        Ok(input) => input,
        Err(error) => {
            eprintln!("re-gestalt: {error}");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("re-gestalt: cannot start headless runtime: {error}");
            return 1;
        }
    };
    let content = match runtime.block_on(re_gestalt::cli::run(&options, input)) {
        Ok(content) if !content.trim().is_empty() => content,
        Ok(_) => {
            eprintln!("re-gestalt: the model returned empty text");
            return 1;
        }
        Err(error) => {
            eprintln!("re-gestalt: {error}");
            return 1;
        }
    };
    let output = match options.output {
        re_gestalt::cli::OutputTarget::Stdout => {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(re_gestalt::cli::stdout_text(&content).as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|error| format!("Cannot write stdout: {error}"))
        }
        re_gestalt::cli::OutputTarget::Clipboard => {
            // This is the only clipboard initialization in headless mode, and
            // it happens only after an explicit --output clipboard choice and
            // a successful model round.
            capture::Clipboard::new().write(&content)
        }
    };
    if let Err(error) = output {
        eprintln!("re-gestalt: {error}");
        return 1;
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--headless") {
        let code = run_headless(&args[1..]);
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }

    // A panic must leave a trace in debug_log.json (the original
    // crash-diagnostics contract) — installed before anything can fail.
    re_gestalt::logger::init_panic_hook();

    // --background is a startup policy, not a GOption: gio rejects options it
    // does not know (measured 2026-12-15: "Unbekannte Option --background"),
    // and the trigger never passes flags. Read the flag from the process args,
    // then filter it out before gio parses the rest.
    let background = is_background_launch(&args);
    let gio_args: Vec<String> = args
        .into_iter()
        .filter(|arg| arg != "--background")
        .collect();

    // The clipboard + the freshness baseline. Seeded at startup: the
    // baseline is the clipboard as it stands, so a trigger refuses a value
    // that did not change since then instead of guessing. A failed seed
    // leaves the baseline unknown — the conservative direction: the first
    // trigger asks for a copy. The read is bounded (250 ms cap) — a hung
    // clipboard never blocks the startup. Arc: the AI task writes the
    // answer through the SAME baseline — the answer can never come back
    // as the next "selection".
    let clipboard = Arc::new(capture::Clipboard::new());
    clipboard.seed_baseline();

    // The catalog language is resolved from the `language` setting
    // (GSettings; "system" follows the C/POSIX env) BEFORE the
    // first window is built. A JSON-fallback store cannot be watched —
    // there the locale follows the next start (documented).
    {
        let store = re_gestalt::settings::Store::open();
        let setting = store
            .string(re_gestalt::settings::keys::LANGUAGE)
            .unwrap_or_else(|| "system".to_string());
        i18n::set_locale(&i18n::resolve_locale(&setting));
    }

    // The trigger-capture handoff — every assistant activation stores
    // its capture outcome here; the App component drains it on activate.
    // Onboarding/Suppressed activations clear it: a stale outcome
    // can never leak into a later round.
    let trigger_capture: Rc<RefCell<Option<CaptureOutcome>>> = Rc::new(RefCell::new(None));

    // visible_on_activate(false): relm4's built-in activate handler must not
    // decide visibility — --background suppresses the STARTUP activation
    // only, while every later activation (a forwarded trigger) shows the
    // window. Our handler below owns that policy.
    let app = RelmApp::new("com.gestalt.re")
        .visible_on_activate(false)
        .with_args(gio_args);

    let activate_count = Rc::new(Cell::new(0usize));
    let onboarding_state: Rc<RefCell<Option<adw::ApplicationWindow>>> = Rc::new(RefCell::new(None));
    // The editor window state (created on the first tray "Editor",
    // then re-presented — hidden on close, never destroyed). The activate
    // handler needs it to exclude the editor window from the assistant
    // search; the tray drain opens it.
    let editor_state: EditorState = Rc::new(RefCell::new(None));
    let editor_state_for_activate = editor_state.clone();
    // The assistant→editor switch (NR-46; DEC-0056): ONE entry logic —
    // the onboarding gate first (every entry point respects it), then
    // the editor window. The tray drain and the assistant header button
    // both run it through the registered closure.
    let editor_state_for_switch = editor_state.clone();
    set_open_editor(move || match editor_entry(needs_onboarding()) {
        EditorEntry::Onboarding => relm4::main_application().activate(),
        EditorEntry::Editor => {
            editor_win::open_editor(&relm4::main_application(), &editor_state_for_switch)
        }
    });
    let gtk_app = relm4::main_application();
    // The live locale switch — the GSettings `language` key drives
    // it (the settings UI and `gsettings set` both reach the running
    // app): re-resolve, then re-apply every registered widget string.
    {
        let store = re_gestalt::settings::Store::open();
        let app_for_locale = gtk_app.clone();
        store.watch_string(re_gestalt::settings::keys::LANGUAGE, move |value| {
            i18n::set_locale(&i18n::resolve_locale(value));
            i18n::retranslate_all(&app_for_locale);
            eprintln!("[re-gestalt] i18n: locale switched (language={value})");
            re_gestalt::logger::log("info", &format!("i18n: locale switched (language={value})"));
        });
    }
    let capture_clipboard = clipboard.clone();
    // The closure borrows the same RefCell the component drains:
    // the Rc clone shares the state — the handler stores, the component
    // takes.
    let trigger_for_handler = trigger_capture.clone();
    gtk_app.connect_activate(move |app| {
        let count = activate_count.get() + 1;
        activate_count.set(count);

        match activate_policy(background, count, needs_onboarding()) {
            ActivatePolicy::Onboarding => {
                // The contract (show_at_startup / show_for_dock_click /
                // show_editor): the first run always shows onboarding — even a
                // --background launch, and the tray Open/Editor paths route
                // here via activate().
                *trigger_for_handler.borrow_mut() = None;
                show_onboarding(app, &onboarding_state);
            }
            ActivatePolicy::Suppressed => {
                // The hidden-autostart launch: the window stays mapped-hidden.
                *trigger_for_handler.borrow_mut() = None;
                eprintln!("[re-gestalt] activate #{count}: suppressed (--background startup)");
            }
            ActivatePolicy::Assistant => {
                // Capture on the trigger — the user's own copy is the
                // input. The bounded read (250 ms cap) keeps this off the UI
                // for at most that long. Every outcome keeps its own log line
                // ("nothing marked" vs "the clipboard proved nothing" vs "the
                // user's copy is the next step").
                let outcome = capture_clipboard.capture();
                let (log_line, result) = capture::capture_log_and_result(outcome.clone());
                if result.is_ok() {
                    eprintln!("[re-gestalt] capture: {log_line}");
                    re_gestalt::logger::log("info", &format!("capture: {log_line}"));
                } else {
                    eprintln!("[re-gestalt] capture WARNING: {log_line}");
                    re_gestalt::logger::log("warn", &format!("capture: {log_line}"));
                }
                *trigger_for_handler.borrow_mut() = Some(outcome);

                // The assistant window — every app window except the
                // onboarding one and the editor one (both are app
                // windows now). Not active_window(): that is "the most
                // recently focused window within the application" (GTK4
                // docs, measured 2026-12-15), so after a first-run
                // dismissal it would hand back the hidden onboarding
                // window and the trigger would re-show onboarding instead
                // of the assistant.
                let onboarding = onboarding_state.borrow().clone();
                let editor = editor_win::editor_window(&editor_state_for_activate);
                let target = app.windows().into_iter().find(|w| {
                    onboarding.as_ref().is_none_or(|o| w != o)
                        && editor.as_ref().is_none_or(|e| w != e)
                });
                if let Some(window) = target {
                    // present(): show + raise + focus — the trigger
                    // UX ("window shown + focused"), not just mapped-visible.
                    window.present();
                    eprintln!("[re-gestalt] activate #{count}: assistant window shown (background={background})");
                } else {
                    // The lesson: the log must reflect reality — an
                    // earlier version logged "window shown" unconditionally.
                    eprintln!("[re-gestalt] activate #{count}: WARNING: no assistant window to present");
                }
            }
        }
    });

    // The tray service runs on relm4's tokio runtime (relm4::spawn). Its
    // callbacks fire on runtime worker threads — GTK calls are not thread-
    // safe — so every action crosses an mpsc channel that a glib timeout
    // drains on the main thread. 100 ms is imperceptible for a tray click.
    //
    // Registration retries every 30 s: the autostart launch races the shell's
    // SNI watcher (the app can start before the watcher registers), and the
    // tray must come alive when the watcher appears — not die for the whole
    // session on a startup-timing error.
    let (tx, rx) = mpsc::channel::<TrayCmd>();
    relm4::spawn(async move {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let tray = TrayItem { tx: tx.clone() };
            match tray.spawn().await {
                Ok(handle) => {
                    TRAY_HANDLE.set(handle).ok();
                    eprintln!(
                        "[re-gestalt] tray: registered with the SNI watcher (attempt {attempt})"
                    );
                    break;
                }
                Err(e) if attempt == 1 => {
                    // The contract: a missing tray is logged, never
                    // fatal (lib.rs "Tray unavailable").
                    eprintln!(
                        "[re-gestalt] tray: unavailable: {e} — retrying every 30 s (the watcher appears with the shell)"
                    );
                    re_gestalt::logger::log(
                        "warn",
                        &format!("tray: unavailable: {e} — retrying every 30 s"),
                    );
                }
                Err(_) => {} // later attempts stay quiet until they succeed
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });

    glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                TrayCmd::Open => {
                    relm4::main_application().activate();
                }
                TrayCmd::Editor => {
                    // The editor window — its own surface, no capture
                    // (the assistant keeps the trigger path). The entry
                    // logic (onboarding gate + open) is the registered
                    // switch (NR-46: tray and header button run ONE
                    // logic — they cannot drift apart).
                    request_open_editor();
                }
                TrayCmd::Quit => relm4::main_application().quit(),
            }
        }
        ControlFlow::Continue
    });

    app.run::<App>((trigger_capture, clipboard));
}

#[cfg(test)]
mod tests {
    use super::*;
    use re_gestalt::settings::{complete_first_run_at, needs_onboarding_at};
    use std::path::{Path, PathBuf};

    /// A unique, cleaned-up store path per test (the suite runs in parallel).
    fn test_store(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("re-gestalt-main-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn needs_onboarding_missing_file() {
        let path = test_store("missing");
        assert!(needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn needs_onboarding_corrupt_file() {
        // A file that cannot be parsed counts as a first run: the safe
        // default re-shows onboarding rather than skipping it.
        let path = test_store("corrupt");
        std::fs::write(&path, "{not json").unwrap();
        assert!(needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn needs_onboarding_explicit_false() {
        let path = test_store("explicit-false");
        std::fs::write(&path, r#"{"first_run_completed": false}"#).unwrap();
        assert!(needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn needs_onboarding_completed() {
        let path = test_store("done");
        std::fs::write(&path, r#"{"first_run_completed": true}"#).unwrap();
        assert!(!needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn the_first_run_editor_entry_routes_to_onboarding() {
        // NR-46: every entry point respects the first-run gate.
        assert!(matches!(editor_entry(true), EditorEntry::Onboarding));
    }

    #[test]
    fn every_other_editor_entry_opens_the_editor() {
        assert!(matches!(editor_entry(false), EditorEntry::Editor));
    }

    #[test]
    fn complete_first_run_writes_true() {
        let path = test_store("write");
        complete_first_run_at(&path).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["first_run_completed"], serde_json::Value::Bool(true));
        assert!(!needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn complete_first_run_is_idempotent() {
        let path = test_store("idem");
        complete_first_run_at(&path).unwrap();
        complete_first_run_at(&path).unwrap();
        assert!(!needs_onboarding_at(&path));
        cleanup(&path);
    }

    #[test]
    fn complete_first_run_preserves_other_keys() {
        // The merge contract: a future key added before the store
        // migration must not be wiped by completing the first run.
        let path = test_store("merge");
        std::fs::write(&path, r#"{"model": "gpt-4o"}"#).unwrap();
        complete_first_run_at(&path).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["model"], serde_json::Value::String("gpt-4o".into()));
        assert_eq!(value["first_run_completed"], serde_json::Value::Bool(true));
        cleanup(&path);
    }

    #[test]
    fn complete_first_run_overwrites_corrupt_file() {
        let path = test_store("recover");
        std::fs::write(&path, "{not json").unwrap();
        complete_first_run_at(&path).unwrap();
        assert!(!needs_onboarding_at(&path));
        cleanup(&path);
    }

    // --- The activate policy (the trigger contract, pure) ---

    #[test]
    fn first_run_shows_onboarding_even_in_background() {
        // The contract: the first run ALWAYS shows onboarding —
        // even a --background launch.
        assert_eq!(activate_policy(true, 1, true), ActivatePolicy::Onboarding);
        assert_eq!(activate_policy(false, 1, true), ActivatePolicy::Onboarding);
    }

    #[test]
    fn background_startup_is_suppressed() {
        // The hidden-autostart launch: the window stays mapped-hidden.
        assert_eq!(activate_policy(true, 1, false), ActivatePolicy::Suppressed);
    }

    #[test]
    fn forwarded_trigger_on_a_background_instance_shows_the_assistant() {
        // The trigger path: the shortcut launches the binary a
        // second time; GApplication forwards Activate to the running
        // instance — the second activation of the --background instance shows
        // the window and captures.
        assert_eq!(activate_policy(true, 2, false), ActivatePolicy::Assistant);
    }

    #[test]
    fn a_plain_launch_shows_the_assistant_when_not_first_run() {
        assert_eq!(activate_policy(false, 1, false), ActivatePolicy::Assistant);
    }

    #[test]
    fn every_later_activation_is_a_trigger() {
        // Repeated shortcut presses (or tray Open/Editor) each show +
        // capture — the policy never re-suppresses.
        assert_eq!(activate_policy(true, 3, false), ActivatePolicy::Assistant);
        assert_eq!(activate_policy(false, 5, false), ActivatePolicy::Assistant);
    }

    // --- The pure UI contracts ---

    #[test]
    fn capture_text_extracts_the_successful_outcomes() {
        assert_eq!(
            capture_text(&CaptureOutcome::Selected("abc".into())),
            Some("abc".to_string())
        );
        assert_eq!(
            capture_text(&CaptureOutcome::SelectedManual("xyz".into())),
            Some("xyz".to_string())
        );
        assert_eq!(capture_text(&CaptureOutcome::None), None);
        assert_eq!(capture_text(&CaptureOutcome::FreshnessUnconfirmed), None);
        assert_eq!(capture_text(&CaptureOutcome::ManualCopyRequired), None);
        assert_eq!(capture_text(&CaptureOutcome::Failed("boom".into())), None);
    }

    #[test]
    fn refusal_presentations_map_every_outcome() {
        // The mapping: both "nothing marked" refusals share
        // the same actionable answer (kind NoText); manual-copy-required is
        // its own card (a state, not a failure); an
        // infrastructure failure names itself (kind Error).
        let p = refusal_presentation(&CaptureOutcome::None).unwrap();
        assert_eq!(p.kind, RefusalKind::NoText);
        assert_eq!(p.heading, "No text selection detected.");
        assert!(p.body.contains("Ctrl+C"));
        assert_eq!(
            refusal_presentation(&CaptureOutcome::FreshnessUnconfirmed)
                .unwrap()
                .kind,
            RefusalKind::NoText
        );
        let p = refusal_presentation(&CaptureOutcome::ManualCopyRequired).unwrap();
        assert_eq!(p.kind, RefusalKind::ManualCopy);
        assert_eq!(p.heading, "Copy the text yourself first.");
        let p = refusal_presentation(&CaptureOutcome::Failed("permission denied".into())).unwrap();
        assert_eq!(p.kind, RefusalKind::Error);
        assert_eq!(p.body, "permission denied");
        // A successful capture refuses nothing.
        assert_eq!(
            refusal_presentation(&CaptureOutcome::Selected("t".into())),
            None
        );
        assert_eq!(
            refusal_presentation(&CaptureOutcome::SelectedManual("t".into())),
            None
        );
    }

    #[test]
    fn refusal_kinds_are_distinct() {
        // The kinds drive the auto-dismiss timing (refusals 3 s, errors 5 s
        // — the scheduleAlertDismiss contract) and must not collapse.
        assert_ne!(RefusalKind::NoText, RefusalKind::ManualCopy);
        assert_ne!(RefusalKind::ManualCopy, RefusalKind::Error);
    }

    #[test]
    fn capture_note_names_the_user_copy() {
        // The source is said out loud — and the native note drops
        // the string's macOS clause (single platform).
        let (msgid, args) =
            capture_note(&CaptureOutcome::SelectedManual("hello".into())).expect("the note exists");
        let args: Vec<(&str, &str)> = args.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            i18n::t_fmt(&msgid, &args),
            "From your clipboard (5 characters)"
        );
        assert_eq!(capture_note(&CaptureOutcome::Selected("x".into())), None);
        assert_eq!(capture_note(&CaptureOutcome::None), None);
    }

    #[test]
    fn format_stats_shows_elapsed_and_rate() {
        let result = PromptResult {
            content: String::new(),
            elapsed_ms: 2400,
            prompt_tokens: Some(10),
            completion_tokens: Some(29),
        };
        assert_eq!(format_stats(&result), "2.4 s · 12 tok/s");
        // No usage reporting → the elapsed time only.
        let no_usage = PromptResult {
            completion_tokens: None,
            ..result.clone()
        };
        assert_eq!(format_stats(&no_usage), "2.4 s");
        // A zero completion count is not a rate.
        let zero = PromptResult {
            completion_tokens: Some(0),
            ..result
        };
        assert_eq!(format_stats(&zero), "2.4 s");
    }

    #[test]
    fn model_options_keep_the_selection_and_dedup() {
        let available = vec![
            "gpt-4o".to_string(),
            "gpt-4o-mini".to_string(),
            "gpt-4o".to_string(), // a provider duplicate
        ];
        // The selection is always first + present (the modelOptions).
        assert_eq!(
            model_options("gpt-4o", &available),
            vec!["gpt-4o", "gpt-4o-mini"]
        );
        // A selection outside the fetched list stays present.
        assert_eq!(
            model_options("custom-model", &available),
            vec!["custom-model", "gpt-4o", "gpt-4o-mini"]
        );
        // No fetch (the interim config has no key until the settings migrate).
        assert_eq!(model_options("gpt-4o-mini", &[]), vec!["gpt-4o-mini"]);
    }

    #[test]
    fn assistant_question_routing_preserves_the_header_fallback() {
        let config = AIConfig {
            model: "stored-model".to_string(),
            ..AIConfig::default()
        };
        let mut routing = re_gestalt::model_routing::ModelRouting::default();
        assert_eq!(
            assistant_request_config(&config, "header-model", &routing).model,
            "header-model"
        );
        routing
            .set(
                re_gestalt::model_routing::WorkflowStep::Question,
                "question-model",
            )
            .unwrap();
        let resolved = assistant_request_config(&config, "header-model", &routing);
        assert_eq!(resolved.model, "question-model");
        assert_eq!(resolved.api_endpoint, config.api_endpoint);
        assert_eq!(resolved.api_key, config.api_key);
    }

    #[test]
    fn live_rate_guards_the_first_50ms() {
        // ≈4 chars per token (the heuristic).
        assert_eq!(live_rate(400, Duration::from_millis(1000)), 100);
        // Below the guard the rate is not shown.
        assert_eq!(live_rate(400, Duration::from_millis(10)), 0);
        assert_eq!(live_rate(0, Duration::from_millis(1000)), 0);
    }
}
