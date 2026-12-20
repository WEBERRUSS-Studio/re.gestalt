// ai.rs — OpenAI-compatible chat-completions API client.
//
// The couplings dissolve for the library shape:
//   - `load_config(app)` is NOT ported — the settings→AIConfig bridge lands
//     later. `AIConfig` is pub;
//     `AIConfig::default()` mirrors the original defaults so the contract shape
//     is documented.
//   - `app.emit("ai-stream-chunk", …)` becomes an unbounded std mpsc channel
//     of content deltas (the tray-bridge pattern: a send from the
//     async context never blocks; the main thread drains it).
//   - `crate::logger::log_internal` becomes eprintln! until the debug
//     logger routes it.
//   - The command wrappers of the original build are dropped — their pure
//     equivalents (`resolve_anchor` + `apply_resolved` / `resolve_plan`) are
//     pub and are what callers use.
//
// Everything else carries over verbatim: the SSE line protocol, the
// streaming→non-streaming fallback, the prompt-enforced edit/plan
// contracts, the robust JSON extractors, the anchor resolver, and the
// `similar` diff hunks.

use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::context::RequestProjection;
use crate::contracts::{self, ContractReport};
use crate::critique;
use crate::prompt_build::{self, PromptSelections};
use crate::sampling::{self, SamplingParams};
use crate::thinking;
use crate::tournament::{self, VariantDraft};
use crate::variants;

/// Overall timeout for a chat-completion request (connect + response).
/// Without this, a hanging API endpoint would block the send button
/// forever. 120 s covers slow local models (Ollama) with long outputs.
const AI_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// The user cancelled a prepared request before its bytes were sent (AW-11).
pub const REQUEST_CANCELLED: &str = "Request cancelled before sending";

/// Request body for the OpenAI Chat Completions API.
#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
    max_tokens: Option<u32>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    /// The thinking payload (DEC-0059): `chat_template_kwargs` +
    /// `reasoning_budget` ride the body ONLY when thinking is enabled —
    /// with it off both are `None` and the body serializes exactly as
    /// before the feature (the AW-03 no-op fence extends to the body).
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_budget: Option<i32>,
    /// The sampling payload (AW-05, DEC-0059): the preset's parameters
    /// at the root + the Ollama mirror in `options`. `Default` → every
    /// field `None`: the body carries exactly the keys it carried
    /// before the feature (the no-op fence extends).
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repetition_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<serde_json::Value>,
}

/// The two transport shapes an inspector can prepare (AW-11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestAttempt {
    Streaming,
    NonStreaming,
}

/// An owned, read-only snapshot of one prepared request attempt (AW-11).
/// `body` is the exact byte vector passed to reqwest after confirmation;
/// `tab_id` is transport correlation only and is never serialized. The body
/// can contain document context, so it is neither logged nor persisted.
#[derive(Debug, Clone)]
pub struct RequestSnapshot {
    pub body: Vec<u8>,
    pub tab_id: Option<u64>,
    pub sequence: u64,
    pub generation: u64,
    pub attempt: RequestAttempt,
}

impl RequestSnapshot {
    /// The exact serialized request as UTF-8 text. In particular, this does
    /// not parse and pretty-print a second JSON representation.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.body).expect("serialized JSON is UTF-8")
    }
}

/// The explicit choice for one prepared attempt. Nothing is sent on Cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestDecision {
    Confirm,
    Cancel,
}

/// Shared cancellation state for one inspector round. The decision channel
/// alone is not sufficient: Confirm may already be queued when Cancel or a
/// newer round arrives. This flag is checked again at the transport boundary.
#[derive(Clone)]
pub struct RequestCancellation {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    notify: std::sync::Arc<tokio::sync::Notify>,
    /// Linearizes Cancel with the first poll of reqwest's send future. A
    /// cancellation that wins this lock prevents the POST from starting;
    /// one that arrives later is after the send-start boundary.
    send_lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl RequestCancellation {
    fn new() -> Self {
        Self {
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            send_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    pub fn cancel(&self) {
        let guard = self.send_guard();
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        drop(guard);
        self.notify.notify_one();
    }

    fn send_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.send_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn ensure_active(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err(REQUEST_CANCELLED.to_string())
        } else {
            Ok(())
        }
    }

    async fn cancelled(&self) {
        if !self.is_cancelled() {
            self.notify.notified().await;
        }
    }
}

/// Per-round transport inspection state. The editor owns the snapshot
/// receiver and decision sender; the AI task owns this receiver and waits
/// before every streaming, blocking, or fallback attempt.
pub struct RequestInspector {
    generation: u64,
    sequence: u64,
    snapshot_tx: std::sync::mpsc::Sender<RequestSnapshot>,
    decision_rx: tokio::sync::mpsc::Receiver<RequestDecision>,
    cancellation: RequestCancellation,
}

impl RequestInspector {
    pub fn new(
        generation: u64,
        snapshot_tx: std::sync::mpsc::Sender<RequestSnapshot>,
        decision_rx: tokio::sync::mpsc::Receiver<RequestDecision>,
    ) -> Self {
        Self {
            generation,
            sequence: 0,
            snapshot_tx,
            decision_rx,
            cancellation: RequestCancellation::new(),
        }
    }

    /// The editor retains this handle so Cancel and a newer round can win
    /// even when a Confirm decision is already queued.
    pub fn cancellation(&self) -> RequestCancellation {
        self.cancellation.clone()
    }
}

/// Serialize the exact request value once and create its inspector snapshot.
/// The returned bytes are the body used by the transport; the snapshot keeps
/// those same bytes rather than reconstructing a JSON value.
fn serialize_request(
    request: &ChatRequest,
    tab_id: Option<u64>,
    attempt: RequestAttempt,
    generation: u64,
    sequence: u64,
) -> Result<(Vec<u8>, RequestSnapshot), String> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| format!("Failed to serialize AI request: {error}"))?;
    let snapshot = RequestSnapshot {
        body: bytes.clone(),
        tab_id,
        sequence,
        generation,
        attempt,
    };
    Ok((bytes, snapshot))
}

/// Prepare one attempt and, when an inspector is installed, wait for its
/// explicit decision. The caller sends the returned bytes unchanged.
async fn request_body(
    request: &ChatRequest,
    tab_id: Option<u64>,
    attempt: RequestAttempt,
    mut inspector: Option<&mut RequestInspector>,
) -> Result<Vec<u8>, String> {
    let (generation, sequence) = if let Some(inspector) = inspector.as_mut() {
        inspector.sequence += 1;
        (inspector.generation, inspector.sequence)
    } else {
        (0, 0)
    };
    let (bytes, snapshot) = serialize_request(request, tab_id, attempt, generation, sequence)?;
    if let Some(inspector) = inspector {
        inspector
            .snapshot_tx
            .send(snapshot)
            .map_err(|_| REQUEST_CANCELLED.to_string())?;
        let cancellation = inspector.cancellation.clone();
        let decision = tokio::select! {
            decision = inspector.decision_rx.recv() => decision,
            _ = cancellation.cancelled() => None,
        };
        return match decision {
            Some(RequestDecision::Confirm) => {
                // A Cancel or a newer round may have won while Confirm was
                // queued. Cancellation is terminal for this attempt.
                cancellation.ensure_active()?;
                Ok(bytes)
            }
            Some(RequestDecision::Cancel) | None => Err(REQUEST_CANCELLED.to_string()),
        };
    }
    Ok(bytes)
}

/// POST an already-serialized request body. Keeping this boundary shared
/// ensures the inspector and the wire request cannot drift apart.
async fn post_request_body(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    body: Vec<u8>,
    cancellation: Option<&RequestCancellation>,
) -> Result<reqwest::Response, String> {
    // This is deliberately the last check before reqwest starts the POST.
    // In particular, a late Confirm must not resurrect a cancelled round.
    if let Some(cancellation) = cancellation {
        cancellation.ensure_active()?;
    }
    let send = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {api_key}"))
        .body(body)
        .send();
    tokio::pin!(send);
    if let Some(cancellation) = cancellation {
        let mut send_started = false;
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(REQUEST_CANCELLED.to_string()),
            result = std::future::poll_fn(|cx| {
                if !send_started {
                    // Cancel takes the same lock. It therefore cannot slip
                    // between this check and the first send-future poll.
                    let _guard = cancellation.send_guard();
                    if cancellation.is_cancelled() {
                        return std::task::Poll::Ready(Err(REQUEST_CANCELLED.to_string()));
                    }
                    send_started = true;
                }
                match std::future::Future::poll(send.as_mut(), cx) {
                    std::task::Poll::Ready(Ok(response)) => {
                        std::task::Poll::Ready(Ok(response))
                    }
                    std::task::Poll::Ready(Err(error)) => std::task::Poll::Ready(Err(
                        format!("Network error: {error}"),
                    )),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            }) => result,
        }
    } else {
        send.await
            .map_err(|error| format!("Network error: {error}"))
    }
}

/// `stream_options` of the chat-completions request: ask the provider to
/// include the token usage in the FINAL stream chunk (OpenAI-compatible
/// streams send no usage without it — the status bar would lose the exact
/// token counters).
#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// One SSE line of a streaming chat completion. `usage` arrives on the
/// final chunk (when `include_usage` is set); `choices[].delta` carries the
/// text per token batch.
#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: Option<StreamDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamDelta {
    #[serde(default)]
    content: Option<String>,
}

/// Accumulates a streamed response from SSE lines. Pure logic (no I/O) so
/// the line protocol is unit-testable: `data:` lines are parsed, role-only
/// deltas and keep-alive comments (`: …`) are ignored, malformed payloads
/// are skipped, `data: [DONE]` ends the stream, and the final chunk's
/// usage is kept.
struct StreamAccumulator {
    content: String,
    usage: Option<Usage>,
    done: bool,
}

impl StreamAccumulator {
    fn new() -> Self {
        Self {
            content: String::new(),
            usage: None,
            done: false,
        }
    }

    /// Feeds one raw SSE line (without trailing newline) and returns the
    /// content deltas of that line (usually 0 or 1).
    fn feed_line(&mut self, line: &str) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        let line = line.trim();
        if !line.starts_with("data:") {
            return Vec::new();
        }
        let data = line["data:".len()..].trim();
        if data == "[DONE]" {
            self.done = true;
            return Vec::new();
        }
        let chunk: StreamChunk = match serde_json::from_str(data) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        if chunk.usage.is_some() {
            self.usage = chunk.usage;
        }
        let mut deltas = Vec::new();
        for choice in &chunk.choices {
            // Let-chain (edition 2024): the nested if-lets collapse into one
            // condition (clippy collapsible_if, measured 2026-12-15).
            if let Some(delta) = &choice.delta
                && let Some(content) = &delta.content
                && !content.is_empty()
            {
                self.content.push_str(content);
                deltas.push(content.clone());
            }
        }
        deltas
    }
}

#[derive(Debug, Clone, Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

/// Response body (non-streaming). `choices` is optional: some providers
/// return an error object WITHOUT a choices array — that must not be a
/// generic parse failure. `usage` is optional too — providers without token
/// accounting omit it (the status bar then shows elapsed time only).
#[derive(Debug, Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    error: Option<ApiError>,
    usage: Option<Usage>,
}

/// Token usage reported by the API (OpenAI `usage` object). Unknown
/// fields (e.g. `total_tokens`) are ignored by serde; missing counters
/// stay `None` (the status bar then shows elapsed time only).
#[derive(Debug, Deserialize)]
struct Usage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

/// Result of a chat-completion request: the processed content plus the
/// timing/token stats the UI displays in the status bar (elapsed time +
/// tokens/s).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PromptResult {
    pub content: String,
    pub elapsed_ms: u64,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    #[serde(default)]
    message: Option<ChatResponseMessage>,
}

#[derive(Debug, Deserialize)]
struct ChatResponseMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    message: String,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    // The provider's error type — surfaced via `message` only (the original).
    error_type: Option<String>,
}

/// AI service configuration for the request functions. The original build
/// loaded it from the settings file (`load_config(app)`); the native
/// settings→config bridge lands later — until then callers construct this
/// struct (the settings dialog will own it).
#[derive(Debug, Clone, PartialEq)]
pub struct AIConfig {
    pub api_endpoint: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
}

impl Default for AIConfig {
    /// Mirrors the `load_config` defaults — the contract shape until the
    /// real settings bridge lands.
    fn default() -> Self {
        Self {
            api_endpoint: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            model: "gpt-4o-mini".to_string(),
            temperature: 0.7,
            max_tokens: 2048,
        }
    }
}

/// The per-request overrides of [`send_prompt`] — the command's flat
/// arguments as one struct (owned strings: spawn-friendly, no lifetime
/// games inside the async task).
#[derive(Debug, Clone, Default)]
pub struct PromptOptions {
    /// The user's selected text. Empty = insert mode: the model generates
    /// purely from the instruction (no "Selected text" block).
    pub text: String,
    /// The user's request (the instruction).
    pub prompt: String,
    /// `None` → the empty system prompt. A settings-driven system prompt
    /// lands later (the `system_prompt` setting).
    pub system_prompt: Option<String>,
    /// `None` → `AIConfig::model`.
    pub model: Option<String>,
    /// `None` → `AIConfig::temperature`.
    pub temperature: Option<f32>,
    /// `None` → `AIConfig::max_tokens`.
    pub max_tokens: Option<u32>,
    /// The writing controls composed into the system prompt (DEC-0058).
    /// The default (nothing selected) is the no-op fence: the request
    /// is byte-identical to the pre-assembler shape.
    pub selections: PromptSelections,
}

/// Builds the full API URL from a user-configured endpoint and an API path.
/// Avoids a duplicated version prefix when the endpoint's LAST path segment
/// is `v1` (e.g. `https://api.openai.com/v1` + `/chat/completions`). The
/// endpoint is the API root; a gateway carrying its own path (e.g.
/// `…/v1/chat`) is out of scope.
fn build_api_url(endpoint: &str, path: &str) -> String {
    let base = endpoint.trim().trim_end_matches('/');
    // The base counts as versioned only when its LAST path segment is
    // exactly `v1` — `https://x/v1.0` must still get the `/v1` prefix
    // (`ends_with("/v1")` used to mangle it).
    let already_versioned = base.rsplit('/').next().is_some_and(|seg| seg == "v1");
    if already_versioned {
        format!("{base}{path}")
    } else {
        format!("{base}/v1{path}")
    }
}

/// Removes `<thinking>` blocks from the response (used by some models).
/// Handles BOTH closed blocks (`<thinking>…</thinking>`) and a trailing
/// UNCLOSED block: when the model is truncated by `max_tokens` mid-reasoning
/// the response ends with `<thinking>…` (no closing tag) — without this the
/// raw reasoning would leak into the user's document. The regex is compiled
/// once (static) — previously it was re-compiled on every call.
pub(crate) fn strip_thinking_tags(input: &str) -> String {
    static THINKING_RE: OnceLock<Regex> = OnceLock::new();
    let re = THINKING_RE.get_or_init(|| {
        Regex::new(r"(?s)<thinking>.*?(?:</thinking>|$)")
            .unwrap_or_else(|_| Regex::new(r"").unwrap())
    });
    let without_thinking = re.replace_all(input, "");
    without_thinking.trim().to_string()
}

/// Clamps the numeric AI request parameters to the ranges the provider
/// accepts. A request rejected for a bogus parameter would look to the user
/// like "the AI is broken", so bad values fall back to the defaults (which
/// mirror the settings defaults of 0.7 / 2048):
///  - `temperature` must be finite and within [0.0, 2.0] — a NaN/inf value
///    (e.g. a hand-edited config) would otherwise fail JSON
///    serialization or be rejected by the API;
///  - `max_tokens` of 0 is invalid (providers reject it or return empty), so
///    it falls back to the default.
fn sanitize_ai_params(temperature: f32, max_tokens: u32) -> (f32, u32) {
    let temp = if temperature.is_finite() && (0.0..=2.0).contains(&temperature) {
        temperature
    } else {
        0.7
    };
    let max = if max_tokens > 0 { max_tokens } else { 2048 };
    (temp, max)
}

