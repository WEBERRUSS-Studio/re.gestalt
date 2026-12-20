// ---------------------------------------------------------------------------
// The editor's AI thread history (UX-07, DEC-0057) — the turn store
// ---------------------------------------------------------------------------
//
// One thread per document: every instruct/plan/question round is a TURN
// (scope + instruction + model + result + outcome), and the trimmed
// thread rides along as context, so the next round course-corrects
// instead of starting over (the same revision again, but friendlier,
// builds on the previous turn; a REJECTED proposal is named as such).
//
// The module mirrors `recovery.rs` (the house disk pattern): the pure
// core (route, append, trim, the state machine, the key) is
// cargo-tested without a display; the write/read round trip runs
// against a temp dir.
//
// Trust boundaries (DEC-0057, answered not bypassed): chat text is
// NEVER applied to the document — a Question turn's answer is a String
// for the panel (selectable, Copy-able); every document change still
// rides proposal -> diff -> accept/reject, and the `proposalRange`
// contract is untouched (a turn's `selection_range` lets a re-shown
// proposal re-display its diff, nothing more). This module records and
// routes; it never writes a buffer.
//
// Persistence timing (the implementation measurement, PR #15): the
// editor records a round at its TERMINAL state (accepted, rejected,
// abandoned, errored) — a round that never resolves (a crash
// mid-stream) leaves no turn, so a persisted thread never carries a
// half-round. The state machine below still models the full lifecycle
// (Pending -> Result -> Outcome); the question-turn UI (UX-08) drives
// it live.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ai::{EditProposal, ResolvedEdit};
use crate::recovery::fnv1a64;

/// The retention cap: at most this many turns per thread (the oldest
/// evict — the `RECOVERY_CAP` idiom). The plan's start value; tune
/// against real documents (the plan §4.4: note-sized documents fit
/// N turns + the document in the context window — no summarization
/// at first).
pub const HISTORY_CAP: usize = 20;

/// What a turn acted on (DEC-0057 §2): the scope is a property of the
/// TURN, not a mode the user manages — targeted and whole-text
/// revision are two scopes of the SAME conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Text selected — the edit contract's shape.
    Selection,
    /// No selection — the plan contract's shape (whole document).
    Document,
    /// A question — the free-text chat call, read-only.
    Question,
}

/// The result shape of a finished round (DEC-0057 §4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultShape {
    /// An edit proposal (the Selection scope's contract).
    Proposal,
    /// A resolved plan (the Document scope's contract).
    Plan,
    /// A free-text answer (the Question scope's chat call).
    Answer,
    /// The round failed — `Turn::error` carries why.
    Error,
}

/// Where a turn stands (DEC-0057 §4.6): `Pending -> Result -> Outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// The round is running (no result yet), or a proposal awaits the
    /// user's explicit accept/reject.
    Pending,
    /// The user accepted (a proposal spliced; a plan's edits applied).
    Accepted,
    /// The user applied only a subset of a granular proposal. The original
    /// proposal and the actually applied subset are both retained.
    PartiallyAccepted,
    /// The user explicitly rejected the proposal.
    Rejected,
    /// The round failed (terminal — `Turn::error` carries why).
    Errored,
    /// A result was delivered but the user took no action: an answer
    /// they never copied, a plan they never applied, a proposal an
    /// edit, a tab switch or a replacement abandoned — never an
    /// explicit reject.
    Unanswered,
}

/// One round of the thread (DEC-0057 §4.1 — plain data): what was
/// asked, with what, and how it ended. The payloads let a click
/// re-show the result (UX-08); they ride the disk file so the thread
/// survives restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub scope: Scope,
    /// The user's words (the instruction that started the round).
    pub instruction: String,
    /// The model that answered (the UX-01 choice).
    pub model: String,
    /// `None` while the round runs; the shape once it finished.
    pub result: Option<ResultShape>,
    pub outcome: Outcome,
    /// The proposal (Selection scope) — replacement + diff hunks,
    /// re-displayable via `selection_range`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<EditProposal>,
    /// The actually applied subset for a PartiallyAccepted proposal. The
    /// original `proposal` remains available for inspection; old thread files
    /// simply leave this field empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_proposal: Option<EditProposal>,
    /// The resolved plan (Document scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<ResolvedEdit>>,
    /// The answer text (Question scope) — free text, never applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Why the round failed (result `Error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The captured selection range — the proposalRange contract
    /// survives the thread (a re-shown proposal re-displays against
    /// its own range, never a later selection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_range: Option<(usize, usize)>,
}

