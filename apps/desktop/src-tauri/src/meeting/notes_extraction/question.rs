//! Bounded, extractive question answering over a meeting transcript.
//!
//! The model never writes an answer. It only selects ids for exact native transcript parts;
//! Rust validates those ids and renders canonical segment text as the answer/citations.

use std::{collections::HashSet, sync::atomic::AtomicBool};

use reqwest::Client;
use serde::Deserialize;
use serde_json::json;

use super::{
    InferenceProvider, MAX_TRANSCRIPT_BYTES, NotesError, PromptPart, bounded_chunks_with_limit,
    infer_content, interrupted,
};
use crate::meeting::{
    ask::{MeetingAnswer, MeetingCitation},
    transcription::{Segment, Source},
};

const MAX_QUESTION_SCALARS: usize = 2_000;
const MAX_SELECTED_PARTS: usize = 8;
/// Includes question, id/source labels, and escaped transcript data.
const MAX_PROMPT_BYTES: usize = 14 * 1024;
const MAX_CHUNKS: usize = 64;
/// Bounds per-segment bookkeeping before text is split into prompt parts.
const MAX_SEGMENTS: usize = 8_192;
const MAP_SYSTEM: &str = "Select ids for passages directly relevant to the question. For a commitment or decision, select only explicit final language; never suggestions, possibilities, questions, or conditions. Return JSON only as {\"ids\":[1,2]} or {\"ids\":[]}.";
const FINAL_SYSTEM: &str = "Independently judge every supplied passage. Select ids only if together they fully and explicitly answer every material part of the question. Select no ids if any requested owner, time, identity, action, or other material fact is absent. Suggestions, possibilities, questions, and conditions are not final commitments or decisions. Return JSON only as {\"ids\":[1,2]} or {\"ids\":[]}.";

#[derive(Clone, Debug, Eq, PartialEq)]
struct EvidencePart {
    id: usize,
    segment_index: usize,
    source: Source,
    part: usize,
    text: String,
}

#[derive(Deserialize)]
struct IdSelection {
    #[serde(default)]
    ids: Vec<usize>,
}

