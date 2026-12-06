//! Grounded meeting recap selection.
//!
//! Summary is intentionally a separate pass from commitment extraction: a useful recap also
//! covers explanations, status, and other context-only discussion.  The model only ranks cited
//! source segment ids; it never supplies text that is shown to the user.

use std::{collections::HashSet, sync::atomic::AtomicBool};

use reqwest::Client;
use serde::Deserialize;
use serde_json::json;

use super::super::transcription::Segment;
use super::{
    ChatResponse, NoteItem, NotesError, PromptPart, bounded_chunks, cancellable, interrupted,
    ollama_url, read_capped,
};

const MAP_CANDIDATES: usize = 4;
const REDUCE_INPUTS: usize = 20;
const SUMMARY_LIMIT: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Candidate {
    segment_index: usize,
    text: String,
}

/// Select a compact, source-grounded recap across the entire transcript.
///
/// Every bounded transcript chunk gets a chance to nominate salient evidence. Nominations are
/// then ranked in bounded tournament rounds, so later material is as eligible as early material
/// and no request grows with the meeting length.
pub(super) async fn summarize(
    client: &Client,
    model: &str,
    segments: &[Segment],
    cancelled: &AtomicBool,
) -> Result<Vec<NoteItem>, NotesError> {
    let mut candidates = Vec::new();
    for chunk in bounded_chunks(segments) {
        interrupted(cancelled)?;
        candidates.extend(nominate(client, model, segments, &chunk, cancelled).await?);
    }
    deduplicate(&mut candidates);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    while candidates.len() > SUMMARY_LIMIT {
        let mut next = Vec::new();
        for batch in candidates.chunks(REDUCE_INPUTS) {
            interrupted(cancelled)?;
            next.extend(rank(client, model, batch, cancelled).await?);
        }
        deduplicate(&mut next);
        candidates = next;
    }
    Ok(candidates
        .into_iter()
        .take(SUMMARY_LIMIT)
        .filter_map(|candidate| item_from_candidate(candidate, segments))
        .collect())
}

async fn nominate(
    client: &Client,
    model: &str,
    segments: &[Segment],
    chunk: &[PromptPart],
    cancelled: &AtomicBool,
) -> Result<Vec<Candidate>, NotesError> {
    let transcript = chunk
        .iter()
        .map(|part| format!("[{}] {}", part.index, part.text))
        .collect::<Vec<_>>()
        .join("\n");
    let schema = json!({
        "type": "object", "additionalProperties": false,
        "properties": { "ids": { "type": "array", "maxItems": MAP_CANDIDATES,
            "items": { "type": "integer", "minimum": 0 }
        }},
        "required": ["ids"]
    });
    let request = json!({
        "model": model, "stream": false,
        "options": { "temperature": 0, "num_ctx": 8192, "num_predict": 1024 },
        "format": schema,
        "messages": [
            { "role": "system", "content": "Select one to four segment ids that make the best concise meeting recap. When two or more substantive points are available, select at least two so the recap covers outcomes, progress, rationale, risks, or context; a meeting with no decision still needs its important discussion summarized. Return ids only. Do not invent facts, times, people, or references, and do not select by transcript position." },
            { "role": "user", "content": format!("Transcript segments:\n{transcript}") }
        ]
    });
    let response = cancellable(
        client.post(ollama_url("/api/chat")).json(&request).send(),
        cancelled,
    )
    .await?
    .map_err(|_| NotesError::ServiceUnavailable)?;
    if !response.status().is_success() {
        return Err(NotesError::ProcessingFailed);
    }
    let body = read_capped(response, cancelled).await?;
    let chat: ChatResponse =
        serde_json::from_slice(&body).map_err(|_| NotesError::ProcessingFailed)?;
    let selected: IdSelection =
        serde_json::from_str(&chat.message.content).map_err(|_| NotesError::ProcessingFailed)?;
    Ok(valid_nominations(selected, segments, chunk))
}