/// One document's thread: the ordered turns, bounded by `HISTORY_CAP`
/// (the writer trims). One thread per document — keyed by document
/// identity (below), NOT by tab: it survives tab close and restart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub turns: Vec<Turn>,
}

// ---------------------------------------------------------------------------
// The pure core — no display, no disk
// ---------------------------------------------------------------------------

/// The scope router (DEC-0057 §4.2): selection presence routes the
/// scope; the user can override (select text and ask a question ABOUT
/// it). The scope chip always states what the next turn will be — the
/// scope is never a guess.
pub fn route(selection_present: bool, question_override: bool) -> Scope {
    if question_override {
        Scope::Question
    } else if selection_present {
        Scope::Selection
    } else {
        Scope::Document
    }
}

/// Append a turn — the thread keeps arrival order.
pub fn append(thread: &mut Thread, turn: Turn) {
    thread.turns.push(turn);
}

/// Trim to the last `cap` turns — the oldest evict first (the
/// `RECOVERY_CAP` pattern; the COUNT is the contract). A PURE
/// decision; `write_history` applies it.
pub fn trim(turns: &mut Vec<Turn>, cap: usize) {
    if turns.len() > cap {
        let drain = turns.len() - cap;
        turns.drain(..drain);
    }
}

/// A round's turn at its entry state (the state machine's start:
/// `Pending`, no result yet). The editor records a round at its
/// terminal state through the setters below (see the module header);
/// a live round (UX-08's question turns) holds this state while it
/// runs.
pub fn pending_turn(scope: Scope, instruction: &str, model: &str) -> Turn {
    Turn {
        scope,
        instruction: instruction.to_string(),
        model: model.to_string(),
        result: None,
        outcome: Outcome::Pending,
        proposal: None,
        applied_proposal: None,
        plan: None,
        answer: None,
        error: None,
        selection_range: None,
    }
}

/// The proposal result lands (Selection scope): the payload + the
/// captured range ride the turn; the outcome stays `Pending` — the
/// explicit accept/reject is the user's next act (`resolve`). Refuses
/// to overwrite a turn that already has a result (the state machine
/// is one-way).
pub fn set_proposal(turn: &mut Turn, proposal: EditProposal, range: (usize, usize)) -> bool {
    if turn.result.is_some() {
        return false;
    }
    turn.result = Some(ResultShape::Proposal);
    turn.proposal = Some(proposal);
    turn.selection_range = Some(range);
    true
}

/// The plan result lands (Document scope): the resolved edits ride the
/// turn; the outcome is `Unanswered` — a plan has no single accept/reject
/// affordance, applying any of its edits IS the acceptance
/// (`resolve_latest_plan`). One-way like `set_proposal`.
pub fn set_plan(turn: &mut Turn, plan: Vec<ResolvedEdit>) -> bool {
    if turn.result.is_some() {
        return false;
    }
    turn.result = Some(ResultShape::Plan);
    turn.plan = Some(plan);
    turn.outcome = Outcome::Unanswered;
    true
}

/// The answer lands (Question scope): free text, delivered — the
/// outcome is `Unanswered` (there is nothing to accept; Copy is the
/// user's act, applying never happens — DEC-0057 §7). One-way.
pub fn set_answer(turn: &mut Turn, answer: String) -> bool {
    if turn.result.is_some() {
        return false;
    }
    turn.result = Some(ResultShape::Answer);
    turn.answer = Some(answer);
    turn.outcome = Outcome::Unanswered;
    true
}

