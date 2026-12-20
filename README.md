# re.gestalt

> ⚠️ **In development** — this repository is published as an early snapshot of
> work in progress. It is **not a release**: no tagged version, no stability
> guarantees yet. Expect changes.

AI text assistant for **GNOME Linux** (Wayland) with two surfaces: the
**assistant** — a prompt window for text work across applications — and a
**Markdown editor** with a built-in AI chat panel. Built with **GTK4 +
libadwaita + relm4** (Rust).

Mark text in any application, fire the trigger, type a prompt — the AI response
lands on your **clipboard** and stays on screen, and **you** paste it where it
belongs. re.gestalt never replaces your selection or pastes into another app.

## How the trigger works

The trigger is a custom shortcut you create yourself (Settings → Keyboard →
Custom Shortcuts, Command = the re-gestalt binary — the resolved path is shown
in Settings → General). On GNOME/Wayland the capture is your own copy: mark the
text in any application, press Ctrl+C, fire the trigger. A freshness rule — the
clipboard must differ from what the app last consumed or wrote — keeps stale
content and the app's own answers out of the next capture, and the response
lands on the clipboard for you to paste.

## The editor

A multi-tab Markdown/plain-text surface: open and save `.md`, `.markdown`,
`.txt` (atomic writes), recent files and drag & drop, search & replace
(Ctrl+F / Ctrl+H), markdown highlighting. An autosave keeps the recovery
cache current while you type — an interrupted session offers to recover its
documents on the next start.

The chat panel (a collapsible right column) is one conversation per
document: instruct, plan and question rounds accumulate as a thread,
persisted on disk, so the next round builds on the earlier ones instead of
starting over. The model is selected per document in the editor header. A
**Thinking** button in the same header toggles the model's reasoning: pick
a depth (Quick → Unlimited) and a thinking style (from _Think Less_ to
_MAX Thinking_) — with the toggle off, requests stay exactly as before. A
**Sampling** button next to it picks the round's sampling profile:
_Default_ writes no overrides; the four presets (_Instruct General_,
_Instruct Reasoning_, _Thinking General_, _Thinking Precise_) set
temperature, top-p/k and the penalties. A **Presentation** button rounds
out the trio: the answer's shape — from _ELI5_ and _Be Concise_ to
_Debate Format_ and _Socratic Reply_. A **Style** button carries the
style layer: the document type (essay, report, GitHub documentation,
Slack update, concept paper), the tone target (the button label shows the
active one) and the taboo words — each entry with its reason and
replacement, stored in your config directory and injected as negative
constraints.

**Workflow model routing** in Settings stores optional stable model IDs per
workflow step. An empty entry inherits the global model; recipe-step overrides
take precedence, and routing state never contains provider credentials.

An **Edit contract** adds a transformation contract to a targeted edit round.
The first contract, **Shorten (~25%)**, asks for a measured length reduction
while preserving protected content. Its report distinguishes mechanical
checks (numbers, quoted passages and character-length target) from semantic
intentions such as core statements, proper names, new claims and tone, which
are labeled **Intent — not verified** rather than passed. The report appears
in the diff and in the recorded conversation; accepting the proposal remains
the user's explicit act.

The **Compression** control uses remaining-length percentages from 50 through
99 and creates a concrete length contract from the same integer value used by
its prompt and report. **100** leaves the contract override untouched; it is
not a semantic-distance measurement. Mechanical length/protected-content
checks remain separate from intentions labelled **Intent — not verified**.

The contract picker also has a **Change budget** control:

- **Minimal** preserves paragraph order and sentence structure, with minimal
  stylistic changes.
- **Moderate** preserves paragraph order, allows limited sentence restructuring,
  and keeps stylistic changes moderate.
- **Radical** allows paragraph reordering and sentence restructuring, with broad
  stylistic changes.

The budget composes with each contract's own rules; an action that intentionally
changes claims or tone explicitly overrides the conflicting protection. The
budget is a UX label, not a measured semantic-distance value; its rules and
prompt text travel through the same contract and report path, and the
level-specific rules remain labeled **Intent — not verified** rather than
passed. Existing protected-content rules remain in force. For an action that
requires a broader transformation, such as **Add counterargument**, the action
takes precedence over Minimal's general correction/minimal-rephrasing scope;
the remaining budget rules still apply.

The selection bar also offers an **Intent menu** with eight pre-filled
contracts: **Make precise**, **Soften**, **Make concrete**, **Strengthen
reasoning**, **Question claim**, **Shorten without losing information**,
**Change sentence structure only**, and **Add counterargument**. Choosing an
action uses that contract for the request without changing the manual
picker’s selection and routes it through the same proposal → diff →
accept/reject path as a typed instruction; there is no second prompt or
request architecture. Action-specific intentions remain **Intent — not
verified**, while the shared protected-content rules stay in force. **Shorten
without losing information** also checks mechanically that the replacement is
shorter.

The AI panel header also has **</> Raw Prompt**. Enable it and start a round:
the exact serialized request is prepared as a read-only, selectable dry-run,
and no HTTP request is sent until **Send**. **Cancel** aborts the pending
attempt, including after **Send** while it is still in flight. Streaming and
each HTTP-400 non-streaming fallback attempt require their own confirmation. The view displays the exact reqwest body bytes, not a
re-serialized or pretty-printed copy, including the assembled system prompt,
context/history and active thinking and sampling fields. Each round has a
generation-scoped, per-tab snapshot route; delayed fallback snapshots cannot
overwrite a newer round. The body can contain document context, so it is kept
in memory only and is not logged or persisted. The inspector does not build a
second prompt; the same serialization boundary covers assistant and editor
transport identity tests.

