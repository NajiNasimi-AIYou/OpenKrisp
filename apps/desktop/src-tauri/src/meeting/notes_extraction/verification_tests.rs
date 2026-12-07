//! Deterministic regression coverage for the independent commitment verifier.

use std::{
    collections::HashSet,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    sync::atomic::AtomicBool,
    thread,
};

use reqwest::{Client, redirect::Policy};
use serde_json::json;

use super::{
    InferenceProvider, ModelGroups, ModelItem, NoteGroups, PromptPart, Source, append_valid,
    valid_item, verify_commitments_at,
};
use crate::meeting::transcription::Segment;

fn segment(text: &str) -> Segment {
    Segment {
        source: Source::You,
        start_ms: 1,
        end_ms: 2,
        text: text.to_owned(),
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut buffer).expect("read test request");
        assert_ne!(read, 0, "test client closed before completing request");
        request.extend_from_slice(&buffer[..read]);
        if let Some(position) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = std::str::from_utf8(&request[..header_end]).expect("ASCII HTTP headers");
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("content length")
        .parse::<usize>()
        .expect("numeric content length");
    while request.len() < header_end + content_length {
        let read = stream.read(&mut buffer).expect("read request body");
        assert_ne!(read, 0, "test client closed before sending request body");
        request.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8(request[header_end..header_end + content_length].to_vec())
        .expect("UTF-8 JSON request")
}

fn spawn_verifier() -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind loopback-only test listener");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept verifier request");
            let request = read_request(&mut stream);
            let verdict = if request.contains(
                "displayed=If leadership agrees, we could revisit the timeline next week.",
            ) {
                r#"{"confirmed":[]}"#
            } else if request.contains("displayed=We approved the launch plan.") {
                r#"{"confirmed":[{"id":0,"kind":"decision"}]}"#
            } else if request.contains("displayed=Mina will send the checklist by Friday.") {
                r#"{"confirmed":[{"id":0,"kind":"action"}]}"#
            } else {
                panic!("unexpected verifier candidate: {request}");
            };
            let response = json!({ "message": { "content": verdict } }).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .expect("respond to verifier request");
            stream.flush().expect("flush verifier response");
            requests.push(request);
        }
        requests
    });
    (url, worker)
}

#[test]
fn verifier_rejects_tentative_mislabeled_commitment_and_keeps_real_outcomes() {
    let segments = vec![
        segment("If leadership agrees, we could revisit the timeline next week."),
        segment("We approved the launch plan."),
        segment("Mina will send the checklist by Friday."),
    ];
    let fabricated_display = "The timeline revision was approved.";
    let first_pass = ModelGroups {
        items: vec![
            ModelItem {
                text: fabricated_display.to_owned(),
                kind: "decision".to_owned(),
                segment_index: 0,
                evidence: "If leadership agrees, we could revisit the timeline next week."
                    .to_owned(),
                explicit_owner: None,
                explicit_deadline: None,
            },
            ModelItem {
                text: "Launch plan approved".to_owned(),
                kind: "decision".to_owned(),
                segment_index: 1,
                evidence: "We approved the launch plan.".to_owned(),
                explicit_owner: None,
                explicit_deadline: None,
            },
            ModelItem {
                text: "Mina sends checklist".to_owned(),
                kind: "action".to_owned(),
                segment_index: 2,
                evidence: "Mina will send the checklist by Friday.".to_owned(),
                explicit_owner: Some("Mina".to_owned()),
                explicit_deadline: Some("Friday".to_owned()),
            },
        ],
    };
    let mut groups = NoteGroups::default();
    let chunk = segments
        .iter()
        .enumerate()
        .map(|(index, segment)| PromptPart {
            index,
            text: segment.text.clone(),
        })
        .collect::<Vec<_>>();
    append_valid(&mut groups, first_pass, &segments, &chunk);
    assert_eq!(groups.decisions.len(), 2);
    assert_eq!(groups.action_items.len(), 1);

    let (url, worker) = spawn_verifier();
    let cancelled = AtomicBool::new(false);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test Tokio runtime");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .expect("loopback client");
    runtime
        .block_on(verify_commitments_at(
            &client,
            "test-model",
            &InferenceProvider::Ollama,
            &segments,
            &mut groups,
            &cancelled,
            Some(&url),
        ))
        .expect("verifier response");
    let requests = worker.join().expect("verifier thread");

    assert_eq!(groups.decisions.len(), 1);
    assert_eq!(groups.decisions[0].text, "We approved the launch plan.");
    assert_eq!(groups.action_items.len(), 1);
    assert_eq!(
        groups.action_items[0].text,
        "Mina will send the checklist by Friday."
    );
    assert!(
        groups
            .decisions
            .iter()
            .chain(&groups.action_items)
            .all(|item| item.text != segments[0].text && item.text != fabricated_display)
    );
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .any(|request| request.contains(&segments[0].text))
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.contains(fabricated_display))
    );
}

#[test]
fn validated_items_keep_complete_segment_qualifiers() {
    let segments = vec![
        segment("We did not approve the proposed budget."),
        segment("If legal signs off, we will ship next week."),
    ];
    let allowed = HashSet::from([0, 1]);
    let denied = valid_item(
        ModelItem {
            text: "Budget approved".to_owned(),
            kind: "decision".to_owned(),
            segment_index: 0,
            evidence: "approve the proposed budget".to_owned(),
            explicit_owner: None,
            explicit_deadline: None,
        },
        &segments,
        &allowed,
    )
    .expect("grounded evidence");
    let conditional = valid_item(
        ModelItem {
            text: "Ship next week".to_owned(),
            kind: "action".to_owned(),
            segment_index: 1,
            evidence: "we will ship next week".to_owned(),
            explicit_owner: None,
            explicit_deadline: None,
        },
        &segments,
        &allowed,
    )
    .expect("grounded evidence");
    assert_eq!(denied.text, segments[0].text);
    assert_eq!(conditional.text, segments[1].text);
}