/// The round failed: the error rides the turn, the outcome is terminal
/// `Errored` (DEC-0057: one bad round never loses the thread — the
/// thread keeps going). One-way.
pub fn set_error(turn: &mut Turn, error: &str) -> bool {
    if turn.result.is_some() {
        return false;
    }
    turn.result = Some(ResultShape::Error);
    turn.error = Some(error.to_string());
    turn.outcome = Outcome::Errored;
    true
}

/// The user's decision lands on a proposal turn (`Pending` ->
/// `Accepted` / `Rejected` / `Unanswered` — an edit, a tab switch or a
/// replacement abandons a proposal as `Unanswered`). Only a proposal
/// awaiting a decision accepts one; anything else is a no-op (the
/// state machine is one-way). Returns whether the decision landed.
pub fn resolve(turn: &mut Turn, outcome: Outcome) -> bool {
    if !matches!(
        outcome,
        Outcome::Accepted | Outcome::PartiallyAccepted | Outcome::Rejected | Outcome::Unanswered
    ) {
        return false;
    }
    if turn.result != Some(ResultShape::Proposal) || turn.outcome != Outcome::Pending {
        return false;
    }
    turn.outcome = outcome;
    true
}

/// Mark the LATEST plan turn as accepted (the apply path: the
/// checklist only ever shows the latest plan, so applying its edits
/// accepts it). Earlier plans stay as they are (an unapplied plan is
/// `Unanswered` — honest history); a latest plan already accepted
/// (a second apply from the re-resolved checklist) is a no-op. Returns
/// whether a turn was marked.
pub fn resolve_latest_plan(turns: &mut [Turn]) -> bool {
    let Some(turn) = turns
        .iter_mut()
        .rev()
        .find(|t| t.result == Some(ResultShape::Plan))
    else {
        return false;
    };
    if turn.outcome != Outcome::Unanswered {
        return false;
    }
    turn.outcome = Outcome::Accepted;
    true
}