async fn rank(
    client: &Client,
    model: &str,
    candidates: &[Candidate],
    cancelled: &AtomicBool,
) -> Result<Vec<Candidate>, NotesError> {
    let choices = candidates
        .iter()
        .enumerate()
        .map(|(id, candidate)| {
            format!(
                "id={id}; segment={}; evidence={}",
                candidate.segment_index,
                preview(&candidate.text)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let schema = json!({
        "type": "object", "additionalProperties": false,
        "properties": { "ids": { "type": "array", "maxItems": SUMMARY_LIMIT,
            "items": { "type": "integer", "minimum": 0 }
        }},
        "required": ["ids"]
    });
    let request = json!({
        "model": model, "stream": false,
        "options": { "temperature": 0, "num_ctx": 8192, "num_predict": 256 },
        "format": schema,
        "messages": [
            { "role": "system", "content": "Rank the candidate transcript passages into a concise, representative meeting recap. Return one to four ids only. Prefer informational coverage and importance, including important late material when warranted; never select based only on position. Do not add text or facts." },
            { "role": "user", "content": format!("Candidates:\n{choices}") }
        ]
    });
    let response = cancellable(
        client.post(ollama_url("/api/chat")).json(&request).send(),
        cancelled,
    )
    .await?
    .map_err(|_| NotesError::ServiceUnavailable)?;
    if !response.status().is_success() {
        return Err(NotesError::ProcessingFailed);
    }
    let body = read_capped(response, cancelled).await?;
    let chat: ChatResponse =
        serde_json::from_slice(&body).map_err(|_| NotesError::ProcessingFailed)?;
    let selected: Ranking =
        serde_json::from_str(&chat.message.content).map_err(|_| NotesError::ProcessingFailed)?;
    let ranked = valid_ranking(selected, candidates);
    (!ranked.is_empty())
        .then_some(ranked)
        .ok_or(NotesError::ProcessingFailed)
}

#[derive(Deserialize)]
struct IdSelection {
    #[serde(default)]
    ids: Vec<usize>,
}

#[derive(Deserialize)]
struct Ranking {
    #[serde(default)]
    ids: Vec<usize>,
}

fn valid_nominations(
    selection: IdSelection,
    segments: &[Segment],
    chunk: &[PromptPart],
) -> Vec<Candidate> {
    let allowed = chunk.iter().map(|part| part.index).collect::<HashSet<_>>();
    selection
        .ids
        .into_iter()
        .take(MAP_CANDIDATES)
        .filter_map(|segment_index| {
            let segment = segments.get(segment_index)?;
            (allowed.contains(&segment_index) && meaningful(&segment.text)).then(|| Candidate {
                segment_index,
                // Canonical transcript text, never a model paraphrase or clipped span.
                text: segment.text.clone(),
            })
        })
        .collect()
}

fn valid_ranking(ranking: Ranking, candidates: &[Candidate]) -> Vec<Candidate> {
    let mut seen = HashSet::new();
    ranking
        .ids
        .into_iter()
        .take(SUMMARY_LIMIT)
        .filter_map(|id| candidates.get(id).cloned().filter(|_| seen.insert(id)))
        .collect()
}

fn meaningful(text: &str) -> bool {
    text.split_whitespace().count() >= 2 || text.chars().count() >= 12
}

/// Bound reducer prompts even for long non-ASCII segments. The preview is never displayed;
/// resulting notes retain the complete canonical source segment and its qualifiers.
fn preview(text: &str) -> &str {
    const MAX_BYTES: usize = 320;
    if text.len() <= MAX_BYTES {
        return text;
    }
    let mut end = MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end]
        .rfind(['.', '!', '?', '\n'])
        .filter(|&split| split >= 40)
        .map(|split| &text[..=split])
        .unwrap_or(&text[..end])
}

fn item_from_candidate(candidate: Candidate, segments: &[Segment]) -> Option<NoteItem> {
    let segment = segments.get(candidate.segment_index)?;
    Some(NoteItem {
        text: candidate.text,
        segment_index: candidate.segment_index,
        source: segment.source,
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        owner: None,
        due_date: None,
    })
}

fn deduplicate(candidates: &mut Vec<Candidate>) {
    let mut seen = HashSet::new();
    candidates.retain(|candidate| {
        seen.insert((candidate.segment_index, candidate.text.to_ascii_lowercase()))
    });
}

#[cfg(test)]
mod tests {
    use super::super::super::transcription::Source;
    use super::*;

    fn segment(text: &str) -> Segment {
        Segment {
            source: Source::You,
            start_ms: 10,
            end_ms: 20,
            text: text.to_owned(),
        }
    }

    #[test]
    fn accepts_only_cited_ids_and_exact_passages() {
        let segments = vec![segment("The integration is stable after the migration.")];
        let chunk = vec![PromptPart {
            index: 0,
            text: segments[0].text.clone(),
        }];
        let valid = valid_nominations(IdSelection { ids: vec![0] }, &segments, &chunk);
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].text, segments[0].text);
        let invalid_id = valid_nominations(IdSelection { ids: vec![4] }, &segments, &chunk);
        assert!(invalid_id.is_empty());
    }

    #[test]
    fn ranking_keeps_later_salient_candidate_when_model_selects_it() {
        let candidates = vec![
            Candidate {
                segment_index: 0,
                text: "We reviewed last week's metrics.".into(),
            },
            Candidate {
                segment_index: 19,
                text: "The security fix is ready for release today.".into(),
            },
        ];
        let ranked = valid_ranking(Ranking { ids: vec![1] }, &candidates);
        assert_eq!(ranked, vec![candidates[1].clone()]);
    }

    #[test]
    fn context_only_recap_is_a_grounded_note_without_commitment_metadata() {
        let segments = vec![segment(
            "Customers are confused by the current onboarding wording.",
        )];
        let item = item_from_candidate(
            Candidate {
                segment_index: 0,
                text: "Customers are confused by the current onboarding wording.".into(),
            },
            &segments,
        )
        .expect("valid context candidate");
        assert_eq!(item.text, segments[0].text);
        assert_eq!(item.owner, None);
        assert_eq!(item.due_date, None);
    }

    #[test]
    #[ignore = "requires the isolated local Ollama at OPENKRISP_NOTES_TEST_PORT"]
    fn real_local_model_selects_cited_context_recap() {
        let segments = vec![
            segment(
                "The onboarding wording is confusing customers and increasing support requests.",
            ),
            segment(
                "The team traced the issue to the account-verification step, not the pricing page.",
            ),
            segment(
                "Research shows the verification explanation needs plainer language for first-time users.",
            ),
        ];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder().no_proxy().build().expect("local client");
        let cancelled = AtomicBool::new(false);
        let recap = runtime
            .block_on(summarize(&client, "qwen2.5:3b", &segments, &cancelled))
            .expect("local summary");
        assert!((1..=4).contains(&recap.len()));
        for item in &recap {
            let source = &segments[item.segment_index];
            assert_eq!(item.text, source.text, "summary remains full source text");
            assert_eq!(item.source, source.source);
            assert_eq!(item.start_ms, source.start_ms);
            assert_eq!(item.end_ms, source.end_ms);
            assert_eq!(item.owner, None);
            assert_eq!(item.due_date, None);
            eprintln!("summary citation [{}]: {}", item.segment_index, item.text);
        }
    }
}
