//! Local-only, evidence-backed meeting note extraction through Ollama.
//!
//! This module is deliberately synchronous at its public boundary because callers run it on a
//! native background worker. Network work itself is isolated on a short-lived Tokio thread: that
//! avoids nesting a runtime when a caller happens to originate from one, and lets cancellation
//! return while an uncooperative local server is timing out.

mod question;
mod summary;
#[cfg(test)]
mod verification_tests;

use std::{
    collections::HashSet,
    env,
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::transcription::{Segment, Source};

const DEFAULT_MODEL: &str = "qwen2.5:3b";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CANCEL_POLL: Duration = Duration::from_millis(25);
// Leave room in the local model context for the schema, instructions, JSON escaping and output.
const MAX_CHUNK_BYTES: usize = 10 * 1024;
/// Hard ceiling before any question/notes inference allocation or HTTP request.  This is kept
/// deliberately below the local model context/work queue limits; callers can surface this as a
/// recoverable "shorten the meeting" failure rather than attempting unbounded map/reduce work.
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 128 * 1024;
const MAX_CLOUD_TRANSCRIPT_SEGMENTS: usize = 8_192;
const MAX_CLOUD_COMMITMENT_CANDIDATES: usize = 64;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const OPENAI_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
const OPENAI_MODEL: &str = "gpt-6-luna";

/// The inference destination is deliberately not serializable or printable: an API key must
/// never enter persisted meeting data, telemetry, or a debug log.
pub(crate) enum InferenceProvider {
    Ollama,
    OpenAi { api_key: String },
}

/// Answer a question using only canonical transcript passages as evidence.
///
/// The model is never allowed to manufacture a citation: `question` validates every selected
/// id against the supplied transcript before constructing the service response.
pub(crate) fn answer_question(
    segments: &[Segment],
    question: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<super::ask::MeetingAnswer, NotesError> {
    question::answer_question(segments, question, provider, cancelled)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NoteGroups {
    pub(crate) summary: Vec<NoteItem>,
    pub(crate) decisions: Vec<NoteItem>,
    pub(crate) action_items: Vec<NoteItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NoteItem {
    pub(crate) text: String,
    pub(crate) segment_index: usize,
    pub(crate) source: Source,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) owner: Option<String>,
    pub(crate) due_date: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum NotesError {
    TranscriptUnavailable,
    TranscriptTooLarge,
    ServiceUnavailable,
    ModelMissing,
    RemoteModel,
    ProcessingFailed,
    Interrupted,
    NotesBusy,
    OpenAiUnavailable,
    OpenAiRejected,
    OpenAiKeyRequired,
    OpenAiConsentRequired,
    OpenAiUnsupported,
}

impl std::fmt::Display for NotesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TranscriptUnavailable => "Transcript is unavailable.",
            Self::TranscriptTooLarge => "Transcript is too large to process locally.",
            Self::ServiceUnavailable => "Local Ollama is unavailable.",
            Self::ModelMissing => "The local notes model is unavailable.",
            Self::RemoteModel => "Notes require a local Ollama model.",
            Self::ProcessingFailed => "Could not extract meeting notes.",
            Self::Interrupted => "Note extraction was interrupted.",
            Self::NotesBusy => "Another meeting note extraction is already processing.",
            Self::OpenAiUnavailable => "OpenAI is unavailable.",
            Self::OpenAiRejected => "OpenAI rejected the request.",
            Self::OpenAiKeyRequired => "An OpenAI API key is required.",
            Self::OpenAiConsentRequired => "OpenAI use requires consent.",
            Self::OpenAiUnsupported => "OpenAI notes are not supported.",
        })
    }
}

impl std::error::Error for NotesError {}

/// Extract notes from every transcript segment. No transcript data is sent until the configured
/// model has been proven local by `/api/show` on loopback.
pub(crate) fn extract(
    segments: &[Segment],
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<NoteGroups, NotesError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(NotesError::Interrupted);
    }
    if segments.is_empty() {
        return Err(NotesError::TranscriptUnavailable);
    }
    if matches!(provider, InferenceProvider::OpenAi { .. }) && cloud_transcript_too_large(segments)
    {
        return Err(NotesError::TranscriptTooLarge);
    }
    extract_inner(segments, provider, cancelled)
}