/// The history as context lines for the NEXT request (DEC-0057
/// §4.3/§4.6): role/content pairs — one user line per turn (scope +
/// instruction + how it ended) and the assistant line carrying the
/// result (the answer text verbatim; a one-line summary for
/// proposals/plans — the full payloads would drown the context, and
/// note-sized documents keep the summaries enough). A REJECTED
/// proposal is named as rejected: the next round course-corrects
/// instead of repeating (the multi-turn value the owner asked for).
///
/// These strings face the MODEL, not the user — they are English
/// constants, never i18n msgids.
pub fn history_context(turns: &[Turn]) -> Vec<(String, String)> {
    let mut lines = Vec::new();
    for turn in turns {
        let scope = match turn.scope {
            Scope::Selection => "Selection",
            Scope::Document => "Whole document",
            Scope::Question => "Question",
        };
        let mut user = format!("[{scope}] {}", turn.instruction);
        match (turn.result, turn.outcome) {
            (Some(ResultShape::Proposal), Outcome::Accepted) => user.push_str(" (accepted)"),
            (Some(ResultShape::Proposal), Outcome::PartiallyAccepted) => {
                user.push_str(" (partially accepted; unapproved changes left unchanged)")
            }
            (Some(ResultShape::Proposal), Outcome::Rejected) => {
                user.push_str(" (rejected by the user)")
            }
            (Some(ResultShape::Proposal), Outcome::Unanswered) => {
                user.push_str(" (never answered)")
            }
            (Some(ResultShape::Plan), Outcome::Accepted) => user.push_str(" (applied)"),
            (Some(ResultShape::Plan), _) => user.push_str(" (not applied)"),
            (Some(ResultShape::Answer), _) => user.push_str(" (answered)"),
            (Some(ResultShape::Error), _) => {
                if let Some(e) = &turn.error {
                    user.push_str(&format!(" (failed: {e})"));
                }
            }
            (None, Outcome::Pending) => user.push_str(" (in progress)"),
            _ => {}
        }
        lines.push(("user".to_string(), user));
        // The assistant line: the answer verbatim; a summary for the
        // other results (an error names why — the next round knows
        // the ground it stands on).
        match &turn.answer {
            Some(answer) => lines.push(("assistant".to_string(), answer.clone())),
            None => {
                let summary = match turn.result {
                    Some(ResultShape::Proposal) => {
                        Some("Proposed a replacement for the selection.".to_string())
                    }
                    Some(ResultShape::Plan) => turn
                        .plan
                        .as_ref()
                        .map(|p| format!("Proposed {} whole-document edits.", p.len())),
                    Some(ResultShape::Error) => turn
                        .error
                        .as_ref()
                        .map(|e| format!("The round failed: {e}")),
                    _ => None,
                };
                if let Some(s) = summary {
                    lines.push(("assistant".to_string(), s));
                }
            }
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// Disk persistence (DEC-0057 §5 — the recovery.rs pattern)
// ---------------------------------------------------------------------------

/// The history dir: `$XDG_DATA_HOME/com.gestalt.re/history/` — the
/// app's DATA dir (the logger's convention; the measured choice, PR
/// #15), NOT the cache: cache is evictable, history is state the
/// owner chose to persist. The fallback mirrors `config_dir` /
/// `recovery_dir`. `None` when no home is resolvable — history is
/// best-effort, never fatal.
pub fn history_dir() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data_home.join("com.gestalt.re").join("history"))
}

/// The thread key of a document: a saved document is keyed by its
/// path, an untitled one by its session-unique id (the
/// `recovery_key` pattern — a readable filename would leak paths in
/// directory listings). A save-as MOVES the key (the NR-43
/// precedent: `move_history`).
pub fn history_key(path: Option<&str>, untitled_id: u64) -> String {
    match path {
        Some(p) => format!("path:{p}"),
        None => format!("untitled:{untitled_id}"),
    }
}

/// The thread file name for a key: the FNV-1a hash in hex (the
/// `recovery_filename` pattern; the hash itself is recovery's — one
/// canonical implementation, its vectors pinned there).
pub fn history_filename(key: &str) -> String {
    format!("{:016x}.json", fnv1a64(key))
}

/// Write one thread (atomic — temp + rename, the recovery pattern):
/// `{"turns": [...]}`, trimmed to `HISTORY_CAP` first (the retention
/// cap evicts the oldest — the write is what keeps the file bounded).
/// A failure is the caller's to log — the thread never fails the
/// editor.
pub fn write_history(dir: &Path, key: &str, thread: &Thread) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("history dir: {e}"))?;
    let mut trimmed = thread.clone();
    trim(&mut trimmed.turns, HISTORY_CAP);
    let payload = serde_json::json!({ "turns": trimmed.turns });
    let name = history_filename(key);
    let target = dir.join(&name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, payload.to_string()).map_err(|e| format!("history write: {e}"))?;
    std::fs::rename(&tmp, &target).map_err(|e| format!("history rename: {e}"))?;
    Ok(())
}

/// Read one thread. A damaged or foreign file reads as `None` (the
/// caller starts the thread empty and the next write replaces the
/// file — one bad file never blocks the rest, the recovery
/// contract).
pub fn read_history(dir: &Path, key: &str) -> Option<Thread> {
    let bytes = std::fs::read(dir.join(history_filename(key))).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let turns: Vec<Turn> = serde_json::from_value(value.get("turns")?.clone()).ok()?;
    Some(Thread { turns })
}

/// Delete one thread ("Clear history" — the user's escape hatch,
/// DEC-0057 §6: the thread empties, the document is untouched). A
/// missing file is fine (the cleanup runs on paths that may never
/// have been written).
pub fn delete_history(dir: &Path, key: &str) {
    let _ = std::fs::remove_file(dir.join(history_filename(key)));
}