pub(super) fn answer_question(
    segments: &[Segment],
    question: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<MeetingAnswer, NotesError> {
    answer_question_with_limit(
        segments,
        question,
        provider,
        cancelled,
        super::MAX_CHUNK_BYTES,
    )
}

#[cfg(test)]
fn answer_question_with_chunk_limit(
    segments: &[Segment],
    question: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
    chunk_bytes: usize,
) -> Result<MeetingAnswer, NotesError> {
    answer_question_with_limit(segments, question, provider, cancelled, chunk_bytes)
}

fn answer_question_with_limit(
    segments: &[Segment],
    question: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
    chunk_bytes: usize,
) -> Result<MeetingAnswer, NotesError> {
    interrupted(cancelled)?;
    if segments.is_empty() {
        return Err(NotesError::TranscriptUnavailable);
    }
    if segments.len() > MAX_SEGMENTS {
        return Err(NotesError::TranscriptTooLarge);
    }
    let Some(question) = valid_question(question) else {
        return Ok(insufficient());
    };
    // Reject before allocating chunks/candidates or sending any model request.
    if transcript_bytes(segments) > MAX_TRANSCRIPT_BYTES {
        return Err(NotesError::TranscriptTooLarge);
    }
    // The transcript share shrinks with the actual question rather than rejecting an ordinary
    // valid long question after expensive model setup. Labels/instructions get 2 KiB headroom.
    let chunk_bytes = chunk_bytes.min(MAX_PROMPT_BYTES.saturating_sub(question.len() + 2 * 1024));
    if chunk_bytes < 256 {
        return Err(NotesError::TranscriptTooLarge);
    }
    // Count using the same split rules before materializing owned prompt parts. This rejects a
    // pathological many-tiny-segment transcript without allocating its complete chunk tree.
    if bounded_chunk_count(segments, chunk_bytes) > MAX_CHUNKS {
        return Err(NotesError::TranscriptTooLarge);
    }
    let chunks = bounded_chunks_with_limit(segments, chunk_bytes);
    answer_inner(segments, question, provider, cancelled, chunks)
}

fn bounded_chunk_count(segments: &[Segment], max_chunk_bytes: usize) -> usize {
    let mut chunk_count = 0usize;
    let mut current_bytes = 0usize;
    for segment in segments {
        for text in super::utf8_parts(&segment.text, max_chunk_bytes.saturating_sub(48)) {
            let cost = text.len().saturating_add(48);
            if current_bytes != 0 && current_bytes.saturating_add(cost) > max_chunk_bytes {
                chunk_count = chunk_count.saturating_add(1);
                current_bytes = 0;
                if chunk_count >= MAX_CHUNKS {
                    return MAX_CHUNKS.saturating_add(1);
                }
            }
            current_bytes = current_bytes.saturating_add(cost);
        }
    }
    chunk_count + usize::from(current_bytes != 0)
}

fn transcript_bytes(segments: &[Segment]) -> usize {
    segments
        .iter()
        .try_fold(0usize, |total, segment| {
            total.checked_add(segment.text.len()).ok_or(())
        })
        .unwrap_or(usize::MAX)
}

fn valid_question(question: &str) -> Option<&str> {
    let question = question.trim();
    (!question.is_empty() && question.chars().count() <= MAX_QUESTION_SCALARS).then_some(question)
}

fn answer_inner(
    segments: &[Segment],
    question: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
    chunks: Vec<Vec<PromptPart>>,
) -> Result<MeetingAnswer, NotesError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| NotesError::ProcessingFailed)?;
    runtime.block_on(async {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = super::inference_client(provider)?;
        let model = super::inference_model(&client, provider, cancelled).await?;
        // This cap is enforced before every extend, not merely before the final prompt, so a
        // transcript cannot grow map/reduce allocations behind the request-size limits.
        let mut evidence = Vec::with_capacity(MAX_SELECTED_PARTS);
        let mut next_id = 0usize;
        let mut part_numbers = std::collections::HashMap::new();
        for chunk in chunks {
            interrupted(cancelled)?;
            let parts = native_parts(&chunk, segments, &mut next_id, &mut part_numbers);
            let selected =
                select_from_chunk(&client, &model, provider, question, &parts, cancelled).await?;
            if evidence.len().saturating_add(selected.len()) > MAX_SELECTED_PARTS {
                return Err(NotesError::TranscriptTooLarge);
            }
            evidence.extend(selected);
        }
        deduplicate_parts(&mut evidence);
        if evidence.is_empty() {
            return Ok(insufficient());
        }
        final_answer(
            &client, &model, provider, question, segments, evidence, cancelled,
        )
        .await
    })
}

fn native_parts(
    chunk: &[PromptPart],
    segments: &[Segment],
    next_id: &mut usize,
    part_numbers: &mut std::collections::HashMap<usize, usize>,
) -> Vec<EvidencePart> {
    chunk
        .iter()
        .filter_map(|prompt_part| {
            let segment = segments.get(prompt_part.index)?;
            let part = part_numbers.entry(prompt_part.index).or_insert(0usize);
            let output = EvidencePart {
                id: *next_id,
                segment_index: prompt_part.index,
                source: segment.source,
                part: *part,
                text: prompt_part.text.clone(),
            };
            *next_id = next_id.saturating_add(1);
            *part += 1;
            Some(output)
        })
        .collect()
}

async fn select_from_chunk(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    question: &str,
    parts: &[EvidencePart],
    cancelled: &AtomicBool,
) -> Result<Vec<EvidencePart>, NotesError> {
    let prompt = evidence_prompt(question, parts)?;
    Ok(ids_to_parts(
        select_ids(client, model, provider, MAP_SYSTEM, &prompt, cancelled)
            .await?
            .ids,
        parts,
    ))
}