/// Cloud notes have a strict preflight before constructing a client or allocating prompt chunks.
/// Local recording processing deliberately retains its existing behavior for long meetings.
fn cloud_transcript_too_large(segments: &[Segment]) -> bool {
    segments.len() > MAX_CLOUD_TRANSCRIPT_SEGMENTS
        || segments
            .iter()
            .try_fold(0usize, |total, segment| {
                total.checked_add(segment.text.len()).ok_or(())
            })
            .map_or(true, |bytes| bytes > MAX_TRANSCRIPT_BYTES)
}

fn extract_inner(
    segments: &[Segment],
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<NoteGroups, NotesError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| NotesError::ProcessingFailed)?;
    runtime.block_on(async move {
        // reqwest intentionally has no process-wide TLS provider. Install ring only if another
        // local client has not already selected one; this extraction endpoint remains plain HTTP.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .https_only(matches!(provider, InferenceProvider::OpenAi { .. }))
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| provider_error(provider, NotesError::ServiceUnavailable))?;
        let model = match provider {
            InferenceProvider::Ollama => {
                let model = configured_model()?;
                verify_local_model(&client, &model, cancelled).await?;
                model
            }
            InferenceProvider::OpenAi { api_key } => {
                if api_key.trim().is_empty() {
                    return Err(NotesError::OpenAiKeyRequired);
                }
                OPENAI_MODEL.to_owned()
            }
        };
        let mut groups = NoteGroups::default();
        for chunk in bounded_chunks(segments) {
            interrupted(cancelled)?;
            let result = ask_chunk(&client, &model, provider, &chunk, cancelled).await?;
            interrupted(cancelled)?;
            append_valid(&mut groups, result, segments, &chunk);
        }
        deduplicate(&mut groups);
        verify_commitments(&client, &model, provider, segments, &mut groups, cancelled).await?;
        groups.summary = summary::summarize(&client, &model, provider, segments, cancelled).await?;
        Ok(groups)
    })
}

fn configured_model() -> Result<String, NotesError> {
    let model = env::var("OPENKRISP_NOTES_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_owned());
    let model = model.trim();
    if model.is_empty() || model.len() > 160 || model.chars().any(char::is_whitespace) {
        return Err(NotesError::RemoteModel);
    }
    let lower = model.to_ascii_lowercase();
    if lower.contains(":cloud") || lower.contains("://") {
        return Err(NotesError::RemoteModel);
    }
    Ok(model.to_owned())
}

fn ollama_url(path: &str) -> String {
    #[cfg(test)]
    let port = env::var("OPENKRISP_NOTES_TEST_PORT").unwrap_or_else(|_| "11434".to_owned());
    #[cfg(not(test))]
    let port = "11434".to_owned();
    format!("http://127.0.0.1:{port}{path}")
}

async fn verify_local_model(
    client: &Client,
    model: &str,
    cancelled: &AtomicBool,
) -> Result<(), NotesError> {
    let response = cancellable(
        client
            .post(ollama_url("/api/show"))
            .json(&json!({ "model": model }))
            .send(),
        cancelled,
    )
    .await?
    .map_err(|_| NotesError::ServiceUnavailable)?;
    if response.status().as_u16() == 404 {
        return Err(NotesError::ModelMissing);
    }
    if !response.status().is_success() {
        return Err(NotesError::ServiceUnavailable);
    }
    let body = read_capped(response, cancelled).await?;
    let shown: Value = serde_json::from_slice(&body).map_err(|_| NotesError::ProcessingFailed)?;
    if has_remote_marker(&shown) {
        return Err(NotesError::RemoteModel);
    }
    let metadata = shown.get("model_info").and_then(Value::as_object);
    let meaningful = metadata.is_some_and(|info| !info.is_empty())
        && (shown
            .pointer("/details/family")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
            || metadata.is_some_and(|info| info.values().any(|value| !value.is_null())));
    meaningful.then_some(()).ok_or(NotesError::ModelMissing)
}

fn has_remote_marker(value: &Value) -> bool {
    match value {
        Value::Object(values) => values.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            key == "remote_model"
                || key == "remote_host"
                || key == "cloud"
                || has_remote_marker(value)
        }),
        Value::Array(values) => values.iter().any(has_remote_marker),
        Value::String(value) => {
            let value = value.to_ascii_lowercase();
            value.contains(":cloud")
                || value.contains("remote_host")
                || value.contains("remote_model")
        }
        _ => false,
    }
}

#[derive(Clone)]
struct PromptPart {
    index: usize,
    text: String,
}