/// Move a thread's key (the save-as precedent, DEC-0057 §5): the file
/// follows the document (untitled -> path, or path -> path), the stale
/// one is gone. A missing old file is fine (the document never had a
/// thread). Best-effort like the rest: a failure is the caller's to
/// log.
pub fn move_history(dir: &Path, old_key: &str, new_key: &str) -> Result<(), String> {
    let old = dir.join(history_filename(old_key));
    if !old.exists() {
        return Ok(());
    }
    let new = dir.join(history_filename(new_key));
    std::fs::rename(&old, &new).map_err(|e| format!("history move: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-gestalt-history-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn proposal(replacement: &str) -> EditProposal {
        EditProposal {
            replacement: replacement.to_string(),
            diff: Vec::new(),
            contract_report: None,
        }
    }

    fn resolved_plan(old: &str, new: &str) -> Vec<ResolvedEdit> {
        vec![ResolvedEdit {
            edit: crate::ai::PlannedEdit {
                context_before: String::new(),
                old: old.to_string(),
                new: new.to_string(),
                context_after: String::new(),
            },
            status: "unique".to_string(),
            range: Some([0, old.len()]),
            occurrences: None,
            diff: Vec::new(),
        }]
    }

    fn answered(instruction: &str, answer: &str) -> Turn {
        let mut turn = pending_turn(Scope::Question, instruction, "test-model");
        set_answer(&mut turn, answer.to_string());
        turn
    }

    // --- The scope router (§4.2) ---

    #[test]
    fn route_selection_wins() {
        assert_eq!(route(true, false), Scope::Selection);
    }

    #[test]
    fn route_question_overrides() {
        // A question ABOUT the selection still routes as Question.
        assert_eq!(route(true, true), Scope::Question);
        assert_eq!(route(false, true), Scope::Question);
    }

    #[test]
    fn route_no_selection_is_document() {
        assert_eq!(route(false, false), Scope::Document);
    }

    // --- Append + trim (§4.4) ---

    #[test]
    fn append_orders() {
        let mut thread = Thread::default();
        append(&mut thread, pending_turn(Scope::Selection, "first", "m"));
        append(&mut thread, pending_turn(Scope::Document, "second", "m"));
        append(&mut thread, pending_turn(Scope::Question, "third", "m"));
        let instructions: Vec<&str> = thread
            .turns
            .iter()
            .map(|t| t.instruction.as_str())
            .collect();
        assert_eq!(instructions, vec!["first", "second", "third"]);
    }

    #[test]
    fn trim_evicts_oldest_keeps_recent() {
        let mut turns: Vec<Turn> = (0..10)
            .map(|i| pending_turn(Scope::Question, &format!("turn {i}"), "m"))
            .collect();
        trim(&mut turns, 4);
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].instruction, "turn 6");
        assert_eq!(turns[3].instruction, "turn 9");
        // Under the cap: nothing evicts.
        trim(&mut turns, 10);
        assert_eq!(turns.len(), 4);
    }

    // --- The turn state machine (§4.6) ---

    #[test]
    fn outcome_tracks_accept_reject() {
        // Accept: Pending -> Proposal result -> Accepted.
        let mut turn = pending_turn(Scope::Selection, "shorten it", "m");
        assert_eq!(turn.result, None);
        assert_eq!(turn.outcome, Outcome::Pending);
        assert!(set_proposal(&mut turn, proposal("short"), (0, 20)));
        assert_eq!(turn.result, Some(ResultShape::Proposal));
        // The proposal awaits the explicit decision.
        assert_eq!(turn.outcome, Outcome::Pending);
        assert!(resolve(&mut turn, Outcome::Accepted));
        assert_eq!(turn.outcome, Outcome::Accepted);
        // A second decision is a no-op (one-way).
        assert!(!resolve(&mut turn, Outcome::Rejected));
        assert_eq!(turn.outcome, Outcome::Accepted);

        // Reject: the same road to Rejected.
        let mut turn = pending_turn(Scope::Selection, "again", "m");
        set_proposal(&mut turn, proposal("x"), (0, 5));
        assert!(resolve(&mut turn, Outcome::Rejected));
        assert_eq!(turn.outcome, Outcome::Rejected);

        // Abandoned (an edit, a tab switch, a replacement): Unanswered.
        let mut turn = pending_turn(Scope::Selection, "later", "m");
        set_proposal(&mut turn, proposal("y"), (0, 5));
        assert!(resolve(&mut turn, Outcome::Unanswered));
        assert_eq!(turn.outcome, Outcome::Unanswered);

        // A non-decision outcome never lands on a turn.
        let mut turn = pending_turn(Scope::Selection, "no", "m");
        set_proposal(&mut turn, proposal("z"), (0, 1));
        assert!(!resolve(&mut turn, Outcome::Errored));
        assert_eq!(turn.outcome, Outcome::Pending);
    }

    #[test]
    fn partial_acceptance_keeps_original_and_applied_payloads() {
        let mut turn = pending_turn(Scope::Selection, "revise", "m");
        let original = proposal("full replacement");
        assert!(set_proposal(&mut turn, original.clone(), (0, 4)));
        turn.applied_proposal = Some(proposal("approved subset"));
        assert!(resolve(&mut turn, Outcome::PartiallyAccepted));
        assert_eq!(turn.outcome, Outcome::PartiallyAccepted);
        assert_eq!(turn.proposal, Some(original));
        assert_eq!(
            turn.applied_proposal
                .as_ref()
                .map(|p| p.replacement.as_str()),
            Some("approved subset")
        );
        let context = history_context(std::slice::from_ref(&turn));
        assert!(context[0].1.contains("partially accepted"));
        assert!(!resolve(&mut turn, Outcome::Accepted));
    }

    #[test]
    fn error_rounds_end_errored() {
        // One bad round never loses the thread: the turn records the
        // error, terminal Errored — the thread keeps going.
        let mut turn = pending_turn(Scope::Selection, "do it", "m");
        assert!(set_error(&mut turn, "Network error: timeout"));
        assert_eq!(turn.result, Some(ResultShape::Error));
        assert_eq!(turn.outcome, Outcome::Errored);
        assert_eq!(turn.error.as_deref(), Some("Network error: timeout"));
        // One-way: a result never overwrites.
        assert!(!set_error(&mut turn, "again"));
        assert!(!set_proposal(&mut turn, proposal("x"), (0, 1)));
        assert_eq!(turn.error.as_deref(), Some("Network error: timeout"));
    }

    #[test]
    fn answer_rounds_are_delivered_unanswered() {
        let mut turn = pending_turn(Scope::Question, "what does this say?", "m");
        assert!(set_answer(&mut turn, "It says hello.".to_string()));
        assert_eq!(turn.result, Some(ResultShape::Answer));
        assert_eq!(turn.outcome, Outcome::Unanswered);
        assert_eq!(turn.answer.as_deref(), Some("It says hello."));
        // One-way.
        assert!(!set_answer(&mut turn, "overwrite".to_string()));
        assert_eq!(turn.answer.as_deref(), Some("It says hello."));
    }

    #[test]
    fn setters_refuse_to_overwrite_a_result() {
        let mut turn = pending_turn(Scope::Document, "plan it", "m");
        assert!(set_plan(&mut turn, resolved_plan("a", "b")));
        assert_eq!(turn.result, Some(ResultShape::Plan));
        // A plan has no single accept/reject: delivered = Unanswered,
        // acceptance is the apply (resolve_latest_plan).
        assert_eq!(turn.outcome, Outcome::Unanswered);
        assert!(!set_plan(&mut turn, resolved_plan("c", "d")));
        assert!(!set_answer(&mut turn, "no".to_string()));
        // A plan turn does not take a proposal decision.
        assert!(!resolve(&mut turn, Outcome::Accepted));
    }

    #[test]
    fn resolve_latest_plan_marks_the_latest_only() {
        let mut turns = vec![
            answered("q1", "a1"),
            {
                let mut t = pending_turn(Scope::Document, "plan A", "m");
                set_plan(&mut t, resolved_plan("a", "b"));
                t
            },
            {
                let mut t = pending_turn(Scope::Selection, "propose", "m");
                set_proposal(&mut t, proposal("x"), (0, 1));
                t
            },
            {
                let mut t = pending_turn(Scope::Document, "plan B", "m");
                set_plan(&mut t, resolved_plan("c", "d"));
                t
            },
        ];
        assert!(resolve_latest_plan(&mut turns));
        // Plan B accepted; plan A stays honest history (Unanswered);
        // the proposal + answer untouched.
        assert_eq!(turns[1].outcome, Outcome::Unanswered);
        assert_eq!(turns[3].outcome, Outcome::Accepted);
        assert_eq!(turns[0].outcome, Outcome::Unanswered);
        assert_eq!(turns[2].outcome, Outcome::Pending);
        // A second apply from the re-resolved checklist: the latest
        // plan is already accepted — a no-op (an old Unanswered plan
        // is NEVER retroactively marked).
        assert!(!resolve_latest_plan(&mut turns));
        assert_eq!(turns[1].outcome, Outcome::Unanswered);
    }

    // --- The history context (§4.3) ---

    #[test]
    fn history_context_names_outcomes() {
        let mut rejected = pending_turn(Scope::Selection, "make it formal", "m");
        set_proposal(&mut rejected, proposal("formal text"), (3, 9));
        resolve(&mut rejected, Outcome::Rejected);
        let mut abandoned = pending_turn(Scope::Selection, "make it shorter", "m");
        set_proposal(&mut abandoned, proposal("short"), (0, 4));
        resolve(&mut abandoned, Outcome::Unanswered);
        let failed = {
            let mut t = pending_turn(Scope::Document, "restructure", "m");
            set_error(&mut t, "API request failed (500)");
            t
        };
        let turns = vec![
            rejected,
            abandoned,
            failed,
            answered("what is this?", "It is a note."),
        ];
        let context = history_context(&turns);
        // Every turn rides: user line + assistant line (answer
        // verbatim; summaries for the rest) — 4 turns, 8 lines.
        assert_eq!(context.len(), 8);
        assert!(context[0].1.contains("[Selection] make it formal"));
        assert!(context[0].1.contains("rejected by the user"));
        assert_eq!(context[1].1, "Proposed a replacement for the selection.");
        assert!(context[2].1.contains("make it shorter"));
        assert!(context[2].1.contains("never answered"));
        assert!(context[4].1.contains("[Whole document] restructure"));
        assert!(context[4].1.contains("failed: API request failed (500)"));
        assert!(context[5].1.contains("The round failed"));
        assert!(context[6].1.contains("[Question] what is this?"));
        assert!(context[6].1.contains("(answered)"));
        assert_eq!(context[7].1, "It is a note.");
    }

    // --- Disk persistence (§4.5) ---

    #[test]
    fn the_key_separates_paths_from_untitled_ids() {
        assert_eq!(history_key(Some("/a/b.md"), 0), "path:/a/b.md");
        assert_eq!(history_key(None, 7), "untitled:7");
    }

    #[test]
    fn the_filename_is_an_opaque_hex() {
        // A readable filename would leak paths in directory listings
        // (the recovery pattern): the name is the hash, not the key.
        let name = history_filename("path:/a.md");
        assert!(name.ends_with(".json"));
        assert_eq!(name.len(), 16 + 5);
        assert_eq!(name, history_filename("path:/a.md"));
        assert_ne!(name, history_filename("untitled:1"));
        assert!(!name.contains("a.md"));
    }

    #[test]
    fn threads_round_trip_with_payloads() {
        let dir = scratch("roundtrip");
        let mut turn = pending_turn(Scope::Selection, "shorten", "model-x");
        let mut proposal = proposal("brief");
        proposal.contract_report = Some(crate::contracts::validate(
            &crate::contracts::shorten_contract(),
            "Value 1 and more text.",
            "brief",
        ));
        set_proposal(&mut turn, proposal, (10, 42));
        resolve(&mut turn, Outcome::Accepted);
        let mut plan_turn = pending_turn(Scope::Document, "restructure", "model-x");
        set_plan(&mut plan_turn, resolved_plan("old", "new"));
        let thread = Thread {
            turns: vec![turn, plan_turn, answered("what is this?", "It is a note.")],
        };
        write_history(&dir, "path:/a.md", &thread).unwrap();
        let read = read_history(&dir, "path:/a.md").unwrap();
        assert_eq!(read, thread);
        // The payloads survive verbatim (the re-show contract).
        assert_eq!(
            read.turns[0].proposal.as_ref().unwrap().replacement,
            "brief"
        );
        assert_eq!(read.turns[0].selection_range, Some((10, 42)));
        assert!(
            read.turns[0]
                .proposal
                .as_ref()
                .unwrap()
                .contract_report
                .as_ref()
                .unwrap()
                .has_violations()
        );
        assert_eq!(read.turns[1].plan.as_ref().unwrap()[0].edit.new, "new");
        assert_eq!(read.turns[2].answer.as_deref(), Some("It is a note."));
    }

    #[test]
    fn old_proposals_without_a_contract_report_still_deserialize() {
        let proposal: EditProposal = serde_json::from_value(serde_json::json!({
            "replacement": "brief",
            "diff": []
        }))
        .unwrap();
        assert_eq!(proposal.replacement, "brief");
        assert_eq!(proposal.contract_report, None);
    }

    #[test]
    fn damaged_history_skipped() {
        // The recovery contract: one bad file never blocks the rest.
        let dir = scratch("damaged");
        let name = history_filename("path:/a.md");
        std::fs::write(dir.join(&name), b"{not json at all").unwrap();
        assert!(read_history(&dir, "path:/a.md").is_none());
        // A valid JSON shell without the turns array: also None.
        std::fs::write(dir.join(&name), b"{}").unwrap();
        assert!(read_history(&dir, "path:/a.md").is_none());
        // The next write replaces the damaged file (the thread starts
        // empty — the editor never blocks on it).
        let thread = Thread {
            turns: vec![answered("q", "a")],
        };
        write_history(&dir, "path:/a.md", &thread).unwrap();
        assert_eq!(read_history(&dir, "path:/a.md").unwrap(), thread);
    }

    #[test]
    fn retention_cap_evicts() {
        // The write is what keeps the file bounded: 25 turns in, the
        // last HISTORY_CAP out — the newest ride, the oldest go.
        let dir = scratch("cap");
        let turns: Vec<Turn> = (0..25)
            .map(|i| answered(&format!("q {i}"), &format!("a {i}")))
            .collect();
        write_history(&dir, "path:/a.md", &Thread { turns }).unwrap();
        let read = read_history(&dir, "path:/a.md").unwrap();
        assert_eq!(read.turns.len(), HISTORY_CAP);
        assert_eq!(read.turns[0].instruction, "q 5");
        assert_eq!(read.turns[HISTORY_CAP - 1].instruction, "q 24");
    }

    #[test]
    fn disk_key_moves_on_save_as() {
        // The NR-43 precedent: the thread follows the document, the
        // stale file goes.
        let dir = scratch("saveas");
        let thread = Thread {
            turns: vec![answered("q", "a")],
        };
        write_history(&dir, "untitled:3", &thread).unwrap();
        move_history(&dir, "untitled:3", "path:/saved.md").unwrap();
        assert!(read_history(&dir, "untitled:3").is_none());
        assert_eq!(read_history(&dir, "path:/saved.md").unwrap(), thread);
        // A missing old file is fine (the document never had a thread).
        move_history(&dir, "untitled:9", "path:/other.md").unwrap();
        assert!(read_history(&dir, "path:/other.md").is_none());
    }

    #[test]
    fn delete_history_is_the_escape_hatch() {
        let dir = scratch("delete");
        write_history(
            &dir,
            "path:/a.md",
            &Thread {
                turns: vec![answered("q", "a")],
            },
        )
        .unwrap();
        delete_history(&dir, "path:/a.md");
        assert!(read_history(&dir, "path:/a.md").is_none());
        // Deleting a missing thread is fine.
        delete_history(&dir, "path:/a.md");
    }
}
