//! Verified streaming file downloads into a capability-granted directory.
//!
//! `fetch` caps bodies at 8 MiB of RAM; a plugin bundle is hundreds of
//! megabytes. This streams the body straight to a sibling temp file in 64 KiB
//! chunks — constant memory however large the file — hashing on the fly, and
//! atomically renames onto `dest` only after the SHA-256 matches. Anything else
//! (hash mismatch, size overrun, network error, cancellation) removes the temp
//! file, so unverified bytes never appear at `dest`.

use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sha2::Digest as _;

use crate::capability::{Access, Capabilities};
use crate::http;

/// Refused outright, however small the body: no grant may exceed it.
pub const HARD_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

const MAX_REDIRECTS: usize = 10;
const CHUNK_BYTES: usize = 65536;
const SYNC_CHANNEL_BOUND: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// One HTTPS host a download may come from, granted by the host.
#[derive(Debug)]
pub struct DownloadGrant {
    /// Lowercase remote hostname, port 443 only.
    pub host: String,
    /// Cap for bodies from this host, at most [`HARD_MAX_DOWNLOAD_BYTES`].
    pub max_bytes: u64,
}

impl DownloadGrant {
    pub fn new(host: impl Into<String>, max_bytes: u64) -> Self {
        Self {
            host: host.into(),
            max_bytes,
        }
    }
}

/// A verified download: `dest` is relative to the write root, `sha256` is
/// mandatory, and the body may never exceed the smallest applicable cap.
#[derive(Debug)]
pub struct DownloadRequest {
    pub url: String,
    pub dest: PathBuf,
    pub sha256: [u8; 32],
    pub max_bytes: Option<u64>,
}

/// What landed, once the hash matched and the rename committed.
#[derive(Debug)]
pub struct DownloadOutcome {
    pub bytes: u64,
    pub sha256: String,
    pub final_url: String,
}