fn bounded_chunks(segments: &[Segment]) -> Vec<Vec<PromptPart>> {
    bounded_chunks_with_limit(segments, MAX_CHUNK_BYTES)
}

/// Split every segment at a caller-supplied, UTF-8-safe request bound. Production callers use
/// `MAX_CHUNK_BYTES`; question-answering tests use a smaller bound to exercise map/reduce
/// behavior without making the local model process artificial multi-kilobyte filler.
fn bounded_chunks_with_limit(segments: &[Segment], max_chunk_bytes: usize) -> Vec<Vec<PromptPart>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut bytes = 0usize;
    for (index, segment) in segments.iter().enumerate() {
        for text in utf8_parts(&segment.text, max_chunk_bytes.saturating_sub(48)) {
            let cost = text.len() + 48;
            if !current.is_empty() && bytes.saturating_add(cost) > max_chunk_bytes {
                chunks.push(std::mem::take(&mut current));
                bytes = 0;
            }
            current.push(PromptPart {
                index,
                text: text.to_owned(),
            });
            bytes = bytes.saturating_add(cost);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn utf8_parts(text: &str, maximum: usize) -> Vec<&str> {
    if text.is_empty() {
        return vec![text];
    }
    let mut parts = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + maximum).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        // A boundary aligned with whitespace improves evidence readability but does not discard it.
        if end < text.len()
            && let Some(split) = text[start..end].rfind(char::is_whitespace)
            && split > 0
        {
            end = start + split;
        }
        parts.push(&text[start..end]);
        start = end;
    }
    parts
}

async fn ask_chunk(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    chunk: &[PromptPart],
    cancelled: &AtomicBool,
) -> Result<ModelGroups, NotesError> {
    let transcript = chunk
        .iter()
        .map(|part| format!("[{}] {}", part.index, part.text))
        .collect::<Vec<_>>()
        .join("\n");
    let content = infer_content(client, model, provider, InferencePrompt {
        system: "Extract only facts explicitly stated in the supplied transcript. Never use outside knowledge or invent details. Give each item exactly one kind: decision = an explicit final choice, approval, or commitment; action = an explicit future action, assignment, or promise; proposal = a suggestion, possibility, condition, question, or tentative idea; context = another factual point. A proposal is never a decision or action. Example: 'We approved option B' is decision; 'Ravi will send it Tuesday' is action with explicitOwner Ravi and explicitDeadline Tuesday; 'Could we explore option C?' is proposal. For every item provide one cited segmentIndex and an exact, contiguous evidence phrase from that segment. Only provide explicitOwner and explicitDeadline when stated in that evidence.",
        user: format!("Transcript segments:\n{transcript}"), schema: response_schema(), max_output_tokens: 2048,
    }, cancelled).await?;
    serde_json::from_str(&content).map_err(|_| NotesError::ProcessingFailed)
}

fn provider_error(provider: &InferenceProvider, local: NotesError) -> NotesError {
    match provider {
        InferenceProvider::Ollama => local,
        InferenceProvider::OpenAi { .. } => NotesError::OpenAiUnavailable,
    }
}

fn inference_client(provider: &InferenceProvider) -> Result<Client, NotesError> {
    Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .https_only(matches!(provider, InferenceProvider::OpenAi { .. }))
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| provider_error(provider, NotesError::ServiceUnavailable))
}

async fn inference_model(
    client: &Client,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<String, NotesError> {
    match provider {
        InferenceProvider::Ollama => {
            let model = configured_model()?;
            verify_local_model(client, &model, cancelled).await?;
            Ok(model)
        }
        InferenceProvider::OpenAi { api_key } if api_key.trim().is_empty() => {
            Err(NotesError::OpenAiKeyRequired)
        }
        InferenceProvider::OpenAi { .. } => Ok(OPENAI_MODEL.to_owned()),
    }
}

/// The sole cloud adapter. It uses a fixed HTTPS origin, ignores proxies/redirects at client
/// construction, never retries, and maps every transport or response failure to a safe code.
struct InferencePrompt<'a> {
    system: &'a str,
    user: String,
    schema: Value,
    max_output_tokens: u32,
}

async fn infer_content(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    prompt: InferencePrompt<'_>,
    cancelled: &AtomicBool,
) -> Result<String, NotesError> {
    infer_content_at(client, model, provider, prompt, cancelled, None).await
}

