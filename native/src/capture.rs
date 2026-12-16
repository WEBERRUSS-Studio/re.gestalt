// capture.rs — clipboard capture + the freshness baseline.
//
// The user's own copy is the Linux input: a non-empty clipboard result
// proven fresh against what this app last consumed or wrote. No selection
// and unproven freshness are explicit, non-AI outcomes — never a silent
// fallback, never stale content sent to the AI.
//
// Library shape: `Clipboard` owns the arboard access + the baseline, and
// the outcome→(log, error-code) mapping is a pure function. Wiring
// (baseline seeding at startup, capture on the trigger) lands later;
// the refusal wording lands later. Logging is eprintln! until the debug
// logger routes it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

// ---------------------------------------------------------------------------
// The typed trigger-time copy outcomes
// ---------------------------------------------------------------------------

/// The outcome of a capture attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    /// Text was captured (a selection exists).
    Selected(String),
    /// Text was captured from the user's own copy (the Linux capture path:
    /// the clipboard changed since the app last used it).
    SelectedManual(String),
    /// The confirmed copy result is empty: the target has no selection.
    None,
    /// A copy was attempted but the clipboard did not prove a fresh text
    /// result, so stale clipboard content is never sent to the AI.
    FreshnessUnconfirmed,
    /// No copy could be proven for this trigger — the clipboard did not
    /// change since the app last consumed or wrote it. The user's own Copy
    /// is the way in: copy the marked text, then trigger again.
    ManualCopyRequired,
    /// Capture infrastructure failed (permission, clipboard).
    Failed(String),
}