#[derive(Debug)]
pub enum DownloadError {
    Refused(String),
    TooLarge(u64),
    HashMismatch,
    Cancelled,
    Timeout(&'static str),
    Http(u16),
    Network(String),
    Io(std::io::Error),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadError::Refused(reason) => write!(f, "download refused: {reason}"),
            DownloadError::TooLarge(limit) => {
                write!(f, "download body exceeded the {limit} byte limit")
            }
            DownloadError::HashMismatch => f.write_str("download body does not match its SHA-256"),
            DownloadError::Cancelled => f.write_str("download cancelled"),
            DownloadError::Timeout(reason) => write!(f, "download timed out: {reason}"),
            DownloadError::Http(status) => write!(f, "download failed with HTTP {status}"),
            DownloadError::Network(reason) => write!(f, "download failed: {reason}"),
            DownloadError::Io(error) => write!(f, "download failed: {error}"),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Streams `request.url` into `request.dest` inside the first write root.
///
/// Every redirect hop re-authorizes against `grants`, so a hop cannot leave
/// the granted hosts. The temp file is removed on every error, and `dest`
/// appears only via the final atomic rename.
pub fn stream_to_file(
    capabilities: &Capabilities,
    grants: &[DownloadGrant],
    request: DownloadRequest,
    cancel: &AtomicBool,
) -> Result<DownloadOutcome, DownloadError> {
    run(capabilities, grants, request, cancel, Transport::live())
}

struct Transport {
    injected: Option<reqwest::blocking::Client>,
    #[cfg(test)]
    allow_local: bool,
}

impl Transport {
    fn live() -> Self {
        Self {
            injected: None,
            #[cfg(test)]
            allow_local: false,
        }
    }

    #[cfg(test)]
    fn test(client: reqwest::blocking::Client) -> Self {
        Self {
            injected: Some(client),
            allow_local: true,
        }
    }

    #[cfg(test)]
    fn allow_local(&self) -> bool {
        self.allow_local
    }

    #[cfg(not(test))]
    fn allow_local(&self) -> bool {
        false
    }
}

fn run(
    capabilities: &Capabilities,
    grants: &[DownloadGrant],
    request: DownloadRequest,
    cancel: &AtomicBool,
    transport: Transport,
) -> Result<DownloadOutcome, DownloadError> {
    let mut url = reqwest::Url::parse(&request.url)
        .map_err(|error| DownloadError::Refused(format!("invalid download URL: {error}")))?;
    if request
        .max_bytes
        .is_some_and(|n| n > HARD_MAX_DOWNLOAD_BYTES)
    {
        return Err(DownloadError::Refused(format!(
            "download request exceeds the {HARD_MAX_DOWNLOAD_BYTES} byte hard cap"
        )));
    }
    let mut limit = authorize(&url, grants, transport.allow_local())?
        .min(request.max_bytes.unwrap_or(u64::MAX));
    let (parent, name) = check_dest(&request.dest)?;
    if cancel.load(Ordering::Acquire) {
        return Err(DownloadError::Cancelled);
    }
    let dir = capabilities
        .open(Path::new("."), Access::Write)
        .map(|grant| grant.into_parts().0)
        .map_err(|error| DownloadError::Refused(error.to_string()))?;
    if !parent.as_os_str().is_empty() {
        dir.create_dir_all(&parent).map_err(DownloadError::Io)?;
    }
    let mut temp: Option<PathBuf> = None;
    let outcome = pump(
        &dir, &parent, &mut temp, cancel, &transport, grants, &mut url, &mut limit,
    );
    if outcome.is_err() {
        if let Some(temp) = &temp {
            let _ = dir.remove_file(temp);
        }
    }
    let (bytes, digest) = outcome?;
    let temp = temp.expect("pump success implies a temp file");
    if !digests_equal(&digest, &request.sha256) {
        let _ = dir.remove_file(&temp);
        return Err(DownloadError::HashMismatch);
    }
    dir.rename(&temp, &dir, &parent.join(name))
        .map_err(|error| {
            let _ = dir.remove_file(&temp);
            DownloadError::Io(error)
        })?;
    Ok(DownloadOutcome {
        bytes,
        sha256: hex(&digest),
        final_url: url.to_string(),
    })
}

fn pump(
    dir: &cap_std::fs::Dir,
    parent: &Path,
    temp: &mut Option<PathBuf>,
    cancel: &AtomicBool,
    transport: &Transport,
    grants: &[DownloadGrant],
    url: &mut reqwest::Url,
    limit: &mut u64,
) -> Result<(u64, [u8; 32]), DownloadError> {
    let response = follow_redirects(transport, grants, url, cancel, limit)?;
    if !response.status().is_success() {
        return Err(DownloadError::Http(response.status().as_u16()));
    }
    if response.content_length().is_some_and(|n| n > *limit) {
        return Err(DownloadError::TooLarge(*limit));
    }
    let started = Instant::now();
    let mut last_chunk = Instant::now();
    let chunks = spawn_reader(response);
    let mut file = open_temp_exclusive(dir, parent, temp)?;
    let mut hasher = sha2::Sha256::new();
    let mut written: u64 = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        if started.elapsed() > TOTAL_TIMEOUT {
            return Err(DownloadError::Timeout("total download deadline exceeded"));
        }
        if last_chunk.elapsed() > STALL_TIMEOUT {
            return Err(DownloadError::Timeout("response stalled"));
        }
        match chunks.recv_timeout(POLL_INTERVAL) {
            Ok(Ok(chunk)) => {
                last_chunk = Instant::now();
                written += chunk.len() as u64;
                if written > *limit {
                    return Err(DownloadError::TooLarge(*limit));
                }
                hasher.update(&chunk);
                file.write_all(&chunk).map_err(DownloadError::Io)?;
            }
            // The reader ends the stream by dropping the sender; a truncated
            // body then fails the hash check below rather than here.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok((written, hasher.finalize().into()));
            }
            Ok(Err(reason)) => return Err(DownloadError::Network(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
}

/// Opens the sibling temp file with `O_EXCL`, retrying under the next sequence
/// number when the name is already taken. `temp` stays `None` until the
/// create succeeds, so error cleanup never removes a path this run did not
/// create.
fn open_temp_exclusive(
    dir: &cap_std::fs::Dir,
    parent: &Path,
    temp: &mut Option<PathBuf>,
) -> Result<cap_std::fs::File, DownloadError> {
    let mut candidate = parent.join(temp_name());
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    loop {
        match dir.open_with(candidate.as_path(), &options) {
            Ok(file) => {
                *temp = Some(candidate);
                return Ok(file);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                candidate.set_file_name(temp_name());
            }
            Err(error) => return Err(DownloadError::Io(error)),
        }
    }
}

fn follow_redirects(
    transport: &Transport,
    grants: &[DownloadGrant],
    url: &mut reqwest::Url,
    cancel: &AtomicBool,
    limit: &mut u64,
) -> Result<reqwest::blocking::Response, DownloadError> {
    for _ in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        let client = client_for(transport)?;
        // No `RequestBuilder::timeout` here: on blocking requests it stores a
        // `TotalTimeout` that wraps the body in `TotalTimeoutBody` and kills
        // the stream at a fixed wall-clock deadline, however healthy. The
        // `ClientBuilder::timeout(STALL_TIMEOUT)` in `client_for` only sets
        // `ClientHandle.timeout`, which bounds `send()` until headers arrive
        // and re-arms on every blocking `read()`; `pump()` enforces the
        // `TOTAL_TIMEOUT` wall clock separately.
        let response = client
            .get(url.clone())
            .send()
            .map_err(|error| DownloadError::Network(error.to_string()))?;
        if !http::follows_location(response.status()) {
            return Ok(response);
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .ok_or_else(|| {
                DownloadError::Refused(format!("redirect from {url} has no Location header"))
            })?
            .to_str()
            .map_err(|error| {
                DownloadError::Refused(format!("redirect from {url} is invalid: {error}"))
            })?;
        let next = url.join(location).map_err(|error| {
            DownloadError::Refused(format!("redirect from {url} is invalid: {error}"))
        })?;
        // A download is a bare GET with no caller headers, so there is nothing
        // to strip on a cross-origin hop; the grant check below is the gate.
        *limit = (*limit).min(authorize(&next, grants, transport.allow_local())?);
        *url = next;
    }
    Err(DownloadError::Refused(format!(
        "download exceeded the {MAX_REDIRECTS} redirect limit"
    )))
}

/// The byte cap for `url`: the matching grant's, or a refusal. In production
/// only default-port HTTPS on a granted non-loopback hostname passes; tests
/// serve loopback HTTP and allow exactly that.
fn authorize(
    url: &reqwest::Url,
    grants: &[DownloadGrant],
    allow_local: bool,
) -> Result<u64, DownloadError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(DownloadError::Refused(
            "download URL must not carry userinfo".to_owned(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| DownloadError::Refused(format!("download URL {url} has no host")))?;
    let grant = grants
        .iter()
        .find(|grant| grant.host.eq_ignore_ascii_case(host))
        .ok_or_else(|| DownloadError::Refused(format!("download host {host} is not granted")))?;
    if grant.max_bytes > HARD_MAX_DOWNLOAD_BYTES {
        return Err(DownloadError::Refused(format!(
            "download grant for {host} exceeds the {HARD_MAX_DOWNLOAD_BYTES} byte hard cap"
        )));
    }
    if allow_local {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::Refused(format!(
                "download URL {url} must be HTTP or HTTPS"
            )));
        }
        return Ok(grant.max_bytes);
    }
    if url.scheme() != "https" {
        return Err(DownloadError::Refused(format!(
            "download URL {url} must be HTTPS"
        )));
    }
    if url.port_or_known_default() != Some(443) {
        return Err(DownloadError::Refused(format!(
            "download URL {url} must be port 443"
        )));
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return Err(DownloadError::Refused(format!(
            "download URL {url} names an IP literal"
        )));
    }
    if http::is_loopback_host(host) {
        return Err(DownloadError::Refused(format!(
            "download URL {url} names this computer"
        )));
    }
    Ok(grant.max_bytes)
}

/// Splits `dest` into its parent and file name, refusing anything that is not
/// a plain relative path. Symlink escapes are refused below this, by the
/// `cap-std` handle every file operation goes through.
fn check_dest(dest: &Path) -> Result<(PathBuf, PathBuf), DownloadError> {
    if dest.as_os_str().is_empty() {
        return Err(DownloadError::Refused(
            "download destination is empty".to_owned(),
        ));
    }
    let mut relative = PathBuf::new();
    for component in dest.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => {
                return Err(DownloadError::Refused(format!(
                    "download destination `{}` escapes the write root",
                    dest.display()
                )));
            }
        }
    }
    let name = relative
        .file_name()
        .map(PathBuf::from)
        .ok_or_else(|| DownloadError::Refused("download destination is empty".to_owned()))?;
    let parent = relative.parent().map(Path::to_path_buf).unwrap_or_default();
    Ok((parent, name))
}

/// `ClientBuilder::timeout(STALL_TIMEOUT)` bounds the header wait and each
/// blocking `read()` without imposing a total deadline (unlike
/// `RequestBuilder::timeout`, which would wrap the body in `TotalTimeoutBody`
/// and abort healthy streams at the deadline); `pump()` owns `TOTAL_TIMEOUT`.
fn client_for(transport: &Transport) -> Result<reqwest::blocking::Client, DownloadError> {
    if let Some(client) = &transport.injected {
        return Ok(client.clone());
    }
    http::client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(STALL_TIMEOUT)
        .build()
        .map_err(|error| DownloadError::Network(error.to_string()))
}

/// Reads the body on its own thread in 64 KiB pieces so the pump can bound a
/// stalled server with `recv_timeout` and notice cancellation between chunks.
/// The channel holds at most [`SYNC_CHANNEL_BOUND`] chunks (512 KiB), so a
/// fast network with slow disk I/O cannot buffer unbounded RAM.
fn spawn_reader(response: reqwest::blocking::Response) -> mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, rx) = mpsc::sync_channel(SYNC_CHANNEL_BOUND);
    thread::spawn(move || {
        let mut response = response;
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            match response.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error.to_string()));
                    break;
                }
            }
        }
    });
    rx
}