async fn infer_content_at(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    prompt: InferencePrompt<'_>,
    cancelled: &AtomicBool,
    ollama_endpoint: Option<&str>,
) -> Result<String, NotesError> {
    interrupted(cancelled)?;
    // Q&A historically uses a larger local context and Ollama's compact JSON mode; preserve
    // that budget while OpenAI always receives the strict JSON schema below.
    let ollama_format = if prompt.max_output_tokens == 128 {
        json!("json")
    } else {
        prompt.schema.clone()
    };
    let ollama_context = if prompt.max_output_tokens == 128 {
        16_384
    } else {
        8_192
    };
    let request = match provider {
        InferenceProvider::Ollama => client.post(ollama_endpoint.unwrap_or(&ollama_url("/api/chat"))).json(&json!({
            "model": model, "stream": false,
            "options": { "temperature": 0, "num_ctx": ollama_context, "num_predict": prompt.max_output_tokens },
            "format": ollama_format,
            "messages": [{"role":"system","content":prompt.system},{"role":"user","content":prompt.user}]
        })),
        InferenceProvider::OpenAi { api_key } => {
            if api_key.trim().is_empty() {
                return Err(NotesError::OpenAiKeyRequired);
            }
            client.post(OPENAI_RESPONSES_URL).bearer_auth(api_key).json(&openai_request_body(prompt.system, &prompt.user, prompt.schema, prompt.max_output_tokens))
        }
    };
    let response = cancellable(request.send(), cancelled)
        .await?
        .map_err(|_| provider_error(provider, NotesError::ServiceUnavailable))?;
    if !response.status().is_success() {
        return Err(match provider {
            InferenceProvider::Ollama => NotesError::ProcessingFailed,
            InferenceProvider::OpenAi { .. } => NotesError::OpenAiRejected,
        });
    }
    let body = read_capped(response, cancelled).await?;
    match provider {
        InferenceProvider::Ollama => {
            let response: ChatResponse =
                serde_json::from_slice(&body).map_err(|_| NotesError::ProcessingFailed)?;
            (response.message.content.len() <= MAX_RESPONSE_BYTES)
                .then_some(response.message.content)
                .ok_or(NotesError::ProcessingFailed)
        }
        InferenceProvider::OpenAi { .. } => openai_output(&body),
    }
}

fn openai_request_body(system: &str, user: &str, schema: Value, max_output_tokens: u32) -> Value {
    json!({
        "model": OPENAI_MODEL, "store": false, "tools": [],
        "reasoning": {"effort":"none"}, "max_output_tokens": max_output_tokens,
        "input": [{"role":"system","content":system},{"role":"user","content":user}],
        "text": {"format":{"type":"json_schema","name":"meeting_notes","strict":true,"schema":schema}}
    })
}

fn openai_output(body: &[u8]) -> Result<String, NotesError> {
    let response: Value = serde_json::from_slice(body).map_err(|_| NotesError::OpenAiRejected)?;
    if response.get("status").and_then(Value::as_str) != Some("completed") {
        return Err(NotesError::OpenAiRejected);
    }
    let text = response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .find_map(|part| {
            (part.get("type").and_then(Value::as_str) == Some("output_text"))
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
        .ok_or(NotesError::OpenAiRejected)?;
    (text.len() <= MAX_RESPONSE_BYTES)
        .then(|| text.to_owned())
        .ok_or(NotesError::OpenAiRejected)
}

/// Race a local request/read against cancellation. Dropping the losing future closes its local
/// connection; it cannot continue sending transcript bytes after the native worker has stopped.
async fn cancellable<F, T, E>(future: F, cancelled: &AtomicBool) -> Result<Result<T, E>, NotesError>
where
    F: Future<Output = Result<T, E>>,
{
    let mut poll = tokio::time::interval(CANCEL_POLL);
    poll.tick().await;
    tokio::select! {
        result = future => Ok(result),
        _ = async {
            loop {
                poll.tick().await;
                if cancelled.load(Ordering::Acquire) { break; }
            }
        } => Err(NotesError::Interrupted),
    }
}

async fn read_capped(
    mut response: reqwest::Response,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, NotesError> {
    let mut body = Vec::new();
    while let Some(chunk) = cancellable(response.chunk(), cancelled)
        .await?
        .map_err(|_| NotesError::ProcessingFailed)?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(NotesError::ProcessingFailed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn response_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "properties": { "items": { "type": "array", "items": item_schema() } },
        "required": ["items"]
    })
}

fn item_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "text": { "type": "string", "maxLength": 800 },
            "kind": { "type": "string", "enum": ["decision", "action", "proposal", "context"] },
            "segmentIndex": { "type": "integer", "minimum": 0 },
            "evidence": { "type": "string", "maxLength": 1200 },
            "explicitOwner": { "type": ["string", "null"], "maxLength": 120 },
            "explicitDeadline": { "type": ["string", "null"], "maxLength": 120 }
        },
        "required": ["text", "kind", "segmentIndex", "evidence", "explicitOwner", "explicitDeadline"]
    })
}

