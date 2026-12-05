//! Linux-only loopback delivery for WebKitGTK/GStreamer media.
//!
//! The listener has exactly one opaque path and one prevalidated file. It never accepts renderer
//! paths, binds only localhost, and streams bounded ranges without buffering a recording in RAM.

use std::{
    fs::File,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_CONNECTIONS: usize = 4;
const HEADER_LIMIT: usize = 16 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const BUFFER_SIZE: usize = 16 * 1024;

pub(crate) struct PlaybackServer {
    stop: Arc<AtomicBool>,
    address: SocketAddr,
}

impl PlaybackServer {
    pub(crate) fn start(path: PathBuf) -> io::Result<(Self, String)> {
        // Open once before binding so the selected item is known-good before any URL exists.
        let file = Arc::new(File::open(path)?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "playback source is not a regular file",
            ));
        }
        let length = file.metadata()?.len();
        let mut token = [0_u8; 16];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        let token = token
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let workers = Arc::new(AtomicUsize::new(0));
        let server_stop = stop.clone();
        let server_workers = workers.clone();
        let expected = format!("/{token}");
        thread::Builder::new()
            .name("meeting-playback".into())
            .spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((_stream, _)) if server_stop.load(Ordering::Acquire) => break,
                        Ok((stream, _)) => {
                            if server_workers.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                                server_workers.fetch_sub(1, Ordering::AcqRel);
                                drop(stream);
                                continue;
                            }

                            let file = file.clone();
                            let expected = expected.clone();
                            let stop = server_stop.clone();
                            let workers = server_workers.clone();
                            if thread::Builder::new()
                                .name("meeting-playback-http".into())
                                .spawn(move || {
                                    let _ = respond(stream, file, length, &expected, &stop);
                                    workers.fetch_sub(1, Ordering::AcqRel);
                                })
                                .is_err()
                            {
                                server_workers.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok((
            Self { stop, address },
            format!("http://127.0.0.1:{}/{}", address.port(), token),
        ))
    }

    pub(crate) fn revoke(&self) {
        self.stop.store(true, Ordering::Release);
        // Waking the blocking accept lets revocation release the listener immediately without
        // periodic polling. The accepted wake connection is discarded before any work begins.
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_millis(100));
    }
}

impl Drop for PlaybackServer {
    fn drop(&mut self) {
        self.revoke();
    }
}

fn respond(
    mut stream: TcpStream,
    file: Arc<File>,
    length: u64,
    expected: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let request = read_request(&mut stream)?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }

    if !matches!(request.method.as_str(), "GET" | "HEAD") || request.target != expected {
        return write_status(&mut stream, 404, 0, None);
    }

    let (start, bytes, partial) = match request.range.as_deref() {
        Some(value) => match single_range(value, length) {
            Some(range) => (range.start, range.length, true),
            None => return write_status(&mut stream, 416, 0, Some(length)),
        },
        None => (0, length, false),
    };
    let end = start + bytes.saturating_sub(1);
    write_success(&mut stream, length, start, end, bytes, partial)?;
    if request.method == "HEAD" || bytes == 0 {
        return Ok(());
    }

    let mut left = bytes;
    let mut offset = start;
    let mut buffer = [0_u8; BUFFER_SIZE];
    while left > 0 && !stop.load(Ordering::Acquire) {
        let take = usize::try_from(left.min(buffer.len() as u64)).unwrap();
        let read = file.read_at(&mut buffer[..take], offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "selected playback file changed while streaming",
            ));
        }
        stream.write_all(&buffer[..read])?;
        left -= read as u64;
        offset += read as u64;
    }
    Ok(())
}

struct Request {
    method: String,
    target: String,
    range: Option<String>,
}

fn read_request(stream: &mut TcpStream) -> io::Result<Request> {
    let deadline = Instant::now() + HEADER_TIMEOUT;
    let mut request = [0_u8; HEADER_LIMIT];
    let mut used = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP request header timed out",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        let read = stream.read(&mut request[used..])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete HTTP request",
            ));
        }
        used += read;

        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut parsed = httparse::Request::new(&mut headers);
        match parsed.parse(&request[..used]) {
            Ok(httparse::Status::Complete(_)) => {
                let method = parsed
                    .method
                    .ok_or_else(|| invalid_request("missing HTTP method"))?;
                let target = parsed
                    .path
                    .ok_or_else(|| invalid_request("missing HTTP target"))?;
                let range = parsed.headers.iter().find_map(|header| {
                    header
                        .name
                        .eq_ignore_ascii_case("range")
                        .then(|| std::str::from_utf8(header.value).ok().map(str::to_owned))
                        .flatten()
                });
                return Ok(Request {
                    method: method.to_owned(),
                    target: target.to_owned(),
                    range,
                });
            }
            Ok(httparse::Status::Partial) if used == request.len() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP request headers exceed limit",
                ));
            }
            Ok(httparse::Status::Partial) => {}
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        }
    }
}

fn invalid_request(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn single_range(value: &str, length: u64) -> Option<http_range::HttpRange> {
    let mut ranges = http_range::HttpRange::parse(value, length).ok()?;
    (ranges.len() == 1).then(|| ranges.remove(0))
}

fn write_success(
    stream: &mut TcpStream,
    total: u64,
    start: u64,
    end: u64,
    length: u64,
    partial: bool,
) -> io::Result<()> {
    let status = if partial {
        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\n")
    } else {
        "HTTP/1.1 200 OK\r\n".to_owned()
    };
    stream.write_all(
        format!(
            "{status}Content-Type: audio/wav\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
}
fn write_status(
    stream: &mut TcpStream,
    status: u16,
    length: u64,
    total: Option<u64>,
) -> io::Result<()> {
    let reason = if status == 416 {
        "Range Not Satisfiable"
    } else {
        "Not Found"
    };
    let range = total
        .map(|n| format!("Content-Range: bytes */{n}\r\n"))
        .unwrap_or_default();
    stream.write_all(
        format!(
            "HTTP/1.1 {status} {reason}\r\n{range}Accept-Ranges: bytes\r\nCache-Control: no-store\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
}