/// The sampling body of one request (AW-05, DEC-0059): the selected
/// preset's parameters — sanitized through the SAME guard — at the root
/// and the Ollama mirror; `Default` → the config temperature and no new
/// keys (the no-op fence extends to the sampling fields).
fn sampling_body(sel: &PromptSelections, config: &AIConfig) -> sampling::SamplingBody {
    let (base_temp, _) = sanitize_ai_params(config.temperature, config.max_tokens);
    let preset = sel.sampling.map(|p| {
        let (t, _) = sanitize_ai_params(p.temperature, config.max_tokens);
        SamplingParams {
            temperature: t,
            ..p
        }
    });
    sampling::body(preset, base_temp)
}

/// Sends a prompt to the AI and returns the processed response plus the
/// timing/token stats (`PromptResult`).
///
/// STREAMING: the request uses `stream: true` — every content
/// delta is forwarded through `delta_tx` (the `ai-stream-chunk`
/// event's library shape), so the UI can show the text and the live
/// tokens/s rate while it arrives. Providers that reject the streaming
/// request (HTTP 400 before the first chunk, e.g. no `stream_options`
/// support) are retried non-streaming — the legacy behavior, so every
/// compatible endpoint keeps working.
pub async fn send_prompt(
    config: &AIConfig,
    opts: PromptOptions,
    delta_tx: std::sync::mpsc::Sender<String>,
) -> Result<PromptResult, String> {
    send_prompt_with_inspector(config, opts, delta_tx, None).await
}

/// The assistant transport with an optional pre-send inspector. The ordinary
/// `send_prompt` wrapper above keeps the assistant's existing behavior; the
/// inspector variant is shared by the transport identity tests and any future
/// assistant preview surface.
pub async fn send_prompt_with_inspector(
    config: &AIConfig,
    opts: PromptOptions,
    delta_tx: std::sync::mpsc::Sender<String>,
    mut inspector: Option<RequestInspector>,
) -> Result<PromptResult, String> {
    let used_model = opts.model.unwrap_or_else(|| config.model.clone());
    let request_tab_id = opts.selections.request_tab_id;
    // Sanitize the numeric parameters (clamps max_tokens=0 and out-of-range /
    // non-finite temperature) — a single choke point covering both the
    // caller-provided overrides and the config defaults.
    let (config_temp, used_max) = sanitize_ai_params(
        opts.temperature.unwrap_or(config.temperature),
        opts.max_tokens.unwrap_or(config.max_tokens),
    );
    // The sampling body (AW-05): the selected preset's parameters or the
    // config defaults. The per-round temperature override (if any) wins
    // over the preset — the preset replaces the sampling PROFILE, an
    // explicit round override is the user's stronger act.
    let sb = sampling_body(&opts.selections, config);
    let used_temp = if opts.temperature.is_some() {
        config_temp
    } else {
        sb.temperature
    };

    let started = std::time::Instant::now();
    eprintln!(
        "[re-gestalt] ai: request start: model={} endpoint={}",
        used_model, config.api_endpoint
    );

    // The base system prompt (DEC-0058): the writing controls compose
    // into it — with nothing selected the composition is byte-identical
    // to the plain base (the no-op fence).
    let system_prompt =
        prompt_build::compose_system(&opts.system_prompt.unwrap_or_default(), &opts.selections);

    let client = reqwest::Client::builder()
        .timeout(AI_REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builder");

    let messages = vec![
        ChatMessage {
            role: "system".to_string(),
            content: system_prompt,
        },
        ChatMessage {
            role: "user".to_string(),
            // Insert mode (empty text): do NOT send a "Selected text"
            // block — the model should generate purely from the
            // instruction.
            content: if opts.text.trim().is_empty() {
                format!("Instruction:\n{}", opts.prompt)
            } else {
                format!(
                    "Instruction:\n{}\n\nSelected text:\n{}",
                    opts.prompt, opts.text
                )
            },
        },
    ];

    let endpoint = build_api_url(&config.api_endpoint, "/chat/completions");

    // The thinking payload (DEC-0059): absent unless thinking is on.
    // The clone keeps the originals alive for the non-streaming retry
    // below — it carries the IDENTICAL request.
    let (chat_template_kwargs, reasoning_budget) = thinking::payload(
        opts.selections.thinking_enabled,
        opts.selections.thinking_depth,
    );

    let request = ChatRequest {
        model: used_model.clone(),
        messages: messages.clone(),
        temperature: used_temp,
        max_tokens: Some(used_max),
        stream: true,
        stream_options: Some(StreamOptions {
            include_usage: true,
        }),
        top_p: sb.top_p,
        chat_template_kwargs: chat_template_kwargs.clone(),
        reasoning_budget,
        top_k: sb.top_k,
        min_p: sb.min_p,
        presence_penalty: sb.presence_penalty,
        repeat_penalty: sb.repeat_penalty,
        repetition_penalty: sb.repetition_penalty,
        options: sb.options.clone(),
    };

    let body = request_body(
        &request,
        request_tab_id,
        RequestAttempt::Streaming,
        inspector.as_mut(),
    )
    .await?;
    let resp = post_request_body(
        &client,
        &endpoint,
        &config.api_key,
        body,
        inspector.as_ref().map(|inspector| &inspector.cancellation),
    )
    .await
    .map_err(|msg| {
        eprintln!(
            "[re-gestalt] ai: request failed after {:?}: {msg}",
            started.elapsed()
        );
        msg
    })?;

    let status = resp.status();

    if !status.is_success() {
        // The provider rejected the request before the first chunk.
        let body: serde_json::Value = resp
            .json()
            .await
            .unwrap_or(serde_json::json!({"error": {"message": "Unknown error"}}));

        let error_msg = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("API request failed")
            .to_string();

        if status != reqwest::StatusCode::BAD_REQUEST {
            // Only a 400 is treated as "no streaming support" below.
            // 401/404/429/5xx are REAL errors — retrying them non-
            // streaming burns the request timeout and logs a misleading
            // "Streaming rejected".
            return Err(format!(
                "API request failed ({}): {error_msg}",
                status.as_u16()
            ));
        }

        // The provider rejected the STREAMING request (400 — e.g. no
        // `stream_options` support). Log it and retry the identical
        // request non-streaming (legacy path, unchanged behavior), so
        // every compatible endpoint keeps working.
        eprintln!(
            "[re-gestalt] ai: streaming rejected ({}): {error_msg} — falling back to non-streaming",
            status.as_u16()
        );

        let fallback = ChatRequest {
            model: used_model,
            messages,
            temperature: used_temp,
            max_tokens: Some(used_max),
            stream: false,
            stream_options: None,
            top_p: sb.top_p,
            // The retry carries the IDENTICAL request — including the
            // thinking + sampling payloads (DEC-0059).
            chat_template_kwargs,
            reasoning_budget,
            top_k: sb.top_k,
            min_p: sb.min_p,
            presence_penalty: sb.presence_penalty,
            repeat_penalty: sb.repeat_penalty,
            repetition_penalty: sb.repetition_penalty,
            options: sb.options.clone(),
        };
        let body = request_body(
            &fallback,
            request_tab_id,
            RequestAttempt::NonStreaming,
            inspector.as_mut(),
        )
        .await?;
        return send_blocking(
            &endpoint,
            &config.api_key,
            body,
            inspector.as_ref().map(|inspector| &inspector.cancellation),
            started,
        )
        .await;
    }

    // The provider answered the streaming request with a PLAIN JSON body
    // (an error object, or a non-streamed payload) — parse it the blocking
    // way so the real error message surfaces (not a generic "empty
    // response").
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/event-stream")
        .to_string();
    if content_type.starts_with("application/json") {
        return handle_json_response(resp, started).await;
    }

    // SSE body: `data: {...}` lines until `data: [DONE]`. Bytes are buffered
    // until complete lines — a chunk boundary may split ANY byte (including
    // inside a multi-byte UTF-8 character), so only whole lines are decoded.
    let mut acc = StreamAccumulator::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut body_stream = resp.bytes_stream();
    while let Some(item) = body_stream.next().await {
        let bytes = item.map_err(|e| {
            let msg = format!("Stream error: {e}");
            eprintln!(
                "[re-gestalt] ai: stream failed after {:?}: {msg}",
                started.elapsed()
            );
            msg
        })?;
        pending.extend_from_slice(&bytes);
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            for delta in acc.feed_line(&line) {
                let _ = delta_tx.send(delta);
            }
        }
    }
    // A final line without a trailing newline (some providers).
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        for delta in acc.feed_line(&line) {
            let _ = delta_tx.send(delta);
        }
    }

    finish_result(acc.content, started, acc.usage)
}

/// The legacy NON-STREAMING request (fallback for providers that reject
/// streaming): POST + JSON response handling.
async fn send_blocking(
    endpoint: &str,
    api_key: &str,
    body: Vec<u8>,
    cancellation: Option<&RequestCancellation>,
    started: std::time::Instant,
) -> Result<PromptResult, String> {
    let client = reqwest::Client::builder()
        .timeout(AI_REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builder");
    let resp = post_request_body(&client, endpoint, api_key, body, cancellation)
        .await
        .map_err(|msg| {
            eprintln!(
                "[re-gestalt] ai: request failed after {:?}: {msg}",
                started.elapsed()
            );
            msg
        })?;
    handle_json_response(resp, started).await
}

/// Reads + parses an ALREADY-RECEIVED non-streaming response: HTTP error
/// mapping, the in-body API error object, the empty-choices failure — then
/// the shared post-processing.
async fn handle_json_response(
    resp: reqwest::Response,
    started: std::time::Instant,
) -> Result<PromptResult, String> {
    let status = resp.status();

    if !status.is_success() {
        let body: serde_json::Value = resp
            .json()
            .await
            .unwrap_or(serde_json::json!({"error": {"message": "Unknown error"}}));

        let error_msg = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("API request failed")
            .to_string();

        let msg = format!("API Error ({}): {}", status.as_u16(), error_msg);
        eprintln!(
            "[re-gestalt] ai: request failed after {:?}: {msg}",
            started.elapsed()
        );
        return Err(msg);
    }

    let chat_resp: ChatResponse = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {e}"))?;

    // Some providers return {"error": {...}} (without choices) even on
    // success-ish status codes — surface the API error message.
    if let Some(err) = &chat_resp.error {
        return Err(format!("API Error: {}", err.message));
    }

    let choice = chat_resp
        .choices
        .first()
        .and_then(|c| c.message.as_ref())
        .ok_or("No response generated (empty choices list)")?;

    finish_result(choice.content.clone(), started, chat_resp.usage)
}

/// Shared post-processing for BOTH request paths (streaming + fallback):
/// strip thinking tags, reject an empty result, log, build the
/// `PromptResult` the UI displays (elapsed time + token stats).
fn finish_result(
    raw: String,
    started: std::time::Instant,
    usage: Option<Usage>,
) -> Result<PromptResult, String> {
    let processed = strip_thinking_tags(&raw);

    // An EMPTY response (after stripping thinking tags) is a FAILURE, not a
    // success: in standard (destructive) mode an empty string would silently
    // REPLACE the user's selection with nothing (data loss), and in
    // non-destructive mode it would show a blank "Response:" card. Report an
    // error so the UI tells the user the model produced nothing.
    if processed.is_empty() {
        let msg = "The AI returned an empty response (no content)".to_string();
        eprintln!(
            "[re-gestalt] ai: request produced no content after {:?}",
            started.elapsed()
        );
        return Err(msg);
    }
    let (prompt_tokens, completion_tokens) = usage
        .map(|u| (u.prompt_tokens, u.completion_tokens))
        .unwrap_or((None, None));
    eprintln!(
        "[re-gestalt] ai: request ok: {} chars, {} completion tokens in {:?}",
        processed.len(),
        completion_tokens.map_or("?".to_string(), |t| t.to_string()),
        started.elapsed()
    );
    Ok(PromptResult {
        content: processed,
        elapsed_ms: started.elapsed().as_millis() as u64,
        prompt_tokens,
        completion_tokens,
    })
}

// ---------------------------------------------------------------------------
// Edit contract: selection -> instruction -> LLM proposal -> diff.
//
// The main risk is half-valid JSON from "OpenAI-compatible" local
// models (Ollama variants have inconsistent JSON-mode behaviour), so the
// contract is PROMPT-ENFORCED, never tool-calling: the system prompt demands
// a single JSON object `{ "replacement": "…" }`, and a robust extractor
// pulls that object out of whatever the model actually returned (fenced
// blocks, prose around it, thinking tags, several objects). A response that
// yields no well-formed replacement is the explicit error
// `invalid_edit_response` — the UI never guesses.
//
// The diff is computed HERE (the `similar` crate — pure Rust, Apache-2.0):
// the UI only paints the hunks, so both sides agree on what changed.
// ---------------------------------------------------------------------------

/// System prompt of the edit contract. Enforces the JSON shape; the
/// extractor below tolerates every deviation short of "no object at all".
const EDIT_SYSTEM_PROMPT: &str = "\
You are a Markdown editing assistant for a text editor. You receive a \
selected text from a Markdown document, the context around it, and an \
instruction. Reply with ONE JSON object and nothing else: \
{\"replacement\": \"...\"}\n\
Rules:\n\
- \"replacement\" is the new text that replaces the selected text. \
Newlines inside the string must be escaped as \\n.\n\
- Reply with the JSON object only: no prose, no markdown code fences, \
no explanations before or after it.\n\
- Do not include the surrounding context in the replacement — it must \
replace the selection alone.\n\
- Keep the Markdown style of the document.";

/// One diff hunk of the edit proposal: the OLD and NEW text of a run of
/// lines, tagged with what happened to them. The UI paints
/// them as a unified diff; it never computes a diff itself.
/// `Deserialize` (UX-07): the thread store persists proposals — a
/// re-shown proposal re-displays its diff from disk. Additive derive,
/// the contract's shape is unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    /// `"equal"` (unchanged), `"removed"` (old only), `"added"` (new only).
    pub kind: String,
    pub old: String,
    pub new: String,
    /// For a REWRITE pair — an adjacent
    /// removed/added hunk — the word-level diff of the two sides. The
    /// LINE hunks stay the structure; these spans only say WHICH words
    /// inside a changed line actually differ. Empty for equal hunks and
    /// for pure add/remove (nothing to disambiguate). Concatenating one
    /// side's spans reproduces that side's text exactly.
    #[serde(default)]
    pub words_old: Vec<WordSpan>,
    #[serde(default)]
    pub words_new: Vec<WordSpan>,
}

/// One word-level span inside a changed hunk: `"equal"` (the
/// word survived the rewrite) or `"removed"` / `"added"` (it did not).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordSpan {
    pub kind: String,
    pub text: String,
}

/// The owned-by-borrow inputs of one targeted edit round. Grouping them
/// keeps the inspector-aware transport signature small without changing the
/// existing public `propose_edit_stream` API.
#[derive(Debug, Clone, Copy)]
pub struct EditRound<'a> {
    selection: &'a str,
    before: &'a str,
    after: &'a str,
    instruction: &'a str,
}

impl<'a> EditRound<'a> {
    pub fn new(selection: &'a str, before: &'a str, after: &'a str, instruction: &'a str) -> Self {
        Self {
            selection,
            before,
            after,
            instruction,
        }
    }
}

/// The edit proposal: the extracted replacement plus the
/// line diff of selection vs replacement (hunks the diff panel renders).
/// `Deserialize` (UX-07): the thread store persists proposals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditProposal {
    pub replacement: String,
    pub diff: Vec<DiffHunk>,
    /// The contract validation report, when a contract was selected.
    /// Additive and optional so old thread files still deserialize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_report: Option<ContractReport>,
}

/// Error code the UI maps to its `invalid_edit_response` case.
pub const INVALID_EDIT_RESPONSE: &str = "invalid_edit_response";

/// Robustly extracts the `replacement` string from a raw model response.
///
/// Tries, in order: the response as-is, a fenced ``` block (any language
/// tag), then the FIRST well-formed JSON object found by a brace scan that
/// is string-aware. Thinking tags are stripped first (the existing
/// `strip_thinking_tags`). The object must carry a `replacement` STRING
/// field — anything else is `Err(INVALID_EDIT_RESPONSE)`.
fn extract_replacement(raw: &str) -> Result<String, String> {
    let cleaned = strip_thinking_tags(raw);

    for candidate in json_candidates(&cleaned) {
        // Let-chain (edition 2024): see feed_line — the nested if-lets
        // collapse into one condition.
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&candidate)
            && let Some(replacement) = value.get("replacement").and_then(|r| r.as_str())
        {
            return Ok(replacement.to_string());
        }
    }
    Err(INVALID_EDIT_RESPONSE.to_string())
}