#[derive(Deserialize)]
struct ChatResponse {
    message: ChatMessage,
}
#[derive(Deserialize)]
struct ChatMessage {
    content: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelGroups {
    #[serde(default)]
    items: Vec<ModelItem>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelItem {
    text: String,
    kind: String,
    segment_index: usize,
    evidence: String,
    explicit_owner: Option<String>,
    explicit_deadline: Option<String>,
}

fn append_valid(
    groups: &mut NoteGroups,
    model: ModelGroups,
    segments: &[Segment],
    chunk: &[PromptPart],
) {
    let allowed = chunk.iter().map(|part| part.index).collect::<HashSet<_>>();
    for item in model.items {
        let kind = item.kind.clone();
        let Some(item) = valid_item(item, segments, &allowed) else {
            continue;
        };
        match kind.as_str() {
            "decision" => groups.decisions.push(item),
            "action" => groups.action_items.push(item),
            "proposal" | "context" => {}
            _ => {}
        }
    }
}

/// Every confirmed outcome also contributes a sourced recap bullet. This guarantees a useful
/// Summary for meetings that contain only decisions and assignments, while action-only metadata
/// remains confined to Action items.
fn valid_item(item: ModelItem, segments: &[Segment], allowed: &HashSet<usize>) -> Option<NoteItem> {
    let segment = segments.get(item.segment_index)?;
    if !allowed.contains(&item.segment_index)
        || item.text.trim().is_empty()
        || item.text.len() > 800
    {
        return None;
    }
    // Models sometimes retain the prompt's `[index]` label. It is not transcript evidence, so
    // remove only this exact known prefix before requiring a contiguous verbatim match.
    let labeled_prefix = format!("[{}] ", item.segment_index);
    let evidence = item
        .evidence
        .trim()
        .strip_prefix(&labeled_prefix)
        .unwrap_or(item.evidence.trim());
    let substantive = evidence.split_whitespace().count() >= 2 || evidence.chars().count() >= 12;
    if evidence.is_empty() || !substantive || !segment.text.contains(evidence) {
        return None;
    }
    let owner = explicit_field(item.explicit_owner, evidence);
    let due_date = explicit_field(item.explicit_deadline, evidence);
    Some(NoteItem {
        // Do not display a model paraphrase as a factual claim. Classification is model-assisted,
        // but every visible decision/action/summary is the complete validated transcript segment.
        // Keeping the full segment preserves negations, conditions, and other qualifiers that a
        // short evidence span could otherwise omit.
        text: segment.text.trim().to_owned(),
        segment_index: item.segment_index,
        source: segment.source,
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        owner,
        due_date,
    })
}

fn explicit_field(value: Option<String>, evidence: &str) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()
            && evidence
                .to_ascii_lowercase()
                .contains(&value.to_ascii_lowercase()))
        .then(|| value.to_owned())
    })
}

fn deduplicate(groups: &mut NoteGroups) {
    deduplicate_items(&mut groups.summary);
    deduplicate_items(&mut groups.decisions);
    deduplicate_items(&mut groups.action_items);
}