fn temp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        ".kg-dl-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn digests_equal(actual: &[u8], expected: &[u8; 32]) -> bool {
    actual.len() == expected.len() && {
        let mut diff = 0u8;
        for i in 0..expected.len() {
            diff |= actual[i] ^ expected[i];
        }
        diff == 0
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    struct TempDir(PathBuf);

    impl TempDir {
        fn rooted(&self) -> Capabilities {
            Capabilities::new().write_roots([self.0.clone()])
        }

        fn is_clean(&self) -> bool {
            std::fs::read_dir(&self.0)
                .expect("test dir")
                .next()
                .is_none()
        }
    }

    impl Default for TempDir {
        fn default() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "gpui-shell-download-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("test dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn digest_of(bytes: &[u8]) -> [u8; 32] {
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        hasher.finalize().into()
    }

    fn test_client() -> reqwest::blocking::Client {
        crate::http::client_builder()
            .no_proxy()
            .build()
            .expect("test client")
    }

    fn download(
        dir: &TempDir,
        grants: &[DownloadGrant],
        url: &str,
        dest: &str,
        body_digest: [u8; 32],
        max_bytes: Option<u64>,
        cancel: &AtomicBool,
    ) -> Result<DownloadOutcome, DownloadError> {
        run(
            &dir.rooted(),
            grants,
            DownloadRequest {
                url: url.to_owned(),
                dest: PathBuf::from(dest),
                sha256: body_digest,
                max_bytes,
            },
            cancel,
            Transport::test(test_client()),
        )
    }

    fn serve(body: &[u8]) -> (String, thread::JoinHandle<()>) {
        let (address, server) = serve_on(body, "200 OK");
        (format!("http://{address}/file"), server)
    }

    fn serve_on(body: &[u8], status: &str) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let body = body.to_vec();
        let status = status.to_owned();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).expect("header");
            stream.write_all(&body).expect("body");
        });
        (address, server)
    }

    fn serve_redirect(target: &str) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let target = target.to_owned();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .expect("redirect");
        });
        (address, server)
    }

    /// Streams `body` with no `Content-Length` header (`Connection: close`
    /// delimits it), so only the streaming byte-count guard can stop an
    /// over-limit body. Write errors are ignored: the client stops reading
    /// once the limit trips.
    fn serve_without_length(body: &[u8]) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let body = body.to_vec();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&body);
        });
        (format!("http://{address}/file"), server)
    }

    /// The strict production path: no test transport, so loopback and plain
    /// HTTP never reach the network — they are refused up front.
    fn download_strict(
        grants: &[DownloadGrant],
        url: &str,
        cancel: &AtomicBool,
    ) -> Result<DownloadOutcome, DownloadError> {
        stream_to_file(
            &Capabilities::new(),
            grants,
            DownloadRequest {
                url: url.to_owned(),
                dest: PathBuf::from("file.bin"),
                sha256: [0u8; 32],
                max_bytes: None,
            },
            cancel,
        )
    }

    #[test]
    fn refuses_non_https_initial_urls() {
        let cancel = AtomicBool::new(false);
        let grants = vec![
            DownloadGrant::new("cdn.example.test", 1024),
            DownloadGrant::new("localhost", 1024),
            DownloadGrant::new("127.0.0.1", 1024),
        ];
        for url in [
            "http://cdn.example.test/file",
            "https://user:pass@cdn.example.test/file",
            "https://127.0.0.1/file",
            "https://localhost/file",
            "https://cdn.example.test:8443/file",
            "https://other.example.test/file",
        ] {
            let error =
                download_strict(&grants, url, &cancel).expect_err("ungranted download {url}");
            assert!(matches!(error, DownloadError::Refused(_)), "{url}: {error}");
        }
    }

    #[test]
    fn grant_matching_ignores_host_case() {
        let url = reqwest::Url::parse("http://LOCALHOST/file").expect("URL");
        let grants = vec![DownloadGrant::new("localhost", 1024)];
        assert_eq!(authorize(&url, &grants, true).expect("grant"), 1024);
    }

    #[test]
    fn rejects_bad_destinations() {
        for dest in ["", "..", "../x", "/abs", "a/../../b", "."] {
            assert!(
                check_dest(Path::new(dest)).is_err(),
                "destination `{dest}` was accepted"
            );
        }
        // Interior `.` is stripped by `components`, so this is just `a/b`.
        let (parent, name) = check_dest(Path::new("a/./b")).expect("dotted dest");
        assert_eq!((parent, name), (PathBuf::from("a"), PathBuf::from("b")));
        let (parent, name) = check_dest(Path::new("sub/dir/file.bin")).expect("nested dest");
        assert_eq!(
            (parent, name),
            (PathBuf::from("sub/dir"), PathBuf::from("file.bin"))
        );
        let (parent, name) = check_dest(Path::new("file.bin")).expect("bare dest");
        assert_eq!((parent, name), (PathBuf::new(), PathBuf::from("file.bin")));
    }

    #[test]
    fn streams_a_large_body_with_constant_memory_and_exact_digest() {
        let dir = TempDir::default();
        let body: Vec<u8> = (0..20 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let (url, server) = serve(&body);
        let grants = vec![DownloadGrant::new("127.0.0.1", 64 * 1024 * 1024)];
        let outcome = download(
            &dir,
            &grants,
            &url,
            "nested/big.bin",
            digest_of(&body),
            None,
            &AtomicBool::new(false),
        )
        .expect("large download");
        server.join().expect("server");
        assert_eq!(outcome.bytes, body.len() as u64);
        assert_eq!(outcome.sha256, hex(&digest_of(&body)));
        assert_eq!(outcome.final_url, url);
        assert_eq!(
            std::fs::read(dir.0.join("nested/big.bin")).expect("file"),
            body
        );
    }

    #[test]
    fn rejects_a_sha_mismatch_and_leaves_no_file() {
        let dir = TempDir::default();
        let (url, server) = serve(b"payload");
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024)];
        let error = download(
            &dir,
            &grants,
            &url,
            "file.bin",
            [7u8; 32],
            None,
            &AtomicBool::new(false),
        )
        .expect_err("mismatched digest");
        server.join().expect("server");
        assert!(matches!(error, DownloadError::HashMismatch), "{error:?}");
        assert!(dir.is_clean(), "unverified bytes left behind");
    }

    #[test]
    fn aborts_when_the_stream_exceeds_max_bytes() {
        let dir = TempDir::default();
        let body = vec![9u8; 64 * 1024];
        let (url, server) = serve(&body);
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024 * 1024)];
        let error = download(
            &dir,
            &grants,
            &url,
            "file.bin",
            digest_of(&body),
            Some(1024),
            &AtomicBool::new(false),
        )
        .expect_err("over-limit download");
        server.join().expect("server");
        assert!(matches!(error, DownloadError::TooLarge(1024)), "{error:?}");
        assert!(dir.is_clean(), "over-limit bytes left behind");
    }

    #[test]
    fn aborts_when_the_stream_exceeds_max_bytes_without_content_length() {
        let dir = TempDir::default();
        let body = vec![9u8; 64 * 1024];
        let (url, server) = serve_without_length(&body);
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024 * 1024)];
        let error = download(
            &dir,
            &grants,
            &url,
            "file.bin",
            digest_of(&body),
            Some(1024),
            &AtomicBool::new(false),
        )
        .expect_err("over-limit download");
        server.join().expect("server");
        assert!(matches!(error, DownloadError::TooLarge(1024)), "{error:?}");
        assert!(dir.is_clean(), "over-limit bytes left behind");
    }

    #[test]
    fn refuses_too_many_redirects() {
        let dir = TempDir::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let url = format!("http://localhost:{}/loop", address.port());
        let target = url.clone();
        let server = thread::spawn(move || {
            for _ in 0..=MAX_REDIRECTS {
                let (mut stream, _) = listener.accept().expect("connection");
                let mut head = [0; 4096];
                let _ = stream.read(&mut head);
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .expect("redirect");
            }
        });
        let grants = vec![DownloadGrant::new("localhost", 1024)];
        let error = download(
            &dir,
            &grants,
            &url,
            "file.bin",
            [0u8; 32],
            None,
            &AtomicBool::new(false),
        )
        .expect_err("redirect loop");
        server.join().expect("server");
        assert!(matches!(error, DownloadError::Refused(_)), "{error:?}");
        assert!(dir.is_clean(), "redirect bytes left behind");
    }

    #[test]
    fn rejects_a_non_2xx_status_and_leaves_no_file() {
        let dir = TempDir::default();
        let (address, server) = serve_on(b"missing", "404 Not Found");
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024)];
        let error = download(
            &dir,
            &grants,
            &format!("http://{address}/gone"),
            "file.bin",
            digest_of(b"missing"),
            None,
            &AtomicBool::new(false),
        )
        .expect_err("404 download");
        server.join().expect("server");
        assert!(matches!(error, DownloadError::Http(404)), "{error:?}");
        assert!(dir.is_clean(), "error bytes left behind");
    }

    #[test]
    fn follows_a_redirect_across_granted_hosts() {
        let dir = TempDir::default();
        let body = b"redirected".to_vec();
        let (target_address, target_server) = serve_on(&body, "200 OK");
        let target = format!("http://127.0.0.1:{}/file", target_address.port());
        let (hop_address, hop_server) = serve_redirect(&target);
        let url = format!("http://localhost:{}/hop", hop_address.port());
        let grants = vec![
            DownloadGrant::new("localhost", 1024),
            DownloadGrant::new("127.0.0.1", 1024),
        ];
        let outcome = download(
            &dir,
            &grants,
            &url,
            "file.bin",
            digest_of(&body),
            None,
            &AtomicBool::new(false),
        )
        .expect("granted redirect");
        hop_server.join().expect("hop server");
        target_server.join().expect("target server");
        assert_eq!(outcome.final_url, target);
        assert_eq!(std::fs::read(dir.0.join("file.bin")).expect("file"), body);
    }

    #[test]
    fn rejects_a_redirect_to_an_ungranted_host() {
        let dir = TempDir::default();
        let (target_address, target_server) = serve_on(b"denied", "200 OK");
        let target = format!("http://127.0.0.1:{}/file", target_address.port());
        let (hop_address, hop_server) = serve_redirect(&target);
        let url = format!("http://localhost:{}/hop", hop_address.port());
        let grants = vec![DownloadGrant::new("localhost", 1024)];
        let error = download(
            &dir,
            &grants,
            &url,
            "hop.bin",
            [0u8; 32],
            None,
            &AtomicBool::new(false),
        )
        .expect_err("ungranted redirect");
        hop_server.join().expect("hop server");
        // The target never sees a request, so unblock its listener to join it.
        // Half-close the write side: the FIN lets the server's `read` return,
        // while our still-open read side absorbs its response write (dropping
        // immediately would RST the socket and fail the write with BrokenPipe).
        let unblock = std::net::TcpStream::connect(target_address).expect("unblock");
        unblock
            .shutdown(std::net::Shutdown::Write)
            .expect("half-close");
        target_server.join().expect("target server");
        assert!(matches!(error, DownloadError::Refused(_)), "{error:?}");
        assert!(dir.is_clean(), "redirect bytes left behind");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_escape_in_dest() {
        // No server: `create_dir_all` refuses the symlinked parent before any
        // request is made, so nothing is ever contacted.
        let dir = TempDir::default();
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, dir.0.join("link")).expect("link");
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024)];
        let error = download(
            &dir,
            &grants,
            "http://127.0.0.1:9/file",
            "link/planted.bin",
            digest_of(b"escape"),
            None,
            &AtomicBool::new(false),
        )
        .expect_err("symlink escape");
        assert!(
            matches!(error, DownloadError::Io(_)),
            "escaped the write root another way: {error:?}"
        );
        // Every write through `link` lands in `outside`, temp file included.
        assert!(
            std::fs::read_dir(&outside)
                .expect("outside")
                .next()
                .is_none(),
            "bytes escaped the write root"
        );
    }

    #[test]
    fn honours_a_pre_set_cancellation() {
        // Cancelled before the first request, so no server: nothing is
        // attempted and nothing is created.
        let dir = TempDir::default();
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024)];
        let error = download(
            &dir,
            &grants,
            "http://127.0.0.1:9/file",
            "file.bin",
            digest_of(b"cancelled"),
            None,
            &AtomicBool::new(true),
        )
        .expect_err("cancelled download");
        assert!(matches!(error, DownloadError::Cancelled), "{error:?}");
        assert!(dir.is_clean(), "cancelled bytes left behind");
    }

    #[test]
    fn honours_cancellation_mid_stream() {
        let dir = TempDir::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let trickle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            // Declared length stays under the grant: the pre-check passes and
            // the stream itself never ends, so only cancellation stops it.
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 67108864\r\nConnection: close\r\n\r\n",
                )
                .expect("header");
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            while stream.write_all(&[7u8; 32768]).is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let cancel = AtomicBool::new(false);
        let outcome = thread::scope(|scope| {
            let handle = scope.spawn(|| {
                download(
                    &dir,
                    &vec![DownloadGrant::new("127.0.0.1", 512 * 1024 * 1024)],
                    &format!("http://{address}/slow"),
                    "file.bin",
                    [0u8; 32],
                    None,
                    &cancel,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let started = std::fs::read_dir(&dir.0).expect("test dir").any(|entry| {
                    entry.is_ok_and(|entry| {
                        entry.file_name().to_string_lossy().starts_with(".kg-dl-")
                    })
                });
                if started {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            cancel.store(true, Ordering::SeqCst);
            handle.join().expect("download thread")
        });
        trickle.join().expect("trickle server");
        assert!(
            matches!(outcome, Err(DownloadError::Cancelled)),
            "{outcome:?}"
        );
        assert!(dir.is_clean(), "cancelled bytes left behind");
    }

    #[test]
    fn a_truncated_body_fails_the_hash_check() {
        let dir = TempDir::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\nshort",
                )
                .expect("truncated body");
        });
        let grants = vec![DownloadGrant::new("127.0.0.1", 4 * 1024 * 1024)];
        let error = download(
            &dir,
            &grants,
            &format!("http://{address}/cut"),
            "file.bin",
            digest_of(&vec![0u8; 1048576]),
            None,
            &AtomicBool::new(false),
        )
        .expect_err("truncated download");
        server.join().expect("server");
        // reqwest surfaces the early EOF as a body error rather than short
        // bytes; either way nothing verifies and nothing is left behind.
        assert!(
            matches!(
                error,
                DownloadError::Network(_) | DownloadError::HashMismatch
            ),
            "{error:?}"
        );
        assert!(dir.is_clean(), "truncated bytes left behind");
    }

    #[test]
    fn slow_but_progressing_stream_outlives_the_per_read_timeout() {
        // `ClientBuilder::timeout` bounds each `read()`, not the whole
        // request: chunks spaced 70 ms apart keep flowing under a 200 ms
        // per-read timeout even though the 280 ms total exceeds it. A
        // `RequestBuilder::timeout` would wrap the body in `TotalTimeoutBody`
        // and kill this healthy stream at the deadline.
        let dir = TempDir::default();
        let chunk = vec![7u8; 1024];
        let chunks = 5usize;
        let mut body = Vec::with_capacity(chunk.len() * chunks);
        for _ in 0..chunks {
            body.extend_from_slice(&chunk);
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut head = [0; 1024];
            let _ = stream.read(&mut head);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                chunk.len() * chunks
            );
            stream.write_all(header.as_bytes()).expect("header");
            for i in 0..chunks {
                stream.write_all(&chunk).expect("chunk");
                stream.flush().expect("flush");
                if i + 1 < chunks {
                    thread::sleep(Duration::from_millis(70));
                }
            }
        });
        let client = crate::http::client_builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .expect("test client");
        let grants = vec![DownloadGrant::new("127.0.0.1", 1024 * 1024)];
        let outcome = run(
            &dir.rooted(),
            &grants,
            DownloadRequest {
                url: format!("http://{address}/slow"),
                dest: PathBuf::from("file.bin"),
                sha256: digest_of(&body),
                max_bytes: None,
            },
            &AtomicBool::new(false),
            Transport::test(client),
        )
        .expect("slow stream");
        server.join().expect("server");
        assert_eq!(outcome.bytes, body.len() as u64);
        assert_eq!(outcome.sha256, hex(&digest_of(&body)));
        assert_eq!(std::fs::read(dir.0.join("file.bin")).expect("file"), body);
    }
}