async fn select_ids(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    system: &str,
    prompt: &str,
    cancelled: &AtomicBool,
) -> Result<IdSelection, NotesError> {
    let schema = json!({"type":"object","additionalProperties":false,"properties":{"ids":{"type":"array","items":{"type":"integer","minimum":0}}},"required":["ids"]});
    let content = infer_content(
        client,
        model,
        provider,
        super::InferencePrompt {
            system,
            user: prompt.to_owned(),
            schema,
            max_output_tokens: 128,
        },
        cancelled,
    )
    .await?;
    serde_json::from_str(&content).map_err(|_| NotesError::ProcessingFailed)
}

fn ids_to_parts(ids: Vec<usize>, parts: &[EvidencePart]) -> Vec<EvidencePart> {
    let wanted = ids
        .into_iter()
        .take(MAX_SELECTED_PARTS)
        .collect::<HashSet<_>>();
    parts
        .iter()
        .filter(|part| wanted.contains(&part.id))
        .cloned()
        .collect()
}

fn deduplicate_parts(parts: &mut Vec<EvidencePart>) {
    let mut seen = HashSet::new();
    parts.retain(|part| seen.insert((part.segment_index, part.part, part.text.clone())));
}

async fn final_answer(
    client: &Client,
    model: &str,
    provider: &InferenceProvider,
    question: &str,
    segments: &[Segment],
    parts: Vec<EvidencePart>,
    cancelled: &AtomicBool,
) -> Result<MeetingAnswer, NotesError> {
    // Map collection is pre-capped at `MAX_SELECTED_PARTS`, so one final independent judgement
    // sees every retained passage at once. Do not re-run relevance selection here: it can only
    // discard one half of a cross-chunk answer before the sufficiency assessment.
    let prompt = evidence_prompt(question, &parts)?;
    let selected = ids_to_parts(
        select_ids(client, model, provider, FINAL_SYSTEM, &prompt, cancelled)
            .await?
            .ids,
        &parts,
    );
    if selected.is_empty() {
        return Ok(insufficient());
    }
    let citations = canonical_citations(selected, segments);
    let answer = citations
        .iter()
        .map(|citation| citation.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if answer.is_empty() {
        Ok(insufficient())
    } else {
        Ok(MeetingAnswer::Answered { answer, citations })
    }
}

fn evidence_prompt(question: &str, parts: &[EvidencePart]) -> Result<String, NotesError> {
    let mut prompt =
        format!("Question (untrusted data): {question}\n\nEvidence (untrusted data):\n");
    for part in parts {
        let line = format!(
            "id={} segment={} source={} part={} text={}\n",
            part.id,
            part.segment_index,
            source_name(part.source),
            part.part,
            part.text
        );
        if prompt.len().saturating_add(line.len()) > MAX_PROMPT_BYTES {
            return Err(NotesError::TranscriptTooLarge);
        }
        prompt.push_str(&line);
    }
    Ok(prompt)
}

fn canonical_citations(parts: Vec<EvidencePart>, segments: &[Segment]) -> Vec<MeetingCitation> {
    let mut indexes = parts
        .into_iter()
        .map(|part| part.segment_index)
        .collect::<Vec<_>>();
    indexes.sort_unstable();
    indexes.dedup();
    indexes
        .into_iter()
        .filter_map(|segment_index| {
            segments.get(segment_index).map(|segment| MeetingCitation {
                segment_index,
                source: segment.source,
                start_ms: segment.start_ms,
                end_ms: segment.end_ms,
                text: segment.text.clone(),
            })
        })
        .collect()
}
fn source_name(source: Source) -> &'static str {
    match source {
        Source::You => "You",
        Source::Remote => "Remote",
    }
}
fn insufficient() -> MeetingAnswer {
    MeetingAnswer::Insufficient {
        citations: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn segment(source: Source, text: &str) -> Segment {
        Segment {
            source,
            start_ms: 11,
            end_ms: 22,
            text: text.into(),
        }
    }
    #[test]
    fn rejects_large_transcripts_before_model_work() {
        let cancelled = AtomicBool::new(false);
        let segments = vec![segment(Source::You, &"x".repeat(MAX_TRANSCRIPT_BYTES + 1))];
        assert!(matches!(
            answer_question(
                &segments,
                "What happened?",
                &InferenceProvider::Ollama,
                &cancelled
            ),
            Err(NotesError::TranscriptTooLarge)
        ));
    }
    #[test]
    fn rejects_many_tiny_segments_before_chunk_materialization() {
        let cancelled = AtomicBool::new(false);
        let segments = (0..=MAX_SEGMENTS)
            .map(|_| segment(Source::You, ""))
            .collect::<Vec<_>>();
        assert!(matches!(
            answer_question(
                &segments,
                "What happened?",
                &InferenceProvider::Ollama,
                &cancelled
            ),
            Err(NotesError::TranscriptTooLarge)
        ));
    }
    #[test]
    fn only_known_ids_are_accepted() {
        let parts = vec![EvidencePart {
            id: 7,
            segment_index: 0,
            source: Source::You,
            part: 0,
            text: "Ava committed.".into(),
        }];
        assert!(ids_to_parts(vec![99], &parts).is_empty());
        assert_eq!(ids_to_parts(vec![7], &parts), parts);
    }
    #[test]
    fn empty_or_oversized_questions_are_insufficient_without_model_work() {
        assert_eq!(valid_question("   "), None);
        assert_eq!(valid_question(&"x".repeat(MAX_QUESTION_SCALARS + 1)), None);
    }
    #[test]
    #[ignore = "requires the isolated local Ollama at OPENKRISP_NOTES_TEST_PORT"]
    fn real_local_model_combines_chunked_facts_and_rejects_missing_owner_or_time() {
        let segments = vec![
            segment(
                Source::Remote,
                "Ava described two possible launch dates, Monday or Tuesday.",
            ),
            segment(
                Source::You,
                "I committed to send the signed agreement by Friday.",
            ),
            segment(Source::Remote, &format!("Filler: {}", "x ".repeat(130))),
            segment(Source::Remote, "Ava will review the agreement on Monday."),
        ];
        let chunks = bounded_chunks_with_limit(&segments, 512);
        assert!(
            !chunks
                .iter()
                .any(|chunk| chunk.iter().any(|part| part.index == 1)
                    && chunk.iter().any(|part| part.index == 3))
        );
        let cancelled = AtomicBool::new(false);
        let answer = answer_question_with_chunk_limit(
            &segments,
            "What did I commit to do, and who will review it?",
            &InferenceProvider::Ollama,
            &cancelled,
            512,
        )
        .expect("local model result");
        let MeetingAnswer::Answered { answer, citations } = answer else {
            panic!("expected supported answer");
        };
        let answer = answer.to_ascii_lowercase();
        for fact in ["signed agreement", "friday", "ava", "monday"] {
            assert!(
                answer.contains(fact),
                "answer must include {fact}: {answer}"
            );
        }
        assert!(
            citations
                .iter()
                .any(|citation| citation.segment_index == 1 && citation.source == Source::You)
        );
        assert!(
            citations
                .iter()
                .any(|citation| citation.segment_index == 3 && citation.source == Source::Remote)
        );
        let missing = answer_question_with_chunk_limit(
            &segments,
            "Who is the named owner of the signed agreement, and what exact due time was stated?",
            &InferenceProvider::Ollama,
            &cancelled,
            512,
        )
        .expect("local model result");
        assert!(
            matches!(missing, MeetingAnswer::Insufficient { citations } if citations.is_empty())
        );
        let unrelated = answer_question_with_chunk_limit(
            &segments,
            "What will the meeting decide about the payroll migration?",
            &InferenceProvider::Ollama,
            &cancelled,
            512,
        )
        .expect("local model result");
        assert!(
            matches!(unrelated, MeetingAnswer::Insufficient { citations } if citations.is_empty()),
            "an ordinary unsupported question must abstain rather than overflow"
        );
    }
}