#[derive(Deserialize)]
struct Verification {
    #[serde(default)]
    confirmed: Vec<Confirmed>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Confirmed {
    id: usize,
    kind: String,
}

/// A separate inference pass must confirm commitments against the cited passage and immediate
/// context. This prevents a first-pass category mistake from promoting a tentative proposal.
async fn verify_commitments(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    segments: &[Segment],
    groups: &mut NoteGroups,
    cancelled: &AtomicBool,
) -> Result<(), NotesError> {
    verify_commitments_at(client, model, provider, segments, groups, cancelled, None).await
}

async fn verify_commitments_at(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    segments: &[Segment],
    groups: &mut NoteGroups,
    cancelled: &AtomicBool,
    verification_url: Option<&str>,
) -> Result<(), NotesError> {
    let mut candidates = Vec::new();
    for item in &groups.decisions {
        candidates.push((item.segment_index, "decision", item.text.clone()));
    }
    for item in &groups.action_items {
        candidates.push((item.segment_index, "action", item.text.clone()));
    }
    candidates.sort();
    candidates.dedup();
    if matches!(provider, InferenceProvider::OpenAi { .. })
        && candidates.len() > MAX_CLOUD_COMMITMENT_CANDIDATES
    {
        return Err(NotesError::TranscriptTooLarge);
    }
    let mut confirmed = HashSet::new();
    // One candidate per request keeps source/context, system prompt, JSON schema and output
    // comfortably below the configured 8192-token context without relying on tokenizer guesses.
    for part in candidates.chunks(1) {
        let evidence = part
            .iter()
            .enumerate()
            .map(|(id, (index, kind, text))| {
                let before = index
                    .checked_sub(1)
                    .and_then(|i| segments.get(i))
                    .map(|s| utf8_parts(&s.text, 1200).into_iter().next().unwrap_or(""))
                    .unwrap_or("");
                let after = segments
                    .get(index + 1)
                    .map(|s| utf8_parts(&s.text, 1200).into_iter().next().unwrap_or(""))
                    .unwrap_or("");
                format!(
                    "id={id}; proposed={kind}; displayed={text}; previous={before}; cited={}; next={after}", utf8_parts(&segments[*index].text, 1600).into_iter().next().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let schema = json!({"type":"object","additionalProperties":false,"properties":{"confirmed":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{"id":{"type":"integer","minimum":0},"kind":{"type":"string","enum":["decision","action"]}},"required":["id","kind"]}}},"required":["confirmed"]});
        let content = infer_content_at(client, model, provider, InferencePrompt {
            system: "Independently verify proposed commitments using only cited text and immediate context. Confirm only an explicit final decision/approval/commitment or an explicit assigned/promised future action. Reject suggestions, maybes, questions, conditions, and unresolved options in every language. Return only confirmed entries.",
            user: evidence, schema, max_output_tokens: 512,
        }, cancelled, verification_url).await?;
        let verdict: Verification =
            serde_json::from_str(&content).map_err(|_| NotesError::ProcessingFailed)?;
        for result in verdict.confirmed {
            if let Some(candidate) = part.get(result.id)
                && candidate.1 == result.kind
            {
                confirmed.insert((candidate.0, result.kind, candidate.2.clone()));
            }
        }
    }
    groups.decisions.retain(|item| {
        confirmed.contains(&(item.segment_index, "decision".to_owned(), item.text.clone()))
    });
    groups.action_items.retain(|item| {
        confirmed.contains(&(item.segment_index, "action".to_owned(), item.text.clone()))
    });
    Ok(())
}

fn deduplicate_items(items: &mut Vec<NoteItem>) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert((item.segment_index, item.text.to_ascii_lowercase())));
}