The editor's **Variants** panel generates three structurally and stylistically
distinct alternatives from a selection, the whole document, or notes.
**Dialectical** mode requests exactly two opposing thesis/antithesis poles.
Generation uses the same read-only **Raw Prompt** confirmation as the other AI
rounds and never inserts into the draft. Each result is a selectable,
session-local node in the source tab: **Save** appends a manual edit as a child,
and **Branch selected** generates sub-variants from the current editable text
without changing the parent. **Discard** marks a node without deleting it so an
exact selected fragment can be stashed and later inserted at the caret. Variant
books and stashes are per tab and held in memory only; the existing proposal and
assistant response paths are unchanged. The separate **Tournament** panel names
variants and their intended effect, compares them with weighted criteria, and
recombines the best two before requiring an explicit final choice. Tournament
results never write the draft.

The **Context** panel marks a selection with **Exclude from context** or
**Freeze passage**. Exclusions are removed only from the projected model
context; the editor text stays unchanged. Frozen passages are passed to the
shared prompt assembler verbatim. Invalid or conflicting marks fail closed
instead of sending a partial context. A question prefixed with `/btw` remains
transient unless the user explicitly chooses **Add answer to context**.

The **Rhetorical controls** panel provides five bipolar, session-local
controls: directness, concreteness, confidence, emotionality and
cooperativeness. Weak, moderate and strong values become concrete generation
rules in the shared assembler; neutral values add nothing, and the assistant
transport is unchanged.

The **Tone radar** is a model-estimated preview, not a verified measurement.
A click previews Abstract/Concrete and Top-Down/Bottom-Up coordinates;
**Apply tone target** separately composes that target into the existing tone
slot for subsequent requests. It does not automatically alter a profile or
document. **Detect tone** uses a separate model call with neutral writing
controls and labels the returned explanation as unverified model output.

**Reverse styleguide** compares an explicit AI-draft/manual-edit pair. It
returns reviewable tone or taboo suggestions only; adding one to the style
profiles requires a separate **Apply** action. A changed pair invalidates the
previous suggestions.

The **Critique** panel offers explicit Language and Power, Skeptical Reader
and Structural Editor roles. **Scan for findings** marks deterministic,
heuristic signals for unsupported claims, clichés, configured taboo phrases
and passive evasion directly in the source buffer and lists them in a
read-only report. **Ask critic** sends the selected source through the same
inspected request boundary and shows the model's critique separately. Findings
are review signals, not verified violations; neither scan nor critique writes
the document or creates an edit proposal.

The proposal diff also has a granular review: each changed passage can be
accepted or rejected independently without writing the buffer. **Apply
approved** writes only the accepted subset; pending and rejected passages keep
their original text. **Accept all** remains the explicit whole-proposal action,
and partial applies retain both the original proposal and the applied subset in
history.

The persistent document graph stores directed revision, variant and synthesis
nodes in the application's XDG configuration directory. Explicit variant
actions and accepted proposal/plan changes add nodes with stable parent
identity; rejected proposals do not create revisions. The graph has no visual
editor and never overwrites a parent.

Nothing the AI produces touches the document by itself: every edit arrives as
a **proposal → diff → accept/reject**, each tab keeps its own pending
proposal when you switch away, and a question answer enters the text only
through the explicit **Insert at caret** act. In-flight results use a stable
tab identity: closing or reordering tabs cannot retarget them, and an
unlanded round remains recorded on its source document's thread.

The two surfaces are connected: the editor hands the current selection — or
the whole document — to the assistant, and the assistant header opens the
editor.

## Quick Start

```bash
cd native
cargo build
./target/debug/re-gestalt          # first run shows onboarding
```

System requirements: a GNOME/Wayland session, the GTK4 + libadwaita
development packages and gettext (the build compiles the app's GSettings
schema and its translation catalogs and embeds them in the binary —
settings live in GSettings (`com.gestalt.re`), no installation step).
Fedora: `sudo dnf install gtk4-devel libadwaita-devel gettext`.

## Headless pipe use

The headless boundary runs before GTK, onboarding or the normal settings
store. It reads a complete existing provider configuration without writing
it, requires non-empty UTF-8 stdin and an explicit output target, and never
writes a source document:

```bash
git diff | re-gestalt --headless --output stdout --type github-release --tone concise
git diff | re-gestalt --headless --output clipboard --instruction "Correct grammar" --compression 75
```

`--output` is required and must be `stdout` or `clipboard`. `--model` overrides
the configured model for one request. `--compression` accepts remaining-length
percentages from 50 through 99; 100 is a no-compression-override position and
must be combined with another instruction. Stdout receives only the model
result plus at most one trailing newline; diagnostics stay on stderr.

The interface ships in English, German, French, Spanish, Italian and Turkish,
switched live in Settings → General.

## Tests

```bash
cd native
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Repo-root gates: `npm run format:check` (prettier), `npm run audit:licenses`
(open-source dependencies only) and `bash scripts/secret-scan.sh` (the
credential guard). CI runs these gates on every push and pull request.

## Status

re.gestalt is a personal project in active development. This repository carries
the application code and its build/verification tooling; the documentation set
is in preparation for a future public pass. There is no tagged release yet.