impl CaptureOutcome {
    /// Maps a proven fresh clipboard value onto a capture outcome.
    pub fn from_fresh(result: Result<Option<String>, impl std::fmt::Display>) -> Self {
        match result {
            Ok(Some(text)) if text.is_empty() => Self::None,
            Ok(Some(text)) => Self::Selected(text),
            Ok(None) => Self::FreshnessUnconfirmed,
            Err(e) => Self::Failed(e.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded synchronous reads
// ---------------------------------------------------------------------------

/// At most this many concurrent read workers (stuck or not). Beyond the
/// cap a read is refused instead of spawning another thread that a hung
/// native call would never finish.
const MAX_WORKERS: usize = 2;

/// Bound synchronous external reads without accumulating stuck workers.
/// A timed-out native call cannot be cancelled, so a worker abandoned by
/// a timeout keeps running until the native call returns — but it no
/// longer blocks subsequent reads for the whole process: admission is
/// capped by a worker counter instead of a busy boolean, and a read
/// refused at the cap logs a one-shot warn. Late results are dropped,
/// never applied to state.
#[derive(Default)]
pub struct BoundedRead {
    active: Arc<AtomicUsize>,
    /// One-shot flag for the cap-refusal warn (one warn, not one per
    /// refused read).
    warned: AtomicBool,
}

impl BoundedRead {
    pub fn run<T: Send + 'static>(
        &self,
        timeout: Duration,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        if self.active.fetch_add(1, Ordering::SeqCst) >= MAX_WORKERS {
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self
                .warned
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                // The original build routes this through the debug logger;
                // eprintln! until the logging lands.
                eprintln!("WARNING: clipboard read refused: stuck worker cap reached");
            }
            return None;
        }
        let active = self.active.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("clipboard-read".into())
            .spawn(move || {
                let result = read();
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            // `active` moved into the closure; decrement through the
            // original Arc instead.
            self.active.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        rx.recv_timeout(timeout).ok()
    }
}

// ---------------------------------------------------------------------------
// The freshness baseline
// ---------------------------------------------------------------------------

/// The freshness reference: the clipboard text this app last consumed as a
/// selection or wrote as an answer. Nothing else can prove provenance on
/// native Wayland — a Wayland client cannot read another client's
/// selection, so "the user copied it just now" is expressed as "the
/// clipboard differs from what this app last put there or took from it".
///
/// The state transitions are pure (no clipboard I/O) so the rule is
/// unit-testable without a session bus.
#[derive(Default)]
pub struct ManualCopyBaseline(Mutex<Option<String>>);

impl ManualCopyBaseline {
    /// Whether a clipboard value read now may be treated as the user's own
    /// copy. The baseline must be known (seeded at startup) and the value
    /// must differ from it. Same text ≠ fresh copy — the conservative
    /// direction kept for the manual leg.
    fn is_fresh(baseline: Option<&str>, current: &str) -> bool {
        baseline.is_some_and(|previous| previous != current)
    }

    /// Records clipboard text this app just consumed or wrote. The user's
    /// next copy is then provably newer than it — and the app's own answer
    /// can never come back as the next "selection".
    pub fn record(&self, text: &str) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
    }

    /// The consume gate: `Some(current)` only when the value is proven
    /// fresh (and records it as the new baseline), `None` when it is not —
    /// an unknown baseline refuses rather than guesses.
    pub fn consume(&self, current: &str) -> Option<String> {
        let mut baseline = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = Self::is_fresh(baseline.as_deref(), current);
        if fresh {
            *baseline = Some(current.to_owned());
        }
        fresh.then(|| current.to_owned())
    }
}

// ---------------------------------------------------------------------------
// The clipboard access + the capture transaction
// ---------------------------------------------------------------------------

/// The read timeout for a clipboard access (the original build's 250 ms). A
/// hung Wayland data-control round trip must not block the trigger.
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(250);

/// Clipboard access + the freshness baseline. Clipboard operations create
/// their own arboard instance per call (no startup `.expect()` — the app
/// must boot without clipboard access, e.g. in headless/container
/// environments, the original build's rule).
#[derive(Default)]
pub struct Clipboard {
    read: BoundedRead,
    baseline: ManualCopyBaseline,
}

impl Clipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the clipboard as it stands (bounded — a hung read is dropped,
    /// never accumulated).
    pub fn read(&self) -> Result<String, String> {
        self.read
            .run(CLIPBOARD_READ_TIMEOUT, || {
                let mut cb = arboard::Clipboard::new()
                    .map_err(|_| "Clipboard operation failed".to_string())?;
                cb.get_text()
                    .map_err(|_| "Clipboard operation failed".to_string())
            })
            .unwrap_or(Err("Clipboard operation failed".to_string()))
    }

    /// Writes the app's answer. The app's own write is never the next
    /// selection: recording it as the baseline keeps the answer (and the
    /// card's copy button) out of the next capture.
    pub fn write(&self, text: &str) -> Result<(), String> {
        let mut cb = arboard::Clipboard::new().map_err(|_| "Clipboard operation failed")?;
        cb.set_text(text.to_string())
            .map_err(|_| "Clipboard operation failed")?;
        self.baseline.record(text);
        Ok(())
    }

    /// Seeds the manual-copy baseline with the clipboard as it stands at
    /// startup. A failed read leaves the baseline unknown, so the first
    /// trigger refuses instead of guessing.
    pub fn seed_baseline(&self) {
        match self.read() {
            Ok(text) => {
                self.baseline.record(&text);
                eprintln!(
                    "[re-gestalt] capture: manual-copy baseline seeded at startup ({} chars)",
                    text.chars().count()
                );
            }
            Err(e) => eprintln!(
                "[re-gestalt] capture: manual-copy baseline not seeded (clipboard read failed: {e}); a trigger will ask for a copy"
            ),
        }
    }

    /// Reads the clipboard as the user's own copy (the manual leg):
    /// `Ok(Some(text))` only when the content differs from what
    /// this app last consumed or wrote, `Ok(None)` when it does not, `Err`
    /// when the clipboard cannot be read at all.
    pub fn consume_manual_copy(&self) -> Result<Option<String>, String> {
        let current = self.read()?;
        Ok(self.baseline.consume(&current))
    }

    /// Native Wayland capture: the user's own copy is the input. Nothing
    /// stale is accepted — the clipboard must differ
    /// from what this app last consumed or wrote, so the answer (and the
    /// card's copy button) can never come back as the next "selection".
    pub fn capture(&self) -> CaptureOutcome {
        match self.consume_manual_copy() {
            Ok(Some(text)) if !text.is_empty() => CaptureOutcome::SelectedManual(text),
            Ok(Some(_)) => CaptureOutcome::None,
            Ok(None) => CaptureOutcome::ManualCopyRequired,
            Err(e) => CaptureOutcome::Failed(e),
        }
    }
}

// ---------------------------------------------------------------------------
// The outcome → (log, error-code) mapping
// ---------------------------------------------------------------------------

/// Maps a capture outcome onto the trigger transaction's contract: the log
/// line (every outcome keeps the distinction that tells "nothing marked"
/// from "the clipboard proved nothing" from "the user's copy is the next
/// step") and the result — `Ok(text)` or `Err(error_code)`. The codes are
/// the refusal contract behind the UI's wording; the UI never guesses.
pub fn capture_log_and_result(outcome: CaptureOutcome) -> (String, Result<String, String>) {
    match outcome {
        CaptureOutcome::Selected(text) => (
            format!("capture: fresh copy, {} chars", text.chars().count()),
            Ok(text),
        ),
        CaptureOutcome::SelectedManual(text) => (
            format!(
                "capture: fresh copy from the user's clipboard, {} chars",
                text.chars().count()
            ),
            Ok(text),
        ),
        CaptureOutcome::None => (
            "capture refused: no-selection".to_string(),
            Err("no-selection".to_string()),
        ),
        CaptureOutcome::FreshnessUnconfirmed => (
            "capture refused: freshness-unconfirmed".to_string(),
            Err("freshness-unconfirmed".to_string()),
        ),
        CaptureOutcome::ManualCopyRequired => (
            "capture refused: manual-copy-required".to_string(),
            Err("manual-copy-required".to_string()),
        ),
        CaptureOutcome::Failed(reason) => {
            (format!("capture refused: {reason}"), Err(reason.clone()))
        }
    }
}

/// The trigger-time capture transaction (the `capture_selected_text`
/// contract, library shape): captures the user's own copy and returns the
/// text or the refusal error code. The `capture-source` distinction
/// (manual vs platform gesture — "the prompt says which, never silently")
/// lives in the outcome: the assistant matches `SelectedManual` for the
/// prompt's source note.
pub fn capture_selected_text(clipboard: &Clipboard) -> Result<String, String> {
    let (log_line, result) = capture_log_and_result(clipboard.capture());
    if result.is_err() {
        eprintln!("[re-gestalt] capture WARNING: {log_line}");
    } else {
        eprintln!("[re-gestalt] capture: {log_line}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- CaptureOutcome ---

    #[test]
    fn from_fresh_preserves_no_selection_and_freshness_outcomes() {
        assert_eq!(
            CaptureOutcome::from_fresh(Ok::<_, String>(Some("".to_string()))),
            CaptureOutcome::None
        );
        assert_eq!(
            CaptureOutcome::from_fresh(Ok::<_, String>(Some("hello".to_string()))),
            CaptureOutcome::Selected("hello".into())
        );
        assert_eq!(
            CaptureOutcome::from_fresh(Ok::<_, String>(None)),
            CaptureOutcome::FreshnessUnconfirmed
        );
        assert_eq!(
            CaptureOutcome::from_fresh(Err::<Option<String>, _>("boom")),
            CaptureOutcome::Failed("boom".into())
        );
    }

    #[test]
    fn manual_copy_required_is_its_own_outcome() {
        // The user-facing difference matters: this refusal tells the user to
        // copy first, the freshness refusal tells them the copy proved nothing.
        assert_ne!(
            CaptureOutcome::ManualCopyRequired,
            CaptureOutcome::FreshnessUnconfirmed
        );
    }

    // --- BoundedRead ---

    #[test]
    fn successful_and_failed_reads_return_without_changing_semantics() {
        let reader = BoundedRead::default();
        assert_eq!(
            reader.run(Duration::from_secs(1), || Ok::<_, ()>("text")),
            Some(Ok("text"))
        );
        assert_eq!(
            reader.run(Duration::from_secs(1), || Err::<(), _>("unavailable")),
            Some(Err("unavailable"))
        );
    }

    #[test]
    fn timeout_drops_late_result_and_admits_next_reads_until_the_cap() {
        let reader = BoundedRead::default();
        let (release1, wait1) = mpsc::channel();
        let (release2, wait2) = mpsc::channel();
        let (done1, finished1) = mpsc::channel();
        let (done2, finished2) = mpsc::channel();
        // Worker 1 sticks: the timeout drops its result and releases the
        // admission (no busy boolean any more).
        assert_eq!(
            reader.run(Duration::from_millis(20), move || {
                wait1.recv().unwrap();
                done1.send(()).unwrap();
                "late"
            }),
            None
        );
        // Worker 2 is admitted while worker 1 is still stuck.
        assert_eq!(
            reader.run(Duration::from_millis(20), move || {
                wait2.recv().unwrap();
                done2.send(()).unwrap();
                "late2"
            }),
            None
        );
        // Worker 3 is refused at the cap — its closure must never run.
        let (ran, ran_rx) = mpsc::channel();
        assert_eq!(
            reader.run(Duration::from_secs(1), move || {
                ran.send(()).unwrap();
                "never"
            }),
            None::<&str>
        );
        assert!(ran_rx.try_recv().is_err(), "refused at the cap → no worker");
        release1.send(()).unwrap();
        release2.send(()).unwrap();
        finished1.recv_timeout(Duration::from_secs(1)).unwrap();
        finished2.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    // --- The freshness rule ---

    #[test]
    fn manual_copy_needs_a_known_baseline_and_a_change() {
        assert!(!ManualCopyBaseline::is_fresh(None, "marked"));
        assert!(!ManualCopyBaseline::is_fresh(Some("marked"), "marked"));
        assert!(!ManualCopyBaseline::is_fresh(Some(""), ""));
        assert!(ManualCopyBaseline::is_fresh(Some("earlier"), "marked"));
        assert!(ManualCopyBaseline::is_fresh(Some(""), "marked"));
    }

    // --- The baseline state transitions (pure, no clipboard) ---

    #[test]
    fn consume_refuses_an_unknown_baseline() {
        // A failed startup seed leaves the baseline unknown — the
        // first trigger refuses instead of guessing.
        let baseline = ManualCopyBaseline::default();
        assert_eq!(baseline.consume("whatever"), None);
    }

    #[test]
    fn consume_accepts_a_changed_value_and_records_it() {
        let baseline = ManualCopyBaseline::default();
        baseline.record("earlier");
        // A changed value is the user's fresh copy — and becomes the new
        // baseline.
        assert_eq!(baseline.consume("marked"), Some("marked".to_string()));
        // The same text again is NOT a second fresh copy.
        assert_eq!(baseline.consume("marked"), None);
        // A third, different value is fresh again.
        assert_eq!(baseline.consume("other"), Some("other".to_string()));
    }

    #[test]
    fn a_written_answer_never_comes_back_as_the_next_selection() {
        // The write path records the answer as the baseline: the
        // app's own write can never be captured as the next "selection".
        let baseline = ManualCopyBaseline::default();
        baseline.record("the app's answer");
        assert_eq!(baseline.consume("the app's answer"), None);
    }

    // --- The outcome → (log, error-code) mapping ---

    #[test]
    fn mapping_keeps_every_refusal_code_distinct() {
        let (_, r_none) = capture_log_and_result(CaptureOutcome::None);
        assert_eq!(r_none, Err("no-selection".to_string()));
        let (_, r_fresh) = capture_log_and_result(CaptureOutcome::FreshnessUnconfirmed);
        assert_eq!(r_fresh, Err("freshness-unconfirmed".to_string()));
        let (_, r_manual) = capture_log_and_result(CaptureOutcome::ManualCopyRequired);
        assert_eq!(r_manual, Err("manual-copy-required".to_string()));
        let (_, r_failed) = capture_log_and_result(CaptureOutcome::Failed("boom".into()));
        assert_eq!(r_failed, Err("boom".to_string()));
    }

    #[test]
    fn mapping_passes_fresh_text_through() {
        let (log, r_selected) = capture_log_and_result(CaptureOutcome::Selected("hi".into()));
        assert_eq!(r_selected, Ok("hi".to_string()));
        assert!(log.contains("fresh copy"));
        let (log_manual, r_manual) =
            capture_log_and_result(CaptureOutcome::SelectedManual("hi".into()));
        assert_eq!(r_manual, Ok("hi".to_string()));
        assert!(log_manual.contains("user's clipboard"));
    }
}