fn interrupted(cancelled: &AtomicBool) -> Result<(), NotesError> {
    (!cancelled.load(Ordering::Acquire))
        .then_some(())
        .ok_or(NotesError::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(text: &str) -> Segment {
        Segment {
            source: Source::You,
            start_ms: 1,
            end_ms: 2,
            text: text.to_owned(),
        }
    }

    #[test]
    fn malformed_or_uncited_model_claims_are_not_displayed() {
        let segments = vec![segment("Ava will send the report by Friday.")];
        let allowed = HashSet::from([0]);
        let valid = ModelItem {
            text: "Ava sends it".into(),
            kind: "action".into(),
            segment_index: 0,
            evidence: "Ava will send the report by Friday.".into(),
            explicit_owner: Some("Ava".into()),
            explicit_deadline: Some("Friday".into()),
        };
        assert!(valid_item(valid, &segments, &allowed).is_some());
        let invented = ModelItem {
            text: "Budget approved".into(),
            kind: "decision".into(),
            segment_index: 0,
            evidence: "approved".into(),
            explicit_owner: None,
            explicit_deadline: None,
        };
        assert!(valid_item(invented, &segments, &allowed).is_none());
        let wrong_index = ModelItem {
            text: "Ava sends it".into(),
            kind: "action".into(),
            segment_index: 7,
            evidence: "Ava".into(),
            explicit_owner: None,
            explicit_deadline: None,
        };
        assert!(valid_item(wrong_index, &segments, &allowed).is_none());
    }

    #[test]
    fn chunks_cover_every_segment_without_an_unbounded_request() {
        let segments = (0..40)
            .map(|index| segment(&format!("{index}: {}", "x".repeat(900))))
            .collect::<Vec<_>>();
        let chunks = bounded_chunks(&segments);
        let included = chunks
            .into_iter()
            .flatten()
            .map(|part| part.index)
            .collect::<Vec<_>>();
        assert_eq!(included, (0..segments.len()).collect::<Vec<_>>());
    }

    #[test]
    fn unicode_whitespace_split_preserves_all_utf8() {
        let text = format!("{}\u{3000}{}", "a".repeat(10_000), "終".repeat(20));
        let parts = utf8_parts(&text, 1024);
        assert_eq!(parts.concat(), text);
        assert!(parts.iter().all(|part| part.is_char_boundary(part.len())));
    }

    #[test]
    fn openai_wire_body_is_private_and_strict() {
        let body = openai_request_body("system", "transcript", response_schema(), 128);
        assert_eq!(body["model"], OPENAI_MODEL);
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"], json!([]));
        assert_eq!(body["reasoning"]["effort"], "none");
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        assert_eq!(body["text"]["format"]["strict"], true);
        assert_eq!(OPENAI_RESPONSES_URL, "https://api.openai.com/v1/responses");
    }

    #[test]
    fn openai_response_requires_completed_status_and_output_text() {
        let completed = br#"{"status":"completed","output":[{"content":[{"type":"output_text","text":"{\"items\":[]}"}]}]}"#;
        assert_eq!(openai_output(completed).as_deref(), Ok("{\"items\":[]}"));
        let refused = br#"{"status":"incomplete","output":[]}"#;
        assert!(matches!(
            openai_output(refused),
            Err(NotesError::OpenAiRejected)
        ));
    }

    #[test]
    fn cancellation_wins_while_worker_is_waiting() {
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            extract(&[segment("hello")], &InferenceProvider::Ollama, &cancelled),
            Err(NotesError::Interrupted)
        ));
    }

    #[test]
    fn cloud_notes_reject_oversized_transcript_before_key_or_client_work() {
        let cancelled = AtomicBool::new(false);
        let provider = InferenceProvider::OpenAi {
            api_key: String::new(),
        };
        let bytes = vec![segment(&"x".repeat(MAX_TRANSCRIPT_BYTES + 1))];
        assert!(matches!(
            extract(&bytes, &provider, &cancelled),
            Err(NotesError::TranscriptTooLarge)
        ));
        let segments = (0..=MAX_CLOUD_TRANSCRIPT_SEGMENTS)
            .map(|_| segment(""))
            .collect::<Vec<_>>();
        assert!(matches!(
            extract(&segments, &provider, &cancelled),
            Err(NotesError::TranscriptTooLarge)
        ));
    }

    #[test]
    #[ignore = "requires the isolated local Ollama at OPENKRISP_NOTES_TEST_PORT"]
    fn real_local_model_extracts_grounded_synthetic_notes() {
        let segments = vec![
            segment("We have decided to launch the pilot on Monday."),
            segment("Ava will send the launch checklist by Friday."),
            segment("Maybe we could add a dashboard later."),
        ];
        let cancelled = AtomicBool::new(false);
        let notes = extract(&segments, &InferenceProvider::Ollama, &cancelled)
            .expect("local qwen model result");
        let all = notes
            .summary
            .iter()
            .chain(&notes.decisions)
            .chain(&notes.action_items)
            .collect::<Vec<_>>();
        assert!(all.iter().all(|item| item.segment_index < segments.len()));
        assert!(notes.decisions.iter().any(|item| item.segment_index == 0));
        assert!(
            !notes.summary.is_empty(),
            "model should select a sourced meeting recap"
        );
        assert!(
            notes
                .summary
                .iter()
                .all(|item| item.segment_index < segments.len())
        );
        assert!(notes.action_items.iter().any(|item| {
            item.segment_index == 1
                && item.owner.as_deref() == Some("Ava")
                && item.due_date.as_deref() == Some("Friday")
        }));
        assert!(notes.decisions.iter().all(|item| item.segment_index != 2));
        assert!(
            notes
                .action_items
                .iter()
                .all(|item| item.segment_index != 2)
        );
    }
}