/// Every JSON-object candidate in `text`, best first: fenced code blocks
/// (```…``` / ```json …```), the whole text, then brace-scanned objects.
/// The brace scan is string-aware (a `{` inside a JSON string literal does
/// not open an object) and returns objects at brace depth 0 of each span.
pub(crate) fn json_candidates(text: &str) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();

    // Fenced blocks — the shape most models fall into out of habit.
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_open = &rest[start + 3..];
        // Skip the language tag line, if any.
        let body_start = match after_open.find('\n') {
            Some(nl) => nl + 1,
            None => break,
        };
        let body = &after_open[body_start..];
        match body.find("```") {
            Some(end) => {
                candidates.push(body[..end].trim().to_string());
                rest = &body[end + 3..];
            }
            None => break,
        }
    }

    // The whole text (already a clean object).
    candidates.push(cleaned_trim(text));

    // Brace-scanned objects (string-aware).
    candidates.extend(brace_scan_objects(text));

    candidates
}

fn cleaned_trim(text: &str) -> String {
    text.trim().to_string()
}

/// Scans for top-level `{…}` spans, skipping over JSON string literals so
/// braces inside strings do not confuse the depth counter. Returns each
/// span verbatim; `extract_replacement` validates them by parsing.
fn brace_scan_objects(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut objects = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '{' {
            i += 1;
            continue;
        }
        // Scan to the matching close brace.
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let start = i;
        let mut j = i;
        while j < chars.len() {
            let c = chars[j];
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
            } else if c == '"' {
                in_string = true;
            } else if c == '{' {
                depth += 1;
            } else if c == '}' {
                depth -= 1;
                if depth == 0 {
                    objects.push(chars[start..=j].iter().collect::<String>());
                    break;
                }
            }
            j += 1;
        }
        i = if j < chars.len() { j + 1 } else { chars.len() };
    }
    objects
}

/// Line diff of the selection vs the replacement, collapsed into hunks:
/// consecutive equal/removed/added lines merge into ONE hunk each. Empty
/// context lines are kept — the diff panel shows the selection's shape.
fn diff_selection(old: &str, new: &str) -> Vec<DiffHunk> {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(old, new);
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut buf_old = String::new();
    let mut buf_new = String::new();
    let mut kind = String::new();

    fn flush(hunks: &mut Vec<DiffHunk>, kind: &mut String, old: &mut String, new: &mut String) {
        if !kind.is_empty() {
            hunks.push(DiffHunk {
                kind: kind.clone(),
                old: std::mem::take(old),
                new: std::mem::take(new),
                words_old: Vec::new(),
                words_new: Vec::new(),
            });
            kind.clear();
        }
    }

    for change in diff.iter_all_changes() {
        let (tag, value) = (change.tag(), change.value());
        let next = match tag {
            ChangeTag::Equal => "equal",
            ChangeTag::Delete => "removed",
            ChangeTag::Insert => "added",
        };
        if next != kind {
            flush(&mut hunks, &mut kind, &mut buf_old, &mut buf_new);
            kind.push_str(next);
        }
        match tag {
            ChangeTag::Equal => {
                buf_old.push_str(value);
                buf_new.push_str(value);
            }
            ChangeTag::Delete => buf_old.push_str(value),
            ChangeTag::Insert => buf_new.push_str(value),
        }
    }
    flush(&mut hunks, &mut kind, &mut buf_old, &mut buf_new);
    // An adjacent removed+added pair is a REWRITE
    // — attach the word-level spans to both sides. The line structure
    // the panel paints does not change; only "which words really moved"
    // becomes visible. Pure removed/added runs stay empty.
    for i in 0..hunks.len().saturating_sub(1) {
        let pair = match (hunks[i].kind.as_str(), hunks[i + 1].kind.as_str()) {
            ("removed", "added") => Some((i, i + 1)),
            ("added", "removed") => Some((i + 1, i)),
            _ => None,
        };
        if let Some((removed_side, added_side)) = pair {
            let (words_old, words_new) =
                word_spans(&hunks[removed_side].old, &hunks[added_side].new);
            hunks[removed_side].words_old = words_old;
            hunks[added_side].words_new = words_new;
        }
    }
    hunks
}

/// The word diff inside a changed hunk pair (the UI never
/// diffs, it paints what THIS computed): `similar`'s word tokenizer,
/// with same-kind tokens merged (a word and its whitespace become ONE
/// span — the panel highlights the run, not the token). Concatenating
/// one side's spans reproduces that side exactly.
pub fn word_spans(old: &str, new: &str) -> (Vec<WordSpan>, Vec<WordSpan>) {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_words(old, new);
    let mut old_spans: Vec<WordSpan> = Vec::new();
    let mut new_spans: Vec<WordSpan> = Vec::new();

    fn push(spans: &mut Vec<WordSpan>, kind: &str, value: &str) {
        if kind == "equal"
            && let Some(last) = spans.last_mut()
            && last.kind == "equal"
        {
            last.text.push_str(value);
            return;
        }
        spans.push(WordSpan {
            kind: kind.to_string(),
            text: value.to_string(),
        });
    }

    for change in diff.iter_all_changes() {
        let (kind, value) = match change.tag() {
            ChangeTag::Equal => ("equal", change.value()),
            ChangeTag::Delete => ("removed", change.value()),
            ChangeTag::Insert => ("added", change.value()),
        };
        match change.tag() {
            ChangeTag::Equal => {
                push(&mut old_spans, kind, value);
                push(&mut new_spans, kind, value);
            }
            ChangeTag::Delete => push(&mut old_spans, kind, value),
            ChangeTag::Insert => push(&mut new_spans, kind, value),
        }
    }
    (old_spans, new_spans)
}

/// One chat round-trip returning the RAW assistant text (the edit and
/// plan contracts post-process it themselves). Streaming
/// suggestions: with a `delta_tx` the request uses `stream: true` and
/// forwards every content delta as it arrives — the editor shows the
/// model writing while the JSON extractor still waits for completion.
/// A provider that rejects the STREAMING request (HTTP 400 before the
/// first chunk) is retried non-streaming — the non-streaming fallback
/// stays for every caller (and `delta_tx = None` is the plain
/// non-streaming round the assistant-less flows always used). The SSE
/// body handling is the send_prompt machinery: bytes buffered until
/// whole lines (a chunk boundary may split any byte, including inside
/// a multi-byte character), the shared `StreamAccumulator`,
/// `data: [DONE]` ends the stream, a plain-JSON answer to a stream
/// request is parsed the blocking way.
async fn chat_raw_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    messages: Vec<ChatMessage>,
    delta_tx: Option<&std::sync::mpsc::Sender<String>>,
    mut inspector: Option<RequestInspector>,
) -> Result<String, String> {
    // The sampling body (AW-05): the preset's parameters or the config
    // defaults (sanitized); the temperature rides the body with them.
    let sb = sampling_body(sel, config);
    let used_temp = sb.temperature;
    let (_, used_max) = sanitize_ai_params(config.temperature, config.max_tokens);
    // The thinking payload (DEC-0059): absent unless thinking is on.
    let (chat_template_kwargs, reasoning_budget) =
        thinking::payload(sel.thinking_enabled, sel.thinking_depth);
    let client = reqwest::Client::builder()
        .timeout(AI_REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builder");
    let endpoint = build_api_url(&config.api_endpoint, "/chat/completions");

    if let Some(delta_tx) = delta_tx {
        let request = ChatRequest {
            model: config.model.clone(),
            messages: messages.clone(),
            temperature: used_temp,
            max_tokens: Some(used_max),
            stream: true,
            // No stream_options: proposals need no usage line, and
            // omitting it gives fewer providers a reason to 400 (the
            // assistant's include_usage path keeps its own fallback).
            stream_options: None,
            top_p: sb.top_p,
            chat_template_kwargs,
            reasoning_budget,
            top_k: sb.top_k,
            min_p: sb.min_p,
            presence_penalty: sb.presence_penalty,
            repeat_penalty: sb.repeat_penalty,
            repetition_penalty: sb.repetition_penalty,
            options: sb.options.clone(),
        };
        let body = request_body(
            &request,
            sel.request_tab_id,
            RequestAttempt::Streaming,
            inspector.as_mut(),
        )
        .await?;
        let resp = post_request_body(
            &client,
            &endpoint,
            &config.api_key,
            body,
            inspector.as_ref().map(|inspector| &inspector.cancellation),
        )
        .await?;

        if resp.status() == reqwest::StatusCode::BAD_REQUEST {
            // Streaming rejected before the first chunk — the legacy
            // non-streaming round, unchanged behavior.
            eprintln!("[re-gestalt] ai: streaming rejected (400) — falling back to non-streaming");
            return chat_raw_blocking_with_inspector(
                &client, &endpoint, config, sel, messages, inspector,
            )
            .await;
        }
        if !resp.status().is_success() {
            return Err(api_error_message(resp).await);
        }

        // A PLAIN JSON answer to a stream request: parse it the blocking
        // way so the real error (or content) surfaces.
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/event-stream")
            .to_string();
        if content_type.starts_with("application/json") {
            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| format!("Failed to parse API response: {e}"))?;
            return Ok(raw_content_of(&body));
        }

        let mut acc = StreamAccumulator::new();
        let mut pending: Vec<u8> = Vec::new();
        let mut body_stream = resp.bytes_stream();
        while let Some(item) = body_stream.next().await {
            let bytes = item.map_err(|e| format!("Stream error: {e}"))?;
            pending.extend_from_slice(&bytes);
            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                for delta in acc.feed_line(&line) {
                    let _ = delta_tx.send(delta);
                }
            }
        }
        if !pending.is_empty() {
            let line = String::from_utf8_lossy(&pending);
            for delta in acc.feed_line(&line) {
                let _ = delta_tx.send(delta);
            }
        }
        return Ok(acc.content);
    }

    chat_raw_blocking_with_inspector(&client, &endpoint, config, sel, messages, inspector).await
}

async fn chat_raw_blocking_with_inspector(
    client: &reqwest::Client,
    endpoint: &str,
    config: &AIConfig,
    sel: &PromptSelections,
    messages: Vec<ChatMessage>,
    mut inspector: Option<RequestInspector>,
) -> Result<String, String> {
    // Recompute the same deterministic values as the streaming caller;
    // keeping them out of this helper's signature avoids a parallel parameter
    // source while the retry still carries the identical payload.
    let sb = sampling_body(sel, config);
    let used_temp = sb.temperature;
    let (_, used_max) = sanitize_ai_params(config.temperature, config.max_tokens);
    // The thinking payload (DEC-0059): absent unless thinking is on.
    let (chat_template_kwargs, reasoning_budget) =
        thinking::payload(sel.thinking_enabled, sel.thinking_depth);
    // The sampling body (AW-05) is the same deterministic value as the
    // streaming round — the retry carries the identical request.
    let request = ChatRequest {
        model: config.model.clone(),
        messages,
        temperature: used_temp,
        max_tokens: Some(used_max),
        stream: false,
        stream_options: None,
        top_p: sb.top_p,
        chat_template_kwargs,
        reasoning_budget,
        top_k: sb.top_k,
        min_p: sb.min_p,
        presence_penalty: sb.presence_penalty,
        repeat_penalty: sb.repeat_penalty,
        repetition_penalty: sb.repetition_penalty,
        options: sb.options.clone(),
    };
    let body = request_body(
        &request,
        sel.request_tab_id,
        RequestAttempt::NonStreaming,
        inspector.as_mut(),
    )
    .await?;
    let resp = post_request_body(
        client,
        endpoint,
        &config.api_key,
        body,
        inspector.as_ref().map(|inspector| &inspector.cancellation),
    )
    .await?;
    if !resp.status().is_success() {
        return Err(api_error_message(resp).await);
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse API response: {e}"))?;
    Ok(raw_content_of(&body))
}

async fn api_error_message(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({"error": {"message": "Unknown error"}}));
    let error_msg = body
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or("API request failed")
        .to_string();
    format!("API request failed ({}): {error_msg}", status.as_u16())
}

fn raw_content_of(body: &serde_json::Value) -> String {
    body.get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// The chat call (UX-07, DEC-0057 §4.3a) — the ONLY new AI shape.
// ---------------------------------------------------------------------------
//
// A free-text streaming round mirroring `send_prompt`'s plumbing (the
// `chat_raw` machinery: streaming with the non-streaming fallback) but
// with a chat system prompt instead of an edit/plan contract. It
// returns TEXT — never JSON, never a buffer write: the trust boundary
// (DEC-0057 §7) is answered at the module boundary — a Question turn's
// answer is a String for the panel, and applying it would be a future
// explicit act, never automatic. The edit and plan contracts are NOT
// touched: routing by scope keeps the two proven contracts intact.

/// The chat system prompt: a free-text Q&A round about the document.
const CHAT_SYSTEM_PROMPT: &str = "\
You are a Markdown editing assistant for a text editor. The user asks \
you a question about their document; answer it directly. You do NOT \
edit the document: reply with free-form text only, no JSON, no \
replacement objects, no edit lists.";

/// The chat request's messages (PURE — the assembly the tests pin):
/// the chat system prompt COMPOSED with the writing controls (DEC-0058:
/// the instructions ride the system message only), the thread history
/// as role/content pairs (`history::history_context` produces them —
/// the history stays BELOW the injections), then the current context +
/// the question. No JSON-contract marker ever rides a chat round — the
/// answer is free text. An empty context (no document loaded) carries
/// the question alone.
pub fn chat_messages(
    sel: &PromptSelections,
    history: &[(String, String)],
    context: &str,
    instruction: &str,
) -> Vec<(String, String)> {
    let mut messages = vec![(
        "system".to_string(),
        prompt_build::compose_system(CHAT_SYSTEM_PROMPT, sel),
    )];
    messages.extend_from_slice(history);
    let user = if context.trim().is_empty() {
        format!("Question:\n{instruction}")
    } else {
        format!("Context:\n---\n{context}\n---\n\nQuestion:\n{instruction}")
    };
    messages.push(("user".to_string(), user));
    messages
}

/// The chat call: a free-text streaming round about the document. The
/// deltas ride `delta_tx` as they arrive (the UI paints the answer
/// writing); the returned `String` is the full answer (thinking tags
/// stripped — the same post-processing the contracts apply).
pub async fn send_chat(
    config: &AIConfig,
    sel: &PromptSelections,
    history: &[(String, String)],
    context: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
) -> Result<String, String> {
    send_chat_with_inspector(config, sel, history, context, instruction, delta_tx, None).await
}

/// The chat transport with an optional pre-send inspector (AW-11).
pub async fn send_chat_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    history: &[(String, String)],
    context: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
    inspector: Option<RequestInspector>,
) -> Result<String, String> {
    let messages: Vec<ChatMessage> = chat_messages(sel, history, context, instruction)
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    let raw = chat_raw_with_inspector(config, sel, messages, delta_tx.as_ref(), inspector).await?;
    Ok(strip_thinking_tags(&raw))
}

/// Read-only role critique through the same serialized transport and
/// inspector as chat. The messages are assembled by `critique::messages`;
/// the returned string is report text and is never parsed as an edit.
pub async fn send_critique_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    role: critique::CritiqueRole,
    source: &str,
    inspector: Option<RequestInspector>,
) -> Result<String, String> {
    let messages: Vec<ChatMessage> = critique::messages(sel, role, source)
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    let raw = chat_raw_with_inspector(config, sel, messages, None, inspector).await?;
    Ok(strip_thinking_tags(&raw))
}

/// Analysis requests must not inherit the editor's writing controls. Keep
/// only the transport correlation id so the inspector can route the attempt;
/// tone and reverse-styleguide analysis are independent of transformation,
/// style, sampling and thinking state.
fn neutral_analysis_selections(sel: &PromptSelections) -> PromptSelections {
    PromptSelections {
        request_tab_id: sel.request_tab_id,
        ..PromptSelections::default()
    }
}

