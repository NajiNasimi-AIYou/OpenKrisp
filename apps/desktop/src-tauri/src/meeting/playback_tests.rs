//! Contract coverage for the bounded local playback transport.
//!
//! These tests intentionally talk HTTP over a loopback socket.  That keeps the contract relevant
//! to WebKit/GStreamer while avoiding a browser, a media decoder, or a real recording fixture.

use super::playback::PlaybackServer;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    net::TcpStream,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

#[test]
fn loopback_playback_serves_only_its_file_with_head_and_bounded_ranges() {
    let temporary = tempfile::tempdir().expect("temporary playback directory");
    let playback = temporary.path().join("playback.wav");
    let payload = b"synthetic-wav-payload";
    write_wav(&playback, payload).expect("synthetic WAV");
    let expected = fs::read(&playback).expect("synthetic WAV bytes");

    let (server, url) = PlaybackServer::start(playback).expect("start playback server");

    let response = request(&url, "GET", None).expect("ordinary GET");
    assert_status(&response, "HTTP/1.1 200 OK");
    assert_header(&response, "content-type", "audio/wav");
    assert_header(&response, "accept-ranges", "bytes");
    assert_eq!(body(&response), expected.as_slice());

    let response = request(&url, "HEAD", None).expect("HEAD");
    assert_status(&response, "HTTP/1.1 200 OK");
    assert_header(&response, "content-length", &expected.len().to_string());
    assert!(body(&response).is_empty(), "HEAD must not send a body");

    let response = request(&url, "GET", Some("bytes=8-15")).expect("exact range");
    assert_status(&response, "HTTP/1.1 206 Partial Content");
    assert_header(
        &response,
        "content-range",
        &format!("bytes 8-15/{}", expected.len()),
    );
    assert_eq!(body(&response), &expected[8..16]);

    let response = request_with_range_header(&url, "GET", "range", "bytes=4-7")
        .expect("lowercase range header");
    assert_status(&response, "HTTP/1.1 206 Partial Content");
    assert_header(
        &response,
        "content-range",
        &format!("bytes 4-7/{}", expected.len()),
    );
    assert_eq!(body(&response), &expected[4..8]);

    let response = request(&url, "GET", Some("bytes=-5")).expect("suffix range");
    assert_status(&response, "HTTP/1.1 206 Partial Content");
    assert_header(
        &response,
        "content-range",
        &format!(
            "bytes {}-{}/{}",
            expected.len() - 5,
            expected.len() - 1,
            expected.len()
        ),
    );
    assert_eq!(body(&response), &expected[expected.len() - 5..]);

    let response = request(&url, "GET", Some("bytes=9999-10000")).expect("unsatisfiable range");
    assert_status(&response, "HTTP/1.1 416 Range Not Satisfiable");
    assert_header(
        &response,
        "content-range",
        &format!("bytes */{}", expected.len()),
    );
    assert!(body(&response).is_empty());

    let response = request_target(&url, "GET", "/not-the-token", None).expect("wrong path request");
    assert_status(&response, "HTTP/1.1 404 Not Found");
    let response = request_target(&url, "GET", &format!("{}?extra", path_from_url(&url)), None)
        .expect("token with query request");
    assert_status(&response, "HTTP/1.1 404 Not Found");

    // Selecting playback pins this exact file.  A later atomic replacement at the same pathname
    // cannot make the renderer receive a different recording.
    let replacement = temporary.path().join("replacement.wav");
    write_wav(&replacement, b"replacement-must-not-leak").expect("replacement WAV");
    fs::rename(&replacement, temporary.path().join("playback.wav"))
        .expect("replace selected WAV pathname");
    let response = request(&url, "GET", None).expect("GET after selected pathname is replaced");
    assert_status(&response, "HTTP/1.1 200 OK");
    assert_eq!(body(&response), expected.as_slice());

    drop(server);
    assert_listener_stops(&url);
}

#[test]
fn replacing_playback_revokes_the_old_listener_and_distant_ranges_stay_sparse() {
    let temporary = tempfile::tempdir().expect("temporary playback directory");
    let old_playback = temporary.path().join("old.wav");
    write_wav(&old_playback, b"old").expect("old synthetic WAV");
    let (old_server, old_url) = PlaybackServer::start(old_playback).expect("old server");

    let sparse_playback = temporary.path().join("sparse.wav");
    let distant_offset = 3_u64 * 1024 * 1024 * 1024;
    write_sparse_wav(&sparse_playback, distant_offset, b"seek").expect("sparse synthetic WAV");
    let expected_len = fs::metadata(&sparse_playback)
        .expect("sparse metadata")
        .len();
    let (new_server, new_url) = PlaybackServer::start(sparse_playback).expect("replacement server");

    // The service owns replacement; this is the transport's revocation contract used by it.
    old_server.revoke();
    assert_listener_stops(&old_url);

    let response = request(
        &new_url,
        "GET",
        Some(&format!("bytes={distant_offset}-{}", distant_offset + 3)),
    )
    .expect("distant sparse range");
    assert_status(&response, "HTTP/1.1 206 Partial Content");
    assert_header(
        &response,
        "content-range",
        &format!(
            "bytes {distant_offset}-{}/{}",
            distant_offset + 3,
            expected_len
        ),
    );
    assert_eq!(body(&response), b"seek");

    drop(new_server);
    assert_listener_stops(&new_url);
}