/// Estimate the two tone-radar coordinates through the shared transport.
/// Detection uses neutral writing controls so an active target cannot steer
/// its own estimate. The structured response is validated before it reaches
/// the UI; it remains a model estimate, not a verified measurement.
pub async fn detect_tone_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
    inspector: Option<RequestInspector>,
) -> Result<crate::tone::ToneEstimate, String> {
    if source.trim().is_empty() {
        return Err("Tone detection requires non-empty source text".to_string());
    }
    let detection_selections = neutral_analysis_selections(sel);
    let messages: Vec<ChatMessage> = crate::tone::messages(source)
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    let raw =
        chat_raw_with_inspector(config, &detection_selections, messages, None, inspector).await?;
    crate::tone::parse_estimate(&strip_thinking_tags(&raw))
}

pub async fn detect_tone(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
) -> Result<crate::tone::ToneEstimate, String> {
    detect_tone_with_inspector(config, sel, source, None).await
}

/// Reverse-styleguide extraction uses its own explicit before/after pair.
/// It never reuses EditRound's surrounding-context fields and never writes a
/// profile; the editor presents the validated suggestions for approval.
pub async fn suggest_styleguide_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    before: &str,
    after: &str,
    inspector: Option<RequestInspector>,
) -> Result<Vec<crate::styleguide::StyleguideRule>, String> {
    let messages: Vec<ChatMessage> = crate::styleguide::messages(before, after)?
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    let request_selections = neutral_analysis_selections(sel);
    let raw =
        chat_raw_with_inspector(config, &request_selections, messages, None, inspector).await?;
    crate::styleguide::parse_suggestions(&raw)
}

/// Generate a validated set of independent variants. This deliberately uses
/// the same `chat_raw_with_inspector` transport as chat/edit/plan: the inspector
/// snapshot is the exact serialized body sent after confirmation, including a
/// non-streaming fallback attempt.
pub async fn generate_variants_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
    notes: &str,
    mode: variants::VariantMode,
    inspector: Option<RequestInspector>,
) -> Result<Vec<variants::GeneratedVariant>, String> {
    let messages: Vec<ChatMessage> = variants::messages(sel, source, notes, mode)
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    // Variants are a structured, non-streaming contract. Streaming JSON would
    // expose half-written alternatives and make the inspector retry contract
    // needlessly difficult to reason about.
    let raw = chat_raw_with_inspector(config, sel, messages, None, inspector).await?;
    let raw = strip_thinking_tags(&raw);
    variants::parse_generated(&raw, mode)
}

/// The edit contract's messages (PURE — the assembly the tests pin):
/// the edit system prompt COMPOSED with the writing controls (DEC-0058),
/// then the context/selection/instruction user block.
fn edit_messages(
    sel: &PromptSelections,
    selection: &str,
    before: &str,
    after: &str,
    instruction: &str,
) -> Vec<ChatMessage> {
    let user_content = format!(
        "Context before the selection:\n---\n{}\n---\nSelected text:\n---\n{}\n---\nContext after the selection:\n---\n{}\n---\n\nInstruction:\n{}\n\nReply with the JSON object only.",
        before, selection, after, instruction
    );

    vec![
        ChatMessage {
            role: "system".to_string(),
            content: prompt_build::compose_system(EDIT_SYSTEM_PROMPT, sel),
        },
        ChatMessage {
            role: "user".to_string(),
            content: user_content,
        },
    ]
}

/// Build the proposal and its contract report in one pure step. Keeping
/// this separate from transport makes the violation-surfacing contract
/// testable without a network or a display.
fn edit_proposal(sel: &PromptSelections, selection: &str, replacement: String) -> EditProposal {
    let diff = diff_selection(selection, &replacement);
    let contract_report = sel
        .contract
        .as_ref()
        .map(|contract| contracts::validate(contract, selection, &replacement));
    EditProposal {
        replacement,
        diff,
        contract_report,
    }
}

/// Turn an explicitly chosen variant into the same reviewable proposal shape
/// as an AI edit. No contract is silently inherited from another flow, and
/// the caller still has to Accept before the buffer changes.
pub fn proposal_from_replacement(selection: &str, replacement: String) -> EditProposal {
    EditProposal {
        diff: diff_selection(selection, &replacement),
        replacement,
        contract_report: None,
    }
}

/// The edit contract. `selection` is the text the user
/// marked in the editor, `before`/`after` its surrounding context (the
/// window the UI sends), `instruction` the user's request. Returns
/// the extracted replacement + the diff hunks — or
/// `invalid_edit_response` when the model produced no usable object.
pub async fn propose_edit(
    config: &AIConfig,
    sel: &PromptSelections,
    selection: &str,
    before: &str,
    after: &str,
    instruction: &str,
) -> Result<EditProposal, String> {
    propose_edit_stream(config, sel, selection, before, after, instruction, None).await
}

/// The edit contract WITH live streaming: `delta_tx` forwards
/// every content delta as it arrives (the editor paints the model
/// writing); the extraction and the diff run when the stream completes,
/// unchanged. Providers that reject the streaming request retry
/// non-streaming inside `chat_raw` — the fallback stays.
pub async fn propose_edit_stream(
    config: &AIConfig,
    sel: &PromptSelections,
    selection: &str,
    before: &str,
    after: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
) -> Result<EditProposal, String> {
    propose_edit_stream_with_inspector(
        config,
        sel,
        EditRound::new(selection, before, after, instruction),
        delta_tx,
        None,
    )
    .await
}

/// The edit transport with an optional pre-send inspector (AW-11).
pub async fn propose_edit_stream_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    round: EditRound<'_>,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
    inspector: Option<RequestInspector>,
) -> Result<EditProposal, String> {
    let started = std::time::Instant::now();

    let messages = edit_messages(
        sel,
        round.selection,
        round.before,
        round.after,
        round.instruction,
    );

    // The round streams when a delta channel is given (the editor's
    // live suggestion view); extraction still runs on COMPLETION only —
    // a half-streamed JSON object is exactly the failure mode this
    // contract exists to survive, and the extractor is unchanged.
    let raw = chat_raw_with_inspector(config, sel, messages, delta_tx.as_ref(), inspector).await?;

    let replacement = extract_replacement(&raw)?;
    let proposal = edit_proposal(sel, round.selection, replacement);
    eprintln!(
        "[re-gestalt] ai: edit proposal ok: {} -> {} chars, {} hunks in {:?}",
        round.selection.len(),
        proposal.replacement.len(),
        proposal.diff.len(),
        started.elapsed()
    );
    Ok(proposal)
}

// ---------------------------------------------------------------------------
// Plan mode: one instruction → a list of edits anchored by CONTEXT.
//
// The contract never carries offsets: the LLM returns
// `edits: [{ context_before, old, new, context_after }]`, and the anchor
// resolver turns each edit into a byte range — exactly one match → the
// edit; several or none → the edit comes back "unclear" for the UI to ask
// about. Guessing is never an option. After every applied edit the
// remaining anchors are re-resolved against the NEW document, so a stale
// anchor surfaces as unclear instead of corrupting the text.
// ---------------------------------------------------------------------------

/// System prompt of the plan contract — same no-tool-calling stance as the
/// single-edit contract: prompt-enforced JSON + robust extraction.
const PLAN_SYSTEM_PROMPT: &str = "\
You are a Markdown editing assistant for a text editor. You receive a \
Markdown document and an instruction that may require several changes. \
Reply with ONE JSON object and nothing else: \
{\"edits\": [{\"context_before\": \"...\", \"old\": \"...\", \"new\": \"...\", \
\"context_after\": \"...\"}]}\n\
Rules:\n\
- Each object is ONE change step. \"old\" must be copied VERBATIM from \
the document — the text to replace.\n\
- \"context_before\" / \"context_after\" are short verbatim excerpts \
around \"old\" that identify WHICH occurrence to change.\n\
- \"new\" is the replacement text. Newlines inside strings must be \
escaped as \\n.\n\
- Reply with the JSON object only: no prose, no markdown code fences, \
no explanations before or after it.\n\
- Keep the Markdown style of the document.";

/// One planned edit as the model returned it: context anchors, no offsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedEdit {
    pub context_before: String,
    pub old: String,
    pub new: String,
    pub context_after: String,
}

/// A planned edit after the anchor resolver ran against the document.
/// `Deserialize` (UX-07): the thread store persists plans — a re-shown
/// plan re-displays from disk. Additive derive, the contract's shape
/// is unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedEdit {
    pub edit: PlannedEdit,
    /// `"unique"` (applyable), `"ambiguous"` (several matches — ask),
    /// `"missing"` (no match — the anchor is stale or wrong; ask).
    pub status: String,
    /// Byte range `[start, end)` of the `old` span — only when unique.
    pub range: Option<[usize; 2]>,
    /// The byte ranges `[start, end)` of EVERY `old` match — only when
    /// `ambiguous` (UX-F2: the checklist offers the user a choice
    /// instead of a dead end; the chip names the problem, the
    /// occurrences give the fix). Additive field: the thread store
    /// persists plans; the contract's shape is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<Vec<[usize; 2]>>,
    /// The per-edit diff hunks (old vs new), ready for the diff panel.
    pub diff: Vec<DiffHunk>,
}

/// Error codes the UI maps for the plan flow.
pub const PLAN_ANCHOR_AMBIGUOUS: &str = "plan_anchor_ambiguous";
pub const PLAN_ANCHOR_MISSING: &str = "plan_anchor_missing";

/// Robustly extracts the `edits` array from a raw model response — the
/// same candidate ladder as `extract_replacement` (fenced blocks, whole
/// text, string-aware brace scan). Every element must carry the four
/// string fields; anything else is `Err(INVALID_EDIT_RESPONSE)`.
fn extract_edits(raw: &str) -> Result<Vec<PlannedEdit>, String> {
    let cleaned = strip_thinking_tags(raw);
    for candidate in json_candidates(&cleaned) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&candidate) else {
            continue;
        };
        let Some(array) = value.get("edits").and_then(|e| e.as_array()) else {
            continue;
        };
        let mut edits = Vec::with_capacity(array.len());
        let mut well_formed = true;
        for item in array {
            let Some(obj) = item.as_object() else {
                well_formed = false;
                break;
            };
            let field = |name: &str| {
                obj.get(name)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_default()
            };
            if !["context_before", "old", "new", "context_after"]
                .iter()
                .all(|name| obj.get(*name).and_then(|v| v.as_str()).is_some())
            {
                well_formed = false;
                break;
            }
            edits.push(PlannedEdit {
                context_before: field("context_before"),
                old: field("old"),
                new: field("new"),
                context_after: field("context_after"),
            });
        }
        if well_formed && !edits.is_empty() {
            return Ok(edits);
        }
    }
    Err(INVALID_EDIT_RESPONSE.to_string())
}

/// Byte offsets of every non-overlapping occurrence of `needle` in `hay`.
fn find_occurrences(hay: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    hay.match_indices(needle).map(|(i, _)| i).collect()
}

/// The anchor resolver: turns one planned edit into a resolved state.
///
/// Resolution order (never guess):
///  1. the FULL anchor (`context_before` + `old` + `context_after`) occurs
///     exactly once → unique at the `old` span inside it;
///  2. else `old` alone occurs exactly once → unique (the context was
///     approximate, but the target is unambiguous);
///  3. else `ambiguous` (several `old` matches) or `missing` (none).
pub fn resolve_anchor(document: &str, edit: &PlannedEdit) -> ResolvedEdit {
    let anchor = format!("{}{}{}", edit.context_before, edit.old, edit.context_after);
    let anchor_hits = find_occurrences(document, &anchor);
    let old_hits = find_occurrences(document, &edit.old);

    let (status, range, occurrences) = if anchor_hits.len() == 1 {
        let start = anchor_hits[0] + edit.context_before.len();
        ("unique", Some([start, start + edit.old.len()]), None)
    } else if old_hits.len() == 1 {
        (
            "unique",
            Some([old_hits[0], old_hits[0] + edit.old.len()]),
            None,
        )
    } else if old_hits.len() > 1 {
        let occurrences: Vec<[usize; 2]> =
            old_hits.iter().map(|h| [*h, *h + edit.old.len()]).collect();
        ("ambiguous", None, Some(occurrences))
    } else {
        ("missing", None, None)
    };

    let diff = diff_selection(&edit.old, &edit.new);
    ResolvedEdit {
        edit: edit.clone(),
        status: status.to_string(),
        range,
        occurrences,
        diff,
    }
}

/// Resolve one planned edit at a USER-CHOSEN occurrence (UX-F2): the
/// picker's contract — the occurrence INDEX rides the user's explicit
/// choice, but the OFFSETS re-resolve against the document the call
/// receives (the apply-time re-resolution — never a stored range). A
/// stale pick (the occurrence moved or vanished) answers `ambiguous`
/// (the checklist re-resolves; the user picks again) or `missing` (the
/// target text is gone) — never a guess.
pub fn resolve_anchor_at(document: &str, edit: &PlannedEdit, occurrence: usize) -> ResolvedEdit {
    let old_hits = find_occurrences(document, &edit.old);
    let (status, range) = if old_hits.is_empty() {
        ("missing", None)
    } else if occurrence < old_hits.len() {
        let start = old_hits[occurrence];
        ("unique", Some([start, start + edit.old.len()]))
    } else {
        ("ambiguous", None)
    };
    let occurrences = if status == "ambiguous" {
        Some(old_hits.iter().map(|h| [*h, *h + edit.old.len()]).collect())
    } else {
        None
    };
    let diff = diff_selection(&edit.old, &edit.new);
    ResolvedEdit {
        edit: edit.clone(),
        status: status.to_string(),
        range,
        occurrences,
        diff,
    }
}

/// Resolves a whole plan against the CURRENT document — after every
/// applied edit the UI re-resolves the remaining anchors with this, so a
/// stale anchor surfaces as unclear instead of corrupting the text.
pub fn resolve_plan(document: &str, edits: &[PlannedEdit]) -> Vec<ResolvedEdit> {
    edits
        .iter()
        .map(|edit| resolve_anchor(document, edit))
        .collect()
}

fn byte_offset_at_char(text: &str, char_index: usize) -> Option<usize> {
    if char_index == text.chars().count() {
        return Some(text.len());
    }
    text.char_indices()
        .nth(char_index)
        .map(|(byte_index, _)| byte_index)
}

fn unclear_projected_edit(edit: &PlannedEdit, status: &str) -> ResolvedEdit {
    ResolvedEdit {
        edit: edit.clone(),
        status: status.to_string(),
        range: None,
        occurrences: None,
        diff: diff_selection(&edit.old, &edit.new),
    }
}

/// Resolve a model edit against a filtered request and the original source
/// together. Filtering can join text across an excluded gap, so resolving only
/// against the source is not sufficient. A unique edit must have one `old`
/// occurrence in each snapshot and those occurrences must map to the same
/// source range. The old-only anchor is intentional: later applies re-resolve
/// against the current source document, not against a stale filtered snapshot.
fn resolve_projected_plan(
    projection: &RequestProjection,
    source: &str,
    edits: &[PlannedEdit],
) -> Vec<ResolvedEdit> {
    if projection.text == source {
        return resolve_plan(source, edits);
    }
    edits
        .iter()
        .map(|edit| {
            let request_hits = find_occurrences(&projection.text, &edit.old);
            let source_hits = find_occurrences(source, &edit.old);
            if request_hits.len() != 1 || source_hits.len() != 1 {
                let status = if request_hits.len() > 1 || source_hits.len() > 1 {
                    "ambiguous"
                } else {
                    "missing"
                };
                return unclear_projected_edit(edit, status);
            }
            let request_start = request_hits[0];
            let request_end = request_start + edit.old.len();
            let Some((source_start_char, source_end_char)) =
                projection.source_char_range(&projection.text, request_start, request_end)
            else {
                return unclear_projected_edit(edit, "missing");
            };
            let (Some(source_start), Some(source_end)) = (
                byte_offset_at_char(source, source_start_char),
                byte_offset_at_char(source, source_end_char),
            ) else {
                return unclear_projected_edit(edit, "missing");
            };
            if source_start != source_hits[0]
                || source_end != source_hits[0] + edit.old.len()
                || source.get(source_start..source_end) != Some(edit.old.as_str())
            {
                return unclear_projected_edit(edit, "missing");
            }
            let normalized = PlannedEdit {
                context_before: String::new(),
                context_after: String::new(),
                ..edit.clone()
            };
            let resolved = resolve_anchor(source, &normalized);
            if resolved.status == "unique" && resolved.range == Some([source_start, source_end]) {
                resolved
            } else {
                unclear_projected_edit(edit, "ambiguous")
            }
        })
        .collect()
}

/// Splices a unique edit into the document. `Err` codes for the two
/// unclear states — the caller (UI) must ask, never guess.
pub fn apply_resolved(document: &str, resolved: &ResolvedEdit) -> Result<String, String> {
    match (resolved.status.as_str(), resolved.range) {
        ("unique", Some([start, end])) => {
            let mut out = String::with_capacity(document.len() + resolved.edit.new.len());
            out.push_str(&document[..start]);
            out.push_str(&resolved.edit.new);
            out.push_str(&document[end..]);
            Ok(out)
        }
        ("ambiguous", _) => Err(PLAN_ANCHOR_AMBIGUOUS.to_string()),
        _ => Err(PLAN_ANCHOR_MISSING.to_string()),
    }
}

/// The plan contract's messages (PURE — the assembly the tests pin):
/// the plan system prompt COMPOSED with the writing controls (DEC-0058),
/// then the document/instruction user block.
fn plan_messages(sel: &PromptSelections, document: &str, instruction: &str) -> Vec<ChatMessage> {
    let user_content = format!(
        "Document:\n---\n{}\n---\n\nInstruction:\n{}\n\nReply with the JSON object only.",
        document, instruction
    );

    vec![
        ChatMessage {
            role: "system".to_string(),
            content: prompt_build::compose_system(PLAN_SYSTEM_PROMPT, sel),
        },
        ChatMessage {
            role: "user".to_string(),
            content: user_content,
        },
    ]
}

/// The plan contract. Returns the resolved plan — the UI
/// renders the checklist and re-resolves after each apply.
pub async fn propose_plan(
    config: &AIConfig,
    sel: &PromptSelections,
    document: &str,
    instruction: &str,
) -> Result<Vec<ResolvedEdit>, String> {
    propose_plan_stream(config, sel, document, instruction, None).await
}

/// The plan contract WITH live streaming — same contract as
/// `propose_plan`, deltas forwarded while the model writes, the edits
/// extractor and the anchor resolver run on completion.
pub async fn propose_plan_stream(
    config: &AIConfig,
    sel: &PromptSelections,
    document: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
) -> Result<Vec<ResolvedEdit>, String> {
    propose_plan_stream_with_inspector(config, sel, document, instruction, delta_tx, None).await
}

/// The plan transport with an optional pre-send inspector (AW-11).
pub async fn propose_plan_stream_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    document: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
    inspector: Option<RequestInspector>,
) -> Result<Vec<ResolvedEdit>, String> {
    let projection = crate::context::ContextTags::default().project(document)?;
    propose_plan_stream_impl(
        config,
        sel,
        &projection,
        document,
        instruction,
        delta_tx,
        inspector,
    )
    .await
}

/// Plan transport with separate request and apply snapshots. AW-B02 sends a
/// filtered request document but only accepts an anchor when its occurrence
/// maps to the same unique occurrence in the original document. The returned
/// edit uses an old-only anchor so the editor's later apply-time re-resolution
/// cannot silently target a different occurrence.
pub async fn propose_plan_stream_with_inspector_and_projection(
    config: &AIConfig,
    sel: &PromptSelections,
    projection: &RequestProjection,
    source_document: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
    inspector: Option<RequestInspector>,
) -> Result<Vec<ResolvedEdit>, String> {
    propose_plan_stream_impl(
        config,
        sel,
        projection,
        source_document,
        instruction,
        delta_tx,
        inspector,
    )
    .await
}

async fn propose_plan_stream_impl(
    config: &AIConfig,
    sel: &PromptSelections,
    projection: &RequestProjection,
    source_document: &str,
    instruction: &str,
    delta_tx: Option<std::sync::mpsc::Sender<String>>,
    inspector: Option<RequestInspector>,
) -> Result<Vec<ResolvedEdit>, String> {
    let started = std::time::Instant::now();

    let messages = plan_messages(sel, &projection.text, instruction);

    let raw = chat_raw_with_inspector(config, sel, messages, delta_tx.as_ref(), inspector).await?;

    let edits = extract_edits(&raw)?;
    let resolved = resolve_projected_plan(projection, source_document, &edits);
    eprintln!(
        "[re-gestalt] ai: plan proposal ok: {} edits, {:?} in {:?}",
        resolved.len(),
        resolved.iter().map(|r| &r.status).collect::<Vec<_>>(),
        started.elapsed()
    );
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Variant Tournament (AW-B05): generation and recombination contracts.
// ---------------------------------------------------------------------------
//
// These are chat calls with a JSON contract, not document writes. The pure
// tournament model owns scoring and the two-round state machine; the UI owns
// the user's scores and explicit continuation choice.

const VARIANT_SYSTEM_PROMPT: &str = "\
You are a Markdown writing assistant. Create several clearly different \
variants of the supplied source text. Reply with ONE JSON object and nothing \
else: {\"variants\":[{\"name\":\"...\",\"intended_effect\":\"...\",\"text\":\"...\"}]}. \
Rules:
- Return at least two variants, with different structures, approaches, or \
  tones; do not merely change a few words.
- Give every variant a short memorable name and a concrete intended effect.
- Preserve the source's factual meaning and Markdown style.
- Reply with the JSON object only: no prose, code fences, or explanations.";

const RECOMBINATION_SYSTEM_PROMPT: &str = "\
You are a Markdown writing assistant. Recombine the two supplied finalist \
variants into two new, clearly different candidates. Reply with ONE JSON \
object and nothing else: {\"variants\":[{\"name\":\"...\",\"intended_effect\":\"...\",\"text\":\"...\"}]}. \
Rules:
- Return exactly two variants: one synthesis of the finalists and one \
  contrasting alternative that tests a different strength.
- Give every variant a short memorable name and a concrete intended effect.
- Preserve the source's factual meaning and Markdown style; do not copy either \
  parent verbatim.
- Reply with the JSON object only: no prose, code fences, or explanations.";

pub const INVALID_TOURNAMENT_RESPONSE: &str = "invalid_tournament_response";

/// Extract the `variants` array using the same fenced/whole/brace-scan ladder
/// as the edit and plan contracts. Every item must contain all three string
/// fields; malformed or empty responses are explicit errors, never guesses.
fn extract_variant_drafts(raw: &str) -> Result<Vec<VariantDraft>, String> {
    let cleaned = strip_thinking_tags(raw);
    for candidate in json_candidates(&cleaned) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&candidate) else {
            continue;
        };
        let Some(array) = value.get("variants").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut drafts = Vec::with_capacity(array.len());
        let mut well_formed = !array.is_empty();
        for item in array {
            let Some(object) = item.as_object() else {
                well_formed = false;
                break;
            };
            let field = |name: &str| {
                object
                    .get(name)
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            let (Some(name), Some(intended_effect), Some(text)) =
                (field("name"), field("intended_effect"), field("text"))
            else {
                well_formed = false;
                break;
            };
            drafts.push(VariantDraft {
                name,
                intended_effect,
                text,
            });
        }
        if well_formed && drafts.len() >= 2 {
            return Ok(drafts);
        }
    }
    Err(INVALID_TOURNAMENT_RESPONSE.to_string())
}

fn generation_messages(sel: &PromptSelections, source: &str) -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            role: "system".to_string(),
            content: prompt_build::compose_system(VARIANT_SYSTEM_PROMPT, sel),
        },
        ChatMessage {
            role: "user".to_string(),
            content: format!(
                "Source text:\n---\n{source}\n---\n\nCreate the variants and reply with the JSON object only."
            ),
        },
    ]
}