fn write_wav(path: &Path, payload: &[u8]) -> io::Result<()> {
    let data_len = u32::try_from(payload.len()).map_err(io::Error::other)?;
    let riff_len = 36_u32.checked_add(data_len).expect("small synthetic WAV");
    let mut file = File::create(path)?;
    file.write_all(b"RIFF")?;
    file.write_all(&riff_len.to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16_u32.to_le_bytes())?;
    file.write_all(&1_u16.to_le_bytes())?;
    file.write_all(&1_u16.to_le_bytes())?;
    file.write_all(&48_000_u32.to_le_bytes())?;
    file.write_all(&96_000_u32.to_le_bytes())?;
    file.write_all(&2_u16.to_le_bytes())?;
    file.write_all(&16_u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    file.write_all(payload)
}

fn write_sparse_wav(path: &Path, offset: u64, marker: &[u8]) -> io::Result<()> {
    write_wav(path, b"")?;
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.set_len(offset + u64::try_from(marker.len()).map_err(io::Error::other)?)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(marker)
}

fn request(url: &str, method: &str, range: Option<&str>) -> io::Result<Vec<u8>> {
    request_target(url, method, path_from_url(url), range)
}

fn request_with_range_header(
    url: &str,
    method: &str,
    name: &str,
    value: &str,
) -> io::Result<Vec<u8>> {
    request_target_with_headers(
        url,
        method,
        path_from_url(url),
        &format!("{name}: {value}\r\n"),
    )
}

fn request_target(
    url: &str,
    method: &str,
    target: &str,
    range: Option<&str>,
) -> io::Result<Vec<u8>> {
    let range = range
        .map(|value| format!("Range: {value}\r\n"))
        .unwrap_or_default();
    request_target_with_headers(url, method, target, &range)
}

fn request_target_with_headers(
    url: &str,
    method: &str,
    target: &str,
    extra_headers: &str,
) -> io::Result<Vec<u8>> {
    let (address, _) = address_and_path(url);
    let mut stream = connect_with_retry(address)?;
    stream.write_all(
        format!(
            "{method} {target} HTTP/1.1\r\nHost: {address}\r\n{extra_headers}Connection: close\r\n\r\n"
        )
        .as_bytes(),
    )?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    Ok(response)
}

fn connect_with_retry(address: &str) -> io::Result<TcpStream> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match TcpStream::connect(address) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

fn assert_listener_stops(url: &str) {
    let (address, _) = address_and_path(url);
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    while Instant::now() < deadline {
        if TcpStream::connect(address).is_err() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("playback listener remained reachable after revocation: {address}");
}

fn address_and_path(url: &str) -> (&str, &str) {
    url.strip_prefix("http://")
        .expect("loopback HTTP URL")
        .split_once('/')
        .expect("loopback HTTP URL path")
}

fn path_from_url(url: &str) -> &str {
    let (_, path) = address_and_path(url);
    // `url` owns the path, so returning this borrowed slice is valid for the caller.
    &url[url.len() - path.len() - 1..]
}

fn assert_status(response: &[u8], expected: &str) {
    let status = response
        .split(|byte| *byte == b'\n')
        .next()
        .expect("status line");
    assert_eq!(
        status.strip_suffix(b"\r").unwrap_or(status),
        expected.as_bytes()
    );
}

fn assert_header(response: &[u8], name: &str, expected: &str) {
    let headers = std::str::from_utf8(headers(response)).expect("HTTP headers are UTF-8");
    let actual = headers
        .lines()
        .skip(1)
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
        .unwrap_or_else(|| panic!("missing {name} header in {headers:?}"));
    assert_eq!(actual, expected, "{name} header");
}

fn headers(response: &[u8]) -> &[u8] {
    let end = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("HTTP header terminator");
    &response[..end]
}

fn body(response: &[u8]) -> &[u8] {
    let end = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("HTTP header terminator");
    &response[end + 4..]
}