fn recombination_messages(
    sel: &PromptSelections,
    source: &str,
    finalists: &[tournament::Variant],
) -> Vec<ChatMessage> {
    let finalists = finalists
        .iter()
        .enumerate()
        .map(|(index, variant)| {
            format!(
                "{}. Name: {}\nIntended effect: {}\nText:\n---\n{}\n---",
                index + 1,
                variant.name,
                variant.intended_effect,
                variant.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    vec![
        ChatMessage {
            role: "system".to_string(),
            content: prompt_build::compose_system(RECOMBINATION_SYSTEM_PROMPT, sel),
        },
        ChatMessage {
            role: "user".to_string(),
            content: format!(
                "Source text:\n---\n{source}\n---\n\nFinalists:\n{finalists}\n\nRecombine them and reply with the JSON object only."
            ),
        },
    ]
}

pub async fn generate_tournament_variants(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
) -> Result<Vec<VariantDraft>, String> {
    generate_tournament_variants_with_inspector(config, sel, source, None).await
}

pub async fn generate_tournament_variants_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
    inspector: Option<RequestInspector>,
) -> Result<Vec<VariantDraft>, String> {
    let raw = chat_raw_with_inspector(
        config,
        sel,
        generation_messages(sel, source),
        None,
        inspector,
    )
    .await?;
    extract_variant_drafts(&raw)
}

pub async fn recombine_tournament_variants(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
    finalists: &[tournament::Variant],
) -> Result<Vec<VariantDraft>, String> {
    recombine_tournament_variants_with_inspector(config, sel, source, finalists, None).await
}

pub async fn recombine_tournament_variants_with_inspector(
    config: &AIConfig,
    sel: &PromptSelections,
    source: &str,
    finalists: &[tournament::Variant],
    inspector: Option<RequestInspector>,
) -> Result<Vec<VariantDraft>, String> {
    if finalists.len() != 2 {
        return Err(tournament::INVALID_TOURNAMENT.to_string());
    }
    let raw = chat_raw_with_inspector(
        config,
        sel,
        recombination_messages(sel, source, finalists),
        None,
        inspector,
    )
    .await?;
    let drafts = extract_variant_drafts(&raw)?;
    if drafts.len() != 2 {
        return Err(INVALID_TOURNAMENT_RESPONSE.to_string());
    }
    Ok(drafts)
}

/// Fetches the available models from the /v1/models endpoint (the model
/// select of the assistant UI).
pub async fn fetch_models(config: &AIConfig) -> Result<Vec<String>, String> {
    let endpoint = build_api_url(&config.api_endpoint, "/models");

    let client = reqwest::Client::new();
    let resp = client
        .get(&endpoint)
        .header("Authorization", format!("Bearer {}", config.api_key))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Network error: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Failed to fetch models: HTTP {}", resp.status()));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse models response: {}", e))?;

    let models: Vec<String> = body
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.get("id")
                        .and_then(|id| id.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::{
        AIConfig, CHAT_SYSTEM_PROMPT, ChatRequest, ChatResponse, EDIT_SYSTEM_PROMPT, EditRound,
        INVALID_EDIT_RESPONSE, INVALID_TOURNAMENT_RESPONSE, PLAN_SYSTEM_PROMPT, PromptOptions,
        PromptSelections, RECOMBINATION_SYSTEM_PROMPT, REQUEST_CANCELLED, RequestAttempt,
        RequestCancellation, RequestDecision, RequestInspector, RequestSnapshot, StreamAccumulator,
        StreamOptions, VARIANT_SYSTEM_PROMPT, build_api_url, chat_messages, diff_selection,
        edit_messages, edit_proposal, extract_replacement, extract_variant_drafts,
        generation_messages, plan_messages, post_request_body, proposal_from_replacement,
        propose_edit_stream_with_inspector, propose_plan_stream_with_inspector, raw_content_of,
        recombination_messages, sampling, sampling_body, sanitize_ai_params,
        send_chat_with_inspector, send_prompt_with_inspector, serialize_request,
        strip_thinking_tags, thinking, word_spans,
    };
    use crate::prompt_build;
    use crate::thinking::ThinkingDepth;

    #[test]
    fn analysis_requests_keep_only_transport_correlation() {
        let selections = PromptSelections {
            request_tab_id: Some(42),
            thinking_enabled: true,
            thinking_preset: Some("Think carefully".to_string()),
            presentation_preset: Some("Be concise".to_string()),
            textart: Some("Report".to_string()),
            tone: Some("Diplomatic".to_string()),
            freeze: vec!["protected".to_string()],
            sampling: crate::sampling::SAMPLING_PRESETS[1],
            ..PromptSelections::default()
        };
        let neutral = super::neutral_analysis_selections(&selections);
        assert_eq!(
            neutral,
            PromptSelections {
                request_tab_id: Some(42),
                ..PromptSelections::default()
            }
        );
    }

    #[test]
    fn endpoint_with_v1_does_not_duplicate_prefix() {
        assert_eq!(
            build_api_url("https://api.openai.com/v1", "/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        // A trailing slash must not fool the check.
        assert_eq!(
            build_api_url("https://api.openai.com/v1/", "/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn endpoint_with_v1_dot_0_still_gets_version_prefix() {
        // `ends_with("/v1")` used to treat `/v1.0` as versioned.
        assert_eq!(
            build_api_url("https://x.example.com/v1.0", "/chat/completions"),
            "https://x.example.com/v1.0/v1/chat/completions"
        );
    }

    #[test]
    fn endpoint_without_v1_gets_version_prefix() {
        assert_eq!(
            build_api_url("https://api.openai.com", "/models"),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn endpoint_with_trailing_slash_is_normalized() {
        assert_eq!(
            build_api_url("http://localhost:11434/v1/", "/models"),
            "http://localhost:11434/v1/models"
        );
    }

    #[test]
    fn local_endpoint_without_v1_gets_version_prefix() {
        assert_eq!(
            build_api_url("http://localhost:1234", "/chat/completions"),
            "http://localhost:1234/v1/chat/completions"
        );
    }

    #[test]
    fn strip_thinking_no_tags_is_unchanged() {
        assert_eq!(strip_thinking_tags("Hello world"), "Hello world");
    }

    #[test]
    fn strip_thinking_removes_single_block() {
        assert_eq!(
            strip_thinking_tags("<thinking>internal reasoning</thinking>Answer"),
            "Answer"
        );
    }

    #[test]
    fn strip_thinking_removes_multiline_block_and_trims() {
        let input = "\n<thinking>line1\nline2</thinking>  Real answer  \n";
        assert_eq!(strip_thinking_tags(input), "Real answer");
    }

    #[test]
    fn strip_thinking_removes_multiple_blocks() {
        let input = "<thinking>a</thinking>middle<thinking>b</thinking>end";
        assert_eq!(strip_thinking_tags(input), "middleend");
    }

    #[test]
    fn strip_thinking_removes_trailing_unclosed_block() {
        // The model was truncated by max_tokens mid-reasoning: the block has
        // no closing tag and must not leak into the output.
        assert_eq!(
            strip_thinking_tags("Answer <thinking>truncated reasoning"),
            "Answer"
        );
    }

    #[test]
    fn strip_thinking_unclosed_only_block_is_empty() {
        // Only an unclosed thinking block → nothing usable remains (the
        // caller then reports an empty-response error).
        assert_eq!(strip_thinking_tags("<thinking>truncated"), "");
    }

    #[test]
    fn sanitize_ai_params_keeps_valid_values() {
        assert_eq!(sanitize_ai_params(0.7, 2048), (0.7, 2048));
        assert_eq!(sanitize_ai_params(0.0, 1), (0.0, 1));
        assert_eq!(sanitize_ai_params(2.0, 4096), (2.0, 4096));
    }

    #[test]
    fn sanitize_ai_params_clamps_invalid_temperature() {
        assert_eq!(sanitize_ai_params(f32::NAN, 100).0, 0.7);
        assert_eq!(sanitize_ai_params(f32::INFINITY, 100).0, 0.7);
        assert_eq!(sanitize_ai_params(-0.5, 100).0, 0.7);
        assert_eq!(sanitize_ai_params(2.5, 100).0, 0.7);
    }

    #[test]
    fn sanitize_ai_params_clamps_zero_max_tokens() {
        // 0 is invalid → falls back to the default 2048.
        assert_eq!(sanitize_ai_params(0.7, 0).1, 2048);
    }

    #[test]
    fn usage_is_parsed_when_present() {
        let json = r#"{"choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage.expect("usage present");
        assert_eq!(usage.prompt_tokens, Some(10));
        assert_eq!(usage.completion_tokens, Some(20));
    }

    #[test]
    fn missing_usage_is_optional() {
        let json = r#"{"choices":[{"message":{"content":"hi"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage.is_none());
    }

    #[test]
    fn stream_accumulator_collects_content_deltas() {
        let mut acc = StreamAccumulator::new();
        // Role-only first chunk (no content).
        assert!(
            acc.feed_line("data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}")
                .is_empty()
        );
        let d = acc.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}");
        assert_eq!(d, vec!["Hel".to_string()]);
        let d = acc.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}");
        assert_eq!(d, vec!["lo".to_string()]);
        assert_eq!(acc.content, "Hello");
    }

    #[test]
    fn stream_accumulator_ignores_comments_and_malformed_lines() {
        let mut acc = StreamAccumulator::new();
        // Keep-alive comments, empty lines, non-data events, bad JSON.
        assert!(acc.feed_line(": OPENROUTER PROCESSING").is_empty());
        assert!(acc.feed_line("").is_empty());
        assert!(acc.feed_line("event: ping").is_empty());
        assert!(acc.feed_line("data: {not json").is_empty());
        let d = acc.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}");
        assert_eq!(d, vec!["ok".to_string()]);
    }

    #[test]
    fn stream_accumulator_keeps_usage_and_stops_after_done() {
        let mut acc = StreamAccumulator::new();
        // Final chunk: empty choices + usage (the include_usage shape).
        assert!(
            acc.feed_line(
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}"
            )
            .is_empty()
        );
        acc.feed_line("data: [DONE]");
        // Anything after [DONE] is ignored.
        let d = acc.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}");
        assert!(d.is_empty());
        assert!(acc.content.is_empty());
        let usage = acc.usage.expect("usage from the final chunk");
        assert_eq!(usage.prompt_tokens, Some(10));
        assert_eq!(usage.completion_tokens, Some(5));
    }

    #[test]
    fn partial_usage_parses() {
        // Providers often report only some of the counters — the rest
        // stays None (the status bar falls back to elapsed time).
        let json = r#"{"choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":7}}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage.expect("usage present");
        assert_eq!(usage.prompt_tokens, Some(7));
        assert_eq!(usage.completion_tokens, None);
    }

    // --- Edit contract: extraction vectors ---

    #[test]
    fn extraction_clean_object() {
        assert_eq!(
            extract_replacement(r#"{"replacement": "new text"}"#).unwrap(),
            "new text"
        );
    }

    #[test]
    fn extraction_fenced_json_block() {
        let raw = "```json\n{\"replacement\": \"fenced\"}\n```";
        assert_eq!(extract_replacement(raw).unwrap(), "fenced");
    }

    #[test]
    fn extraction_fenced_block_without_language_tag() {
        let raw = "```\n{\"replacement\": \"plain fence\"}\n```";
        assert_eq!(extract_replacement(raw).unwrap(), "plain fence");
    }

    #[test]
    fn extraction_prose_around_the_object() {
        let raw = "Here is the result:\n{\"replacement\": \"embedded\"}\nHope that helps!";
        assert_eq!(extract_replacement(raw).unwrap(), "embedded");
    }

    #[test]
    fn extraction_first_wellformed_object_wins() {
        let raw = "oops {not json} here\n{\"replacement\": \"second\"}";
        assert_eq!(extract_replacement(raw).unwrap(), "second");
    }

    #[test]
    fn extraction_thinking_tags_are_stripped_first() {
        let raw = "<thinking>Let me think… {\"replacement\": \"wrong\"}</thinking>\
                   {\"replacement\": \"right\"}";
        assert_eq!(extract_replacement(raw).unwrap(), "right");
    }

    #[test]
    fn extraction_brace_inside_a_string_literal_does_not_break_the_scan() {
        let raw = r#"{"replacement": "a } brace { in a string"}"#;
        assert_eq!(extract_replacement(raw).unwrap(), "a } brace { in a string");
    }

    #[test]
    fn extraction_escaped_quotes_in_the_replacement() {
        let raw = r#"{"replacement": "say \"hello\""}"#;
        assert_eq!(extract_replacement(raw).unwrap(), "say \"hello\"");
    }

    #[test]
    fn extraction_malformed_json_is_invalid_edit_response() {
        assert_eq!(
            extract_replacement("I cannot do that, sorry."),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_replacement("{\"replacement\": }"),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
    }

    #[test]
    fn extraction_wrong_shape_is_invalid_edit_response() {
        // Object without the field, and a non-string value.
        assert_eq!(
            extract_replacement(r#"{"answer": "nope"}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_replacement(r#"{"replacement": 42}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        // Deliberate leniency: an object wrapped in an array/prose is still
        // the well-formed object the contract asked for.
        assert_eq!(
            extract_replacement(r#"[{"replacement": "array"}]"#).unwrap(),
            "array"
        );
    }

    // --- Shared chat round-trip helpers ---

    #[test]
    fn raw_content_of_extracts_the_first_assistant_message() {
        let body = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}}]
        });
        assert_eq!(raw_content_of(&body), "hi");
    }

    #[test]
    fn raw_content_of_is_empty_when_the_shape_is_wrong() {
        // A provider error shape or a missing choices array must not
        // panic — the extractor downstream then reports the contract
        // failure, never a guessed content.
        assert_eq!(
            raw_content_of(&serde_json::json!({"error": {"message": "x"}})),
            ""
        );
        assert_eq!(raw_content_of(&serde_json::json!({"choices": []})), "");
        assert_eq!(
            raw_content_of(&serde_json::json!({"choices": [{"message": {"content": 7}}]})),
            ""
        );
    }

    // --- Edit contract: diff hunks ---

    #[test]
    fn diff_identical_text_is_one_equal_hunk() {
        let hunks = diff_selection("same\nlines\n", "same\nlines\n");
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].kind, "equal");
        assert_eq!(hunks[0].old, "same\nlines\n");
        assert_eq!(hunks[0].new, "same\nlines\n");
    }

    #[test]
    fn diff_replaced_line_is_removed_plus_added() {
        let hunks = diff_selection("keep\nold line\ntail\n", "keep\nnew line\ntail\n");
        let kinds: Vec<&str> = hunks.iter().map(|h| h.kind.as_str()).collect();
        assert_eq!(kinds, ["equal", "removed", "added", "equal"]);
        assert_eq!(hunks[1].old, "old line\n");
        assert_eq!(hunks[1].new, "");
        assert_eq!(hunks[2].old, "");
        assert_eq!(hunks[2].new, "new line\n");
    }

    #[test]
    fn diff_pure_insertion_and_deletion() {
        let added = diff_selection("a\n", "a\nb\n");
        assert_eq!(added.last().unwrap().kind, "added");
        assert_eq!(added.last().unwrap().new, "b\n");
        let removed = diff_selection("a\nb\n", "a\n");
        assert_eq!(removed.last().unwrap().kind, "removed");
        assert_eq!(removed.last().unwrap().old, "b\n");
    }

    #[test]
    fn word_spans_mark_only_the_moved_words_and_reproduce_both_sides() {
        let (old_spans, new_spans) = word_spans("the quick brown fox", "the quick red fox");
        let moved = |spans: &[super::WordSpan], kind: &str| -> String {
            spans
                .iter()
                .filter(|w| w.kind == kind)
                .map(|w| w.text.as_str())
                .collect::<String>()
        };
        assert_eq!(moved(&old_spans, "removed"), "brown");
        assert_eq!(moved(&new_spans, "added"), "red");
        // The spans reconstruct each side exactly (the panel can paint
        // from them alone).
        let concat = |spans: &[super::WordSpan]| -> String {
            spans.iter().map(|w| w.text.as_str()).collect()
        };
        assert_eq!(concat(&old_spans), "the quick brown fox");
        assert_eq!(concat(&new_spans), "the quick red fox");
    }

    #[test]
    fn a_rewrite_pair_carries_word_spans_on_both_sides() {
        let hunks = diff_selection("keep\nold line\ntail\n", "keep\nnew line\ntail\n");
        let removed = hunks.iter().find(|h| h.kind == "removed").unwrap();
        let added = hunks.iter().find(|h| h.kind == "added").unwrap();
        assert!(
            !removed.words_old.is_empty() && !added.words_new.is_empty(),
            "the rewrite pair carries spans on both sides"
        );
        // The unchanged structure stays unmarked.
        assert!(
            hunks
                .iter()
                .filter(|h| h.kind == "equal")
                .all(|h| h.words_old.is_empty() && h.words_new.is_empty())
        );
    }

    // --- Plan mode: extraction of the edits array ---

    use super::{
        PLAN_ANCHOR_AMBIGUOUS, PLAN_ANCHOR_MISSING, PlannedEdit, apply_resolved, extract_edits,
        resolve_anchor, resolve_anchor_at, resolve_plan,
    };

    fn edit(before: &str, old: &str, new: &str, after: &str) -> PlannedEdit {
        PlannedEdit {
            context_before: before.to_string(),
            old: old.to_string(),
            new: new.to_string(),
            context_after: after.to_string(),
        }
    }

    #[test]
    fn plan_extraction_clean_array() {
        let raw =
            r#"{"edits": [{"context_before": "a", "old": "b", "new": "c", "context_after": "d"}]}"#;
        let edits = extract_edits(raw).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old, "b");
        assert_eq!(edits[0].new, "c");
    }

    #[test]
    fn plan_extraction_fenced_and_prose_wrapped() {
        let fenced = "```json\n{\"edits\": [{\"context_before\": \"\", \"old\": \"x\", \"new\": \"y\", \"context_after\": \"\"}]}\n```";
        assert_eq!(extract_edits(fenced).unwrap()[0].old, "x");
        let prose = "Sure! {\"edits\": [{\"context_before\": \"\", \"old\": \"p\", \"new\": \"q\", \"context_after\": \"\"}]} Done.";
        assert_eq!(extract_edits(prose).unwrap()[0].new, "q");
    }

    #[test]
    fn plan_extraction_malformed_shapes_are_invalid() {
        // No edits array, empty array, a non-object element, a missing field.
        assert_eq!(
            extract_edits(r#"{"replacement": "x"}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_edits(r#"{"edits": []}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_edits(r#"{"edits": ["nope"]}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_edits(r#"{"edits": [{"context_before": "", "old": "x", "new": "y"}]}"#),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
        assert_eq!(
            extract_edits("I cannot help with that."),
            Err(INVALID_EDIT_RESPONSE.to_string())
        );
    }

    // --- Plan mode: the anchor resolver ---

    const DOC: &str = "# Title\n\nIntro line.\n\nBody paragraph one.\n\nBody paragraph two.\n";

    #[test]
    fn anchor_unique_via_full_context() {
        let e = edit(
            "Body ",
            "paragraph one.",
            "Paragraph one, revised.",
            "\n\nBody paragraph two.",
        );
        let r = resolve_anchor(DOC, &e);
        assert_eq!(r.status, "unique");
        let [start, end] = r.range.unwrap();
        assert_eq!(&DOC[start..end], "paragraph one.");
    }

    #[test]
    fn anchor_unique_via_loose_context_when_old_is_unique() {
        // The context was paraphrased (no full-anchor match) but `old`
        // occurs exactly once — unambiguous, so the edit resolves.
        let e = edit(
            "WRONG CONTEXT",
            "Body paragraph one.",
            "Revised.",
            "ALSO WRONG",
        );
        let r = resolve_anchor(DOC, &e);
        assert_eq!(r.status, "unique");
        let [start, end] = r.range.unwrap();
        assert_eq!(&DOC[start..end], "Body paragraph one.");
    }

    #[test]
    fn anchor_ambiguous_when_old_occurs_several_times() {
        let doc = "one two two three\n";
        let e = edit("", "two", "2", "");
        let r = resolve_anchor(doc, &e);
        assert_eq!(r.status, "ambiguous");
        assert_eq!(r.range, None);
        // UX-F2: the ambiguous state carries EVERY occurrence range —
        // the checklist offers the user the choice (the chip names the
        // problem, the occurrences give the fix).
        assert_eq!(r.occurrences, Some(vec![[4, 7], [8, 11]]));
        // The diff is still computed — the UI can SHOW what would change.
        assert!(!r.diff.is_empty());
    }

    #[test]
    fn the_occurrence_pick_resolves_the_chosen_occurrence() {
        // UX-F2: the user's explicit choice — occurrence index 1 of
        // "two two" — resolves unique at the SECOND hit; applying it
        // splices that span and nothing else.
        let doc = "one two two three\n";
        let e = edit("", "two", "2", "");
        let r = resolve_anchor_at(doc, &e, 1);
        assert_eq!(r.status, "unique");
        let [start, end] = r.range.unwrap();
        assert_eq!(&doc[start..end], "two");
        assert_eq!(start, 8);
        let out = apply_resolved(doc, &r).unwrap();
        assert_eq!(out, "one two 2 three\n");
    }

    #[test]
    fn the_occurrence_pick_with_a_stale_index_answers_ambiguous() {
        // The pick outlived its list (an edit applied in between): the
        // answer is the honest re-resolution — ambiguous with the NEW
        // occurrence list, never a guess.
        let doc = "one two two three\n";
        let e = edit("", "two", "2", "");
        let r = resolve_anchor_at(doc, &e, 5);
        assert_eq!(r.status, "ambiguous");
        assert_eq!(r.occurrences, Some(vec![[4, 7], [8, 11]]));
    }

    #[test]
    fn the_occurrence_pick_with_a_vanished_target_answers_missing() {
        let doc = "one three\n";
        let e = edit("", "two", "2", "");
        let r = resolve_anchor_at(doc, &e, 0);
        assert_eq!(r.status, "missing");
        assert_eq!(r.occurrences, None);
    }

    #[test]
    fn the_occurrence_pick_re_resolves_against_the_current_text() {
        // The apply-time contract: the picker takes the DOCUMENT the
        // call receives — a stored range never rides the pick. The
        // text changed since the list rendered (the first "two" is
        // gone); occurrence 0 now lands on the SECOND original hit.
        let rendered = "one two two three\n";
        let changed = "one two three\n";
        let e = edit("", "two", "2", "");
        let at_render = resolve_anchor(rendered, &e);
        assert_eq!(at_render.occurrences, Some(vec![[4, 7], [8, 11]]));
        let r = resolve_anchor_at(changed, &e, 0);
        assert_eq!(r.status, "unique");
        let [start, _] = r.range.unwrap();
        assert_eq!(start, 4); // the "two" of the CHANGED text
        assert_eq!(&changed[start..start + 3], "two");
    }

    #[test]
    fn anchor_missing_when_old_does_not_occur() {
        let e = edit("", "not in the document", "x", "");
        let r = resolve_anchor(DOC, &e);
        assert_eq!(r.status, "missing");
        assert_eq!(r.range, None);
    }

    #[test]
    fn anchor_context_disambiguates_a_repeated_old() {
        let doc = "fix the bug here\nand fix the bug there\n";
        // "fix the bug" occurs twice; the trailing context " here" makes
        // the full anchor unique.
        let e = edit("", "fix the bug", "FIX THE BUG", " here");
        let r = resolve_anchor(doc, &e);
        assert_eq!(r.status, "unique");
        let [start, end] = r.range.unwrap();
        assert_eq!(&doc[start..end], "fix the bug");
        // The full anchor pinned the occurrence followed by " here"
        // (the FIRST one), not the "there" candidate.
        assert_eq!(&doc[end..end + 5], " here");
    }

    #[test]
    fn apply_splices_only_the_resolved_span() {
        let e = edit(
            "",
            "Body paragraph one.",
            "Body paragraph one, REVISED.",
            "",
        );
        let r = resolve_anchor(DOC, &e);
        let out = apply_resolved(DOC, &r).unwrap();
        assert!(out.starts_with(
            "# Title\n\nIntro line.\n\nBody paragraph one, REVISED.\n\nBody paragraph two.\n"
        ));
    }

    #[test]
    fn apply_refuses_unclear_edits_with_their_codes() {
        let amb = resolve_anchor("x x\n", &edit("", "x", "y", ""));
        assert_eq!(
            apply_resolved("x x\n", &amb),
            Err(PLAN_ANCHOR_AMBIGUOUS.to_string())
        );
        let miss = resolve_anchor(DOC, &edit("", "ghost", "y", ""));
        assert_eq!(
            apply_resolved(DOC, &miss),
            Err(PLAN_ANCHOR_MISSING.to_string())
        );
    }

    #[test]
    fn stale_anchor_after_one_applied_edit_resolves_against_the_new_document() {
        // Two edits target overlapping text; after the first apply, the
        // second anchor must re-resolve against the NEW document — a
        // consumed target surfaces as "missing", never as a wrong splice.
        let doc = "one two three\n";
        let edits = vec![
            edit("one ", "two", "2", " three"), // unique via full anchor
            edit("", "two", "TWO", ""),         // same span — stale after apply
        ];
        let first = resolve_plan(doc, &edits);
        assert_eq!(first[0].status, "unique");
        let applied = apply_resolved(doc, &first[0]).unwrap();
        assert_eq!(applied, "one 2 three\n");
        let rest = resolve_plan(&applied, &edits[1..]);
        assert_eq!(rest[0].status, "missing");
        assert_eq!(rest[0].range, None);

        // Up front, both anchors of a repeated target are ambiguous —
        // the UI asks, never guesses.
        let doc2 = "alpha beta alpha gamma\n";
        let both = resolve_plan(
            doc2,
            &[edit("", "alpha", "one", ""), edit("", "alpha", "two", "")],
        );
        assert!(both.iter().all(|r| r.status == "ambiguous"));
    }

    // --- The chat call's assembly (UX-07, DEC-0057 §4.3a) ---
    //
    // The suite stays display-free AND network-free (the house pattern:
    // no HTTP mocks) — the chat call's contract is pinned at its PURE
    // assembly: the chat shape carries no JSON-contract marker, the
    // history rides between the system prompt and the question, and
    // the answer path is `chat_raw`'s (proven plumbing: the
    // accumulator tests above + the live rounds). The live round trip
    // is the designer's session leg.

    #[test]
    fn chat_call_returns_text_not_json() {
        let history = vec![
            ("user".to_string(), "[Selection] make it formal".to_string()),
            (
                "assistant".to_string(),
                "Proposed a replacement for the selection.".to_string(),
            ),
        ];
        let messages = chat_messages(
            &PromptSelections::default(),
            &history,
            "the document text",
            "what does this say?",
        );
        // The chat system prompt leads — the Q&A stance.
        assert_eq!(messages[0].0, "system");
        assert!(messages[0].1.contains("Markdown editing assistant"));
        assert!(messages[0].1.contains("do NOT"));
        assert!(messages[0].1.contains("free-form text"));
        assert!(messages[0].1.contains("no JSON"));
        // The history rides between the system prompt and the question.
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1], history[0]);
        assert_eq!(messages[2], history[1]);
        // The current round: context + question — and NO contract
        // marker (the edit/plan prompts demand "Reply with the JSON
        // object only"; a chat round never does).
        assert_eq!(messages[3].0, "user");
        assert!(messages[3].1.contains("the document text"));
        assert!(messages[3].1.contains("what does this say?"));
        assert!(!messages[3].1.contains("JSON object only"));
        assert!(!messages[3].1.contains("Reply with"));
    }

    #[test]
    fn chat_messages_without_context_carry_the_question_alone() {
        // No document loaded (an empty context): the question stands
        // alone — no empty "Context:" block.
        let messages = chat_messages(
            &PromptSelections::default(),
            &[],
            "",
            "how does markdown work?",
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].1, "Question:\nhow does markdown work?");
        assert!(!messages[1].1.contains("Context:"));
    }

    // -----------------------------------------------------------------
    // The assembler wiring (DEC-0058): every shape composes the writing
    // controls into its system message; with nothing selected the
    // messages are byte-identical to the pre-assembler shape (the
    // no-op fence).
    // -----------------------------------------------------------------

    fn tone_sel() -> PromptSelections {
        PromptSelections {
            tone: Some("Diplomatic".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn edit_messages_noop_fence() {
        let messages = edit_messages(
            &PromptSelections::default(),
            "sel",
            "before",
            "after",
            "fix",
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].content, EDIT_SYSTEM_PROMPT);
        assert!(messages[1].content.contains("Instruction:\nfix"));
        assert!(
            messages[1]
                .content
                .contains("Reply with the JSON object only.")
        );
    }

    #[test]
    fn edit_messages_compose_the_controls_into_the_system_prompt() {
        let messages = edit_messages(&tone_sel(), "sel", "before", "after", "fix");
        assert!(
            messages[0]
                .content
                .starts_with(EDIT_SYSTEM_PROMPT.trim_end())
        );
        assert!(messages[0].content.contains("[Writing controls]"));
        assert!(messages[0].content.contains("- Tone: Diplomatic"));
        // The user block is untouched by the composition.
        assert!(
            messages[1]
                .content
                .contains("Selected text:\n---\nsel\n---")
        );
        assert!(!messages[1].content.contains("Writing controls"));
    }

    #[test]
    fn edit_proposal_carries_the_contract_report_and_violations() {
        let sel = PromptSelections {
            contract: Some(crate::contracts::shorten_contract()),
            ..Default::default()
        };
        let proposal = edit_proposal(&sel, "Value 1 and more text.", "Value 2".to_string());
        let report = proposal.contract_report.unwrap();
        assert_eq!(report.contract_id, "shorten-25");
        assert!(report.has_violations());
        assert!(report.rules.iter().any(|rule| {
            rule.rule_id == "numbers-verbatim"
                && rule.status == crate::contracts::RuleStatus::Violated
        }));
        assert!(report.rules.iter().any(|rule| {
            rule.rule_id == "tone-preserved"
                && rule.status == crate::contracts::RuleStatus::IntentNotVerified
        }));
    }

    #[test]
    fn plan_messages_fence_and_composition() {
        let plain = plan_messages(&PromptSelections::default(), "doc", "restructure");
        assert_eq!(plain[0].content, PLAN_SYSTEM_PROMPT);
        assert!(plain[1].content.contains("Instruction:\nrestructure"));

        let composed = plan_messages(&tone_sel(), "doc", "restructure");
        assert!(
            composed[0]
                .content
                .starts_with(PLAN_SYSTEM_PROMPT.trim_end())
        );
        assert!(composed[0].content.contains("- Tone: Diplomatic"));
        assert!(composed[1].content.contains("Document:\n---\ndoc\n---"));
    }

    #[test]
    fn chat_messages_keep_the_thread_below_the_injections() {
        // DEC-0058 §4: the instructions ride the system message only —
        // the thread history stays below, in order.
        let history = vec![
            ("user".to_string(), "[Selection] make it formal".to_string()),
            (
                "assistant".to_string(),
                "Proposed a replacement.".to_string(),
            ),
        ];
        let messages = chat_messages(&tone_sel(), &history, "ctx", "what does this say?");
        assert_eq!(messages.len(), 4);
        assert!(messages[0].1.starts_with(CHAT_SYSTEM_PROMPT.trim_end()));
        assert!(messages[0].1.contains("[Writing controls]"));
        assert_eq!(messages[1], history[0]);
        assert_eq!(messages[2], history[1]);
        assert_eq!(messages[3].0, "user");
        // The no-op fence: the default selections leave the chat system
        // prompt byte-identical.
        let plain = chat_messages(&PromptSelections::default(), &history, "ctx", "q?");
        assert_eq!(plain[0].1, CHAT_SYSTEM_PROMPT);
    }

    // -----------------------------------------------------------------
    // The thinking + sampling payload in the request body (AW-04/05,
    // DEC-0059). `request_for` mirrors the production wiring: the
    // sampling body + the thinking payload of the SAME selections land
    // in one ChatRequest.
    // -----------------------------------------------------------------

    fn request_for(sel: &PromptSelections) -> ChatRequest {
        let config = AIConfig::default();
        let sb = sampling_body(sel, &config);
        let (chat_template_kwargs, reasoning_budget) =
            thinking::payload(sel.thinking_enabled, sel.thinking_depth);
        ChatRequest {
            model: "test-model".to_string(),
            messages: vec![],
            temperature: sb.temperature,
            max_tokens: Some(2048),
            stream: false,
            stream_options: None,
            top_p: sb.top_p,
            chat_template_kwargs,
            reasoning_budget,
            top_k: sb.top_k,
            min_p: sb.min_p,
            presence_penalty: sb.presence_penalty,
            repeat_penalty: sb.repeat_penalty,
            repetition_penalty: sb.repetition_penalty,
            options: sb.options,
        }
    }

    #[test]
    fn inspector_snapshot_is_identical_to_the_serialized_request_bytes() {
        let request = request_for(&PromptSelections::default());
        let expected = serde_json::to_vec(&request).unwrap();
        let (wire, snapshot) =
            serialize_request(&request, Some(41), RequestAttempt::NonStreaming, 3, 1).unwrap();

        assert_eq!(wire, expected);
        assert_eq!(snapshot.body, wire);
        assert_eq!(snapshot.as_str().as_bytes(), wire);
        assert_eq!(snapshot.tab_id, Some(41));
        assert_eq!(snapshot.generation, 3);
        assert_eq!(snapshot.attempt, RequestAttempt::NonStreaming);
    }

    #[test]
    fn inspector_correlation_never_changes_the_prompt_or_request_body() {
        let plain = PromptSelections::default();
        let tagged = PromptSelections {
            request_tab_id: Some(99),
            ..plain.clone()
        };
        assert_eq!(
            prompt_build::instructions(&plain),
            prompt_build::instructions(&tagged)
        );
        assert_eq!(
            prompt_build::compose_system("base", &plain),
            prompt_build::compose_system("base", &tagged)
        );

        let (plain_wire, _) = serialize_request(
            &request_for(&plain),
            None,
            RequestAttempt::NonStreaming,
            0,
            0,
        )
        .unwrap();
        let (tagged_wire, snapshot) = serialize_request(
            &request_for(&tagged),
            tagged.request_tab_id,
            RequestAttempt::NonStreaming,
            4,
            1,
        )
        .unwrap();
        assert_eq!(plain_wire, tagged_wire);
        assert!(!snapshot.as_str().contains("request_tab_id"));
        assert_eq!(snapshot.tab_id, Some(99));
    }

    #[test]
    fn inspector_captures_streaming_and_fallback_shapes_separately() {
        let mut streaming = request_for(&PromptSelections::default());
        streaming.stream = true;
        streaming.stream_options = Some(StreamOptions {
            include_usage: true,
        });
        let fallback = request_for(&PromptSelections::default());

        let (_, stream_snapshot) =
            serialize_request(&streaming, Some(7), RequestAttempt::Streaming, 9, 1).unwrap();
        let (_, fallback_snapshot) =
            serialize_request(&fallback, Some(7), RequestAttempt::NonStreaming, 9, 2).unwrap();
        let stream_body: serde_json::Value = serde_json::from_slice(&stream_snapshot.body).unwrap();
        let fallback_body: serde_json::Value =
            serde_json::from_slice(&fallback_snapshot.body).unwrap();
        assert_eq!(stream_body["stream"], true);
        assert!(stream_body.get("stream_options").is_some());
        assert_eq!(fallback_body["stream"], false);
        assert!(fallback_body.get("stream_options").is_none());
        assert_eq!(stream_snapshot.attempt, RequestAttempt::Streaming);
        assert_eq!(fallback_snapshot.attempt, RequestAttempt::NonStreaming);
        assert_ne!(stream_snapshot.sequence, fallback_snapshot.sequence);
    }

    // -----------------------------------------------------------------
    // AW-11 transport identity: a local HTTP server records the actual
    // request bytes. These tests drive the production functions, including
    // their real HTTP-400 fallback branches, rather than constructing a
    // second request for the assertion.
    // -----------------------------------------------------------------

    use std::io::{Read, Write};
    use std::time::Duration;

    fn http_response(status: u16, content_type: &str, body: &str) -> String {
        let reason = if status == 400 { "Bad Request" } else { "OK" };
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_http_body(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut data = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).expect("read request headers");
            assert!(read > 0, "connection closed before request headers");
            data.extend_from_slice(&chunk[..read]);
            if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&data[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .expect("request content length");
        while data.len() < header_end + content_length {
            let read = stream.read(&mut chunk).expect("read request body");
            assert!(read > 0, "connection closed before request body");
            data.extend_from_slice(&chunk[..read]);
        }
        data[header_end..header_end + content_length].to_vec()
    }

    fn serve_http_inner(
        responses: Vec<String>,
        gate: Option<std::sync::mpsc::Receiver<()>>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<Vec<u8>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (body_tx, body_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            for response in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("local HTTP accept failed: {error}"),
                    }
                };
                let body = read_http_body(&mut stream);
                body_tx.send(body).unwrap();
                if let Some(gate) = &gate {
                    gate.recv().unwrap();
                }
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (endpoint, body_rx, handle)
    }

    fn serve_http(
        responses: Vec<String>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<Vec<u8>>,
        std::thread::JoinHandle<()>,
    ) {
        serve_http_inner(responses, None)
    }

    fn serve_http_gated(
        responses: Vec<String>,
        gate: std::sync::mpsc::Receiver<()>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<Vec<u8>>,
        std::thread::JoinHandle<()>,
    ) {
        serve_http_inner(responses, Some(gate))
    }

    fn inspector_channels(
        generation: u64,
    ) -> (
        RequestInspector,
        std::sync::mpsc::Receiver<RequestSnapshot>,
        tokio::sync::mpsc::Sender<RequestDecision>,
    ) {
        let (snapshot_tx, snapshot_rx) = std::sync::mpsc::channel();
        let (decision_tx, decision_rx) = tokio::sync::mpsc::channel(1);
        (
            RequestInspector::new(generation, snapshot_tx, decision_rx),
            snapshot_rx,
            decision_tx,
        )
    }

    async fn next_snapshot(
        snapshots: &std::sync::mpsc::Receiver<RequestSnapshot>,
    ) -> RequestSnapshot {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match snapshots.try_recv() {
                    Ok(snapshot) => return snapshot,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        tokio::task::yield_now().await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("inspector snapshot channel disconnected")
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for prepared request")
    }

    fn assert_no_http(body_rx: &std::sync::mpsc::Receiver<Vec<u8>>) {
        assert!(
            matches!(
                body_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "HTTP request arrived before explicit confirmation"
        );
    }

    fn test_config(endpoint: String) -> AIConfig {
        AIConfig {
            api_endpoint: endpoint,
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            temperature: 0.7,
            max_tokens: 2048,
        }
    }

    fn assistant_options() -> PromptOptions {
        PromptOptions {
            text: "old text".to_string(),
            prompt: "Rewrite this".to_string(),
            system_prompt: Some("System prompt".to_string()),
            ..Default::default()
        }
    }

    fn streaming_response() -> String {
        http_response(
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n",
        )
    }

    fn json_response(content: &str) -> String {
        http_response(
            200,
            "application/json",
            &format!("{{\"choices\":[{{\"message\":{{\"content\":{content:?}}}}}]}}"),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assistant_inspector_sends_exact_stream_bytes_after_confirmation() {
        let (endpoint, bodies, server) = serve_http(vec![streaming_response()]);
        let (inspector, snapshots, decisions) = inspector_channels(5);
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let snapshot = next_snapshot(&snapshots).await;
        assert_eq!(snapshot.tab_id, None);
        assert_eq!(snapshot.generation, 5);
        assert_eq!(snapshot.attempt, RequestAttempt::Streaming);
        assert_no_http(&bodies);

        decisions.send(RequestDecision::Confirm).await.unwrap();
        let wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();
        let result = task.await.unwrap().unwrap();
        assert_eq!(result.content, "done");
        assert_eq!(snapshot.body, wire);
        assert_eq!(snapshot.as_str().as_bytes(), wire);
        assert!(!snapshot.as_str().contains("test-key"));
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assistant_http_400_fallback_requires_a_second_confirmation() {
        let (endpoint, bodies, server) = serve_http(vec![
            http_response(
                400,
                "application/json",
                "{\"error\":{\"message\":\"no stream\"}}",
            ),
            json_response("done"),
        ]);
        let (inspector, snapshots, decisions) = inspector_channels(6);
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let first = next_snapshot(&snapshots).await;
        assert_no_http(&bodies);
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let first_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();

        let second = next_snapshot(&snapshots).await;
        assert_eq!(second.attempt, RequestAttempt::NonStreaming);
        assert_eq!(second.sequence, first.sequence + 1);
        assert_no_http(&bodies);
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let second_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(first.body, first_wire);
        assert_eq!(second.body, second_wire);
        let first_json: serde_json::Value = serde_json::from_slice(&first_wire).unwrap();
        let second_json: serde_json::Value = serde_json::from_slice(&second_wire).unwrap();
        assert_eq!(first_json["stream"], true);
        assert_eq!(second_json["stream"], false);
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspector_cancel_sends_no_http_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (inspector, snapshots, decisions) = inspector_channels(7);
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let _snapshot = next_snapshot(&snapshots).await;
        decisions.send(RequestDecision::Cancel).await.unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error, REQUEST_CANCELLED);
        tokio::task::yield_now().await;
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ),
            "Cancel allowed an HTTP connection"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspector_cancel_stops_the_http_400_fallback() {
        let (endpoint, bodies, server) = serve_http(vec![http_response(
            400,
            "application/json",
            "{\"error\":{\"message\":\"no stream\"}}",
        )]);
        let (inspector, snapshots, decisions) = inspector_channels(9);
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let _first = next_snapshot(&snapshots).await;
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let _first_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();
        let fallback = next_snapshot(&snapshots).await;
        assert_eq!(fallback.attempt, RequestAttempt::NonStreaming);
        assert!(
            matches!(
                bodies.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty
                    | std::sync::mpsc::TryRecvError::Disconnected)
            ),
            "the fallback was sent before its confirmation"
        );

        decisions.send(RequestDecision::Cancel).await.unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error, REQUEST_CANCELLED);
        assert!(
            matches!(
                bodies.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty
                    | std::sync::mpsc::TryRecvError::Disconnected)
            ),
            "Cancel allowed the fallback HTTP request"
        );
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspector_off_after_send_cancels_the_hidden_fallback() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (endpoint, bodies, server) = serve_http_gated(
            vec![http_response(
                400,
                "application/json",
                "{\"error\":{\"message\":\"no stream\"}}",
            )],
            release_rx,
        );
        let (inspector, snapshots, decisions) = inspector_channels(10);
        let cancellation = inspector.cancellation();
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let _first = next_snapshot(&snapshots).await;
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let _first_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();

        // Turning the inspector off after Send must cancel the round even
        // though the first attempt was already confirmed. Release the 400
        // only afterwards, so the fallback is prepared with cancellation set.
        cancellation.cancel();
        release_tx.send(()).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("hidden fallback remained pending")
            .unwrap()
            .unwrap_err();
        assert_eq!(error, REQUEST_CANCELLED);
        assert!(
            matches!(
                bodies.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty
                    | std::sync::mpsc::TryRecvError::Disconnected)
            ),
            "the hidden fallback sent HTTP after cancellation"
        );
        server.join().unwrap();
    }

    #[test]
    fn cancel_waits_for_the_send_start_guard() {
        let cancellation = RequestCancellation::new();
        let guard = cancellation.send_guard();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let cancel_cancellation = cancellation.clone();
        let cancel_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            cancel_cancellation.cancel();
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            done_rx.try_recv().is_err(),
            "Cancel completed while the send-start guard was held"
        );
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        cancel_thread.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_post_request_body_sends_no_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let cancellation = RequestCancellation::new();
        cancellation.cancel();

        let error = post_request_body(
            &reqwest::Client::new(),
            &endpoint,
            "test-key",
            b"{}".to_vec(),
            Some(&cancellation),
        )
        .await
        .unwrap_err();
        assert_eq!(error, REQUEST_CANCELLED);
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ),
            "a cancelled request allowed an HTTP connection"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_round_ignores_a_late_confirm() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (inspector, snapshots, decisions) = inspector_channels(8);
        let cancellation = inspector.cancellation();
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            send_prompt_with_inspector(
                &test_config(endpoint),
                assistant_options(),
                delta_tx,
                Some(inspector),
            )
            .await
        });

        let _snapshot = next_snapshot(&snapshots).await;
        cancellation.cancel();
        // A queued or late Confirm must not resurrect the cancelled round.
        let _ = decisions.send(RequestDecision::Confirm).await;
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error, REQUEST_CANCELLED);
        tokio::task::yield_now().await;
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ),
            "a late Confirm allowed an HTTP connection after Cancel"
        );
    }

    #[derive(Clone, Copy)]
    enum EditorRound {
        Chat,
        Edit,
        Plan,
    }

    async fn run_editor_round(
        round: EditorRound,
        config: AIConfig,
        selections: PromptSelections,
        delta_tx: std::sync::mpsc::Sender<String>,
        inspector: RequestInspector,
    ) -> Result<(), String> {
        match round {
            EditorRound::Chat => send_chat_with_inspector(
                &config,
                &selections,
                &[],
                "context",
                "question",
                Some(delta_tx),
                Some(inspector),
            )
            .await
            .map(|_| ()),
            EditorRound::Edit => propose_edit_stream_with_inspector(
                &config,
                &selections,
                EditRound::new("old", "before", "after", "instruction"),
                Some(delta_tx),
                Some(inspector),
            )
            .await
            .map(|_| ()),
            EditorRound::Plan => propose_plan_stream_with_inspector(
                &config,
                &selections,
                "old document",
                "instruction",
                Some(delta_tx),
                Some(inspector),
            )
            .await
            .map(|_| ()),
        }
    }

    fn editor_success(round: EditorRound) -> String {
        match round {
            EditorRound::Chat => json_response("answer"),
            EditorRound::Edit => json_response("{\"replacement\":\"new\"}"),
            EditorRound::Plan => json_response(
                "{\"edits\":[{\"context_before\":\"\",\"old\":\"old\",\"new\":\"new\",\"context_after\":\"\"}]}",
            ),
        }
    }

    async fn assert_editor_fallback(round: EditorRound) {
        let (endpoint, bodies, server) = serve_http(vec![
            http_response(
                400,
                "application/json",
                "{\"error\":{\"message\":\"no stream\"}}",
            ),
            editor_success(round),
        ]);
        let (inspector, snapshots, decisions) = inspector_channels(11);
        let selections = PromptSelections {
            request_tab_id: Some(100 + round as u64),
            ..Default::default()
        };
        let (delta_tx, _delta_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            run_editor_round(
                round,
                test_config(endpoint),
                selections,
                delta_tx,
                inspector,
            )
            .await
        });

        let first = next_snapshot(&snapshots).await;
        assert_eq!(first.attempt, RequestAttempt::Streaming);
        assert_no_http(&bodies);
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let first_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();

        let second = next_snapshot(&snapshots).await;
        assert_eq!(second.attempt, RequestAttempt::NonStreaming);
        assert_eq!(second.sequence, first.sequence + 1);
        assert_no_http(&bodies);
        decisions.send(RequestDecision::Confirm).await.unwrap();
        let second_wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(first.body, first_wire);
        assert_eq!(second.body, second_wire);
        let first_json: serde_json::Value = serde_json::from_slice(&first_wire).unwrap();
        let second_json: serde_json::Value = serde_json::from_slice(&second_wire).unwrap();
        assert_eq!(first_json["stream"], true);
        assert_eq!(second_json["stream"], false);
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_http_400_fallback_sends_exact_bytes_after_each_confirmation() {
        assert_editor_fallback(EditorRound::Chat).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edit_http_400_fallback_sends_exact_bytes_after_each_confirmation() {
        assert_editor_fallback(EditorRound::Edit).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plan_http_400_fallback_sends_exact_bytes_after_each_confirmation() {
        assert_editor_fallback(EditorRound::Plan).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn projected_plan_uses_filtered_request_but_original_apply_snapshot() {
        let (endpoint, bodies, server) = serve_http(vec![editor_success(EditorRound::Plan)]);
        let source = "old SECRET document";
        let projection = crate::context::ContextTags {
            excluded: vec![crate::context::TextSpan::new(4, 11)],
            frozen: Vec::new(),
        }
        .project(source)
        .unwrap();
        let result = super::propose_plan_stream_with_inspector_and_projection(
            &test_config(endpoint),
            &PromptSelections::default(),
            &projection,
            source,
            "instruction",
            None,
            None,
        )
        .await
        .unwrap();

        let wire = bodies.recv_timeout(Duration::from_secs(3)).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        let user = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "user")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(user.contains("old document"));
        assert!(!user.contains("SECRET"));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status, "unique");
        assert_eq!(result[0].edit.old, "old");
        assert_eq!(result[0].range, Some([0, 3]));
        let reapplied = super::resolve_anchor(source, &result[0].edit);
        assert_eq!(reapplied.status, "unique");
        assert_eq!(
            super::apply_resolved(source, &reapplied).unwrap(),
            "new SECRET document"
        );
        server.join().unwrap();
    }

    #[test]
    fn projected_plan_rejects_an_anchor_created_by_joining_excluded_text() {
        let source = "aXb";
        let projection = crate::context::ContextTags {
            excluded: vec![crate::context::TextSpan::new(1, 2)],
            frozen: Vec::new(),
        }
        .project(source)
        .unwrap();
        let edits = vec![PlannedEdit {
            context_before: String::new(),
            old: "ab".to_string(),
            new: "changed".to_string(),
            context_after: String::new(),
        }];
        let resolved = super::resolve_projected_plan(&projection, source, &edits);
        assert_eq!(resolved[0].status, "missing");
        assert_eq!(resolved[0].range, None);
    }

    /// f32 values serialize through f64 (0.7f32 → 0.699999988…): the
    /// table's decimal values are compared within float tolerance,
    /// never exactly.
    fn close(v: &serde_json::Value, expected: f32) -> bool {
        v.as_f64()
            .is_some_and(|f| (f - f64::from(expected)).abs() < 1e-5)
    }

    #[test]
    fn default_request_body_carries_no_new_keys() {
        // The no-op fence at the body level (DEC-0059): nothing
        // selected → the config temperature and NONE of the feature's
        // keys (thinking, sampling, options).
        let body = serde_json::to_value(request_for(&PromptSelections::default())).unwrap();
        assert_eq!(
            body["temperature"],
            serde_json::json!(AIConfig::default().temperature)
        );
        assert!(body.get("chat_template_kwargs").is_none());
        assert!(body.get("reasoning_budget").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("top_k").is_none());
        assert!(body.get("min_p").is_none());
        assert!(body.get("presence_penalty").is_none());
        assert!(body.get("repeat_penalty").is_none());
        assert!(body.get("repetition_penalty").is_none());
        assert!(body.get("options").is_none());
    }

    #[test]
    fn sampling_preset_lands_at_the_root_and_in_the_mirror() {
        let sel = PromptSelections {
            sampling: sampling::SAMPLING_PRESETS[1],
            ..Default::default()
        };
        let body = serde_json::to_value(request_for(&sel)).unwrap();
        // Root: the Instruct General profile, verbatim (handoff §3.5;
        // decimals compared within float tolerance).
        assert!(close(&body["temperature"], 0.7));
        assert!(close(&body["top_p"], 0.8));
        assert_eq!(body["top_k"], serde_json::json!(20));
        assert!(close(&body["min_p"], 0.0));
        assert!(close(&body["presence_penalty"], 1.5));
        assert!(close(&body["repeat_penalty"], 1.0));
        assert!(close(&body["repetition_penalty"], 1.0));
        // The Ollama mirror: the six keys, agreeing with the root.
        let options = body["options"].as_object().unwrap();
        assert_eq!(options.len(), 6);
        assert!(close(&options["temperature"], 0.7));
        assert!(close(&options["top_p"], 0.8));
        assert_eq!(options["top_k"], serde_json::json!(20));
        assert!(options.get("repetition_penalty").is_none());
    }

    #[test]
    fn thinking_precise_overrides_temperature_and_presence() {
        let sel = PromptSelections {
            sampling: sampling::SAMPLING_PRESETS[4],
            ..Default::default()
        };
        let body = serde_json::to_value(request_for(&sel)).unwrap();
        assert!(close(&body["temperature"], 0.6));
        assert!(close(&body["presence_penalty"], 0.0));
    }

    #[test]
    fn request_body_omits_the_thinking_fields_when_thinking_is_off() {
        // The no-op fence at the body level (DEC-0059): with thinking
        // off the payload is absent and the body carries no
        // chat_template_kwargs/reasoning_budget keys at all.
        let body = serde_json::to_value(request_for(&PromptSelections::default())).unwrap();
        assert!(body.get("chat_template_kwargs").is_none());
        assert!(body.get("reasoning_budget").is_none());
    }

    #[test]
    fn request_body_carries_the_thinking_payload_when_on() {
        let sel = PromptSelections {
            thinking_enabled: true,
            thinking_depth: ThinkingDepth::Deep,
            ..Default::default()
        };
        let body = serde_json::to_value(request_for(&sel)).unwrap();
        assert_eq!(
            body["chat_template_kwargs"],
            serde_json::json!({ "enable_thinking": true })
        );
        assert_eq!(body["reasoning_budget"], 8192);
    }

    #[test]
    fn tournament_extractor_accepts_fenced_variants_and_rejects_missing_fields() {
        let raw = "```json\n{\"variants\":[{\"name\":\"A\",\"intended_effect\":\"clear\",\"text\":\"one\"},{\"name\":\"B\",\"intended_effect\":\"bold\",\"text\":\"two\"}]}\n```";
        let drafts = extract_variant_drafts(raw).unwrap();
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts[0].name, "A");
        assert_eq!(drafts[1].text, "two");
        let malformed = "{\"variants\":[{\"name\":\"A\",\"text\":\"one\"},{\"name\":\"B\",\"intended_effect\":\"bold\",\"text\":\"two\"}]}";
        assert_eq!(
            extract_variant_drafts(malformed),
            Err(INVALID_TOURNAMENT_RESPONSE.to_string())
        );
    }

    #[test]
    fn tournament_prompts_compose_controls_and_name_both_finalists() {
        let sel = PromptSelections {
            tone: Some("Concise".to_string()),
            ..Default::default()
        };
        let generated = generation_messages(&sel, "source");
        assert!(generated[0].content.starts_with(VARIANT_SYSTEM_PROMPT));
        assert!(generated[0].content.contains("Tone: Concise"));
        assert!(generated[1].content.contains("source"));

        let finalists = vec![
            crate::tournament::Variant {
                id: "r1v1".to_string(),
                name: "Clear".to_string(),
                intended_effect: "easy to scan".to_string(),
                text: "clear text".to_string(),
                round: 1,
                parents: vec![],
            },
            crate::tournament::Variant {
                id: "r1v2".to_string(),
                name: "Bold".to_string(),
                intended_effect: "decisive tone".to_string(),
                text: "bold text".to_string(),
                round: 1,
                parents: vec![],
            },
        ];
        let recombined = recombination_messages(&sel, "source", &finalists);
        assert!(
            recombined[0]
                .content
                .starts_with(RECOMBINATION_SYSTEM_PROMPT)
        );
        assert!(recombined[1].content.contains("Clear"));
        assert!(recombined[1].content.contains("easy to scan"));
        assert!(recombined[1].content.contains("Bold"));
        assert!(recombined[1].content.contains("decisive tone"));
    }

    #[test]
    fn chosen_variant_becomes_a_reviewable_proposal_without_a_contract() {
        let proposal = proposal_from_replacement("old text", "new text".to_string());
        assert_eq!(proposal.replacement, "new text");
        assert!(proposal.contract_report.is_none());
        assert!(proposal.diff.iter().any(|hunk| hunk.kind == "removed"));
        assert!(proposal.diff.iter().any(|hunk| hunk.kind == "added"));
    }

    #[test]
    fn unlimited_thinking_carries_the_negative_budget() {
        // DEPTH_MAP: Unlimited = −1 (the server's own cap).
        let sel = PromptSelections {
            thinking_enabled: true,
            thinking_depth: ThinkingDepth::Unlimited,
            ..Default::default()
        };
        let body = serde_json::to_value(request_for(&sel)).unwrap();
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(body["reasoning_budget"], -1);
    }
}
