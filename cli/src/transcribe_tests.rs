// Tests for `teale transcribe`: private injected mocks only. The gateway is
// a local HTTPS server with a throwaway test CA; the grant is a fake file in
// a temp dir; the audio is a synthetic 48 kHz mono Ogg Opus tone.

use super::*;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

const CA: &[u8] = include_bytes!("../tests/fixtures/transcribe/test-ca.pem");
const LEAF: &[u8] = include_bytes!("../tests/fixtures/transcribe/test-localhost.pem");
const LEAF_KEY: &[u8] = include_bytes!("../tests/fixtures/transcribe/test-localhost.key.pem");
const WRONG: &[u8] = include_bytes!("../tests/fixtures/transcribe/test-wrong-host.pem");
const WRONG_KEY: &[u8] = include_bytes!("../tests/fixtures/transcribe/test-wrong-host.key.pem");
const TONE: &[u8] = include_bytes!("../tests/fixtures/transcribe/tone-48k-mono.opus");

fn fake_grant() -> String {
    format!("{:0<42}A", "fake_grant_for_tests_only_")
}

/// A temp "box": <base>/etc/boxboxbox/<grant>, plus a place for audio.
struct Scene {
    _dir: tempfile::TempDir,
    base: PathBuf,
    uid: u32,
    gid: u32,
}

impl Scene {
    fn new() -> Scene {
        Scene::with_grant(format!("{}\n", fake_grant()).as_bytes(), 0o400)
    }

    fn with_grant(content: &[u8], mode: u32) -> Scene {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let boxdir = base.join("etc/boxboxbox");
        std::fs::create_dir_all(&boxdir).unwrap();
        for d in [base.join("etc"), boxdir.clone()] {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let grant = boxdir.join(CREDENTIAL_NAME);
        std::fs::write(&grant, content).unwrap();
        std::fs::set_permissions(&grant, std::fs::Permissions::from_mode(mode)).unwrap();
        let uid = std::fs::metadata(&base).unwrap().uid();
        let gid = std::fs::metadata(&grant).unwrap().gid();
        Scene {
            _dir: dir,
            base,
            uid,
            gid,
        }
    }

    fn policy(&self) -> CredentialPolicy {
        CredentialPolicy {
            base: self.base.clone(),
            dir_owner: self.uid,
            agent_uid: self.uid,
            agent_gid: self.gid,
        }
    }

    fn audio(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.base.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

fn server_config(leaf: &[u8], key: &[u8]) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs = vec![CertificateDer::from_pem_slice(leaf).unwrap()];
    let key = PrivateKeyDer::from_pem_slice(key).unwrap();
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

#[derive(Debug)]
struct Seen {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn read_request(stream: &mut impl Read, limit: usize) -> Option<Seen> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 || head.len() > 65536 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_ascii_lowercase(), v.trim().to_string())
        })
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.parse().unwrap())
        .unwrap_or(0);
    let mut body = vec![0u8; length.min(limit)];
    stream.read_exact(&mut body).ok()?;
    Some(Seen {
        request_line,
        headers,
        body,
    })
}

/// One-connection mock gateway: TLS with the given leaf, read one request,
/// wait `hold`, write `reply` raw, close.
fn serve(
    leaf: &'static [u8],
    key: &'static [u8],
    reply: Vec<u8>,
    hold: Duration,
) -> (u16, thread::JoinHandle<Option<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = server_config(leaf, key);
    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().ok()?;
        tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
        answer(tcp, config, &reply, hold)
    });
    (port, handle)
}

/// As `serve`, on a Unix socket at `socket`. Its thread does not hold the
/// paused clock, so it suits only an exchange with no timer pending.
fn serve_at(
    socket: &Path,
    leaf: &'static [u8],
    key: &'static [u8],
    reply: Vec<u8>,
) -> thread::JoinHandle<Option<Seen>> {
    let listener = UnixListener::bind(socket).unwrap();
    let config = server_config(leaf, key);
    thread::spawn(move || {
        let (stream, _) = listener.accept().ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
        answer(stream, config, &reply, Duration::ZERO)
    })
}

/// TLS on one accepted connection: read one request, wait `hold`, write
/// `reply` raw, close.
fn answer(
    stream: impl Read + Write,
    config: Arc<rustls::ServerConfig>,
    reply: &[u8],
    hold: Duration,
) -> Option<Seen> {
    let conn = rustls::ServerConnection::new(config).ok()?;
    let mut tls = rustls::StreamOwned::new(conn, stream);
    let seen = read_request(&mut tls, usize::MAX)?;
    thread::sleep(hold);
    let _ = tls.write_all(reply);
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
    Some(seen)
}

/// The client for a mock gateway on a Unix socket, for tests on the paused
/// clock. When no task can run, the paused clock jumps to the next timer.
/// Over loopback TCP, macOS and some sandboxes hand a new connection (and
/// may hand a reply) to the other end a moment after it is sent, so in that
/// moment the clock could jump past timeouts and the deadline with the
/// answer still on its way. A Unix socket hands both over within the call
/// that sends them, so the clock moves only while every side waits on a
/// timer.
fn local_endpoint(socket: &Path) -> Endpoint {
    let ca = reqwest::Certificate::from_pem(CA).unwrap();
    let client = client_builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(ca)
        .unix_socket(socket)
        .build()
        .unwrap();
    Endpoint {
        url: "https://localhost/v1/chat/completions".parse().unwrap(),
        client,
    }
}

fn endpoint(port: u16) -> Endpoint {
    let ca = reqwest::Certificate::from_pem(CA).unwrap();
    let client = client_builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(ca)
        .resolve("localhost", SocketAddr::from(([127, 0, 0, 1], port)))
        .build()
        .unwrap();
    Endpoint {
        url: format!("https://localhost:{port}/v1/chat/completions")
            .parse()
            .unwrap(),
        client,
    }
}

fn json_reply(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn same_file(file: &File) -> Result<File, Failure> {
    file.try_clone().map_err(|_| Invalid)
}

/// Run one exchange of the tone against a mock that sends `reply`.
async fn against(reply: Vec<u8>) -> (Result<Record, Failure>, Option<Seen>) {
    let scene = Scene::new();
    let audio = scene.audio("note.opus", TONE);
    let (port, server) = serve(LEAF, LEAF_KEY, reply, Duration::ZERO);
    let result = within(
        Duration::from_secs(20),
        exchange(
            audio.as_os_str().as_bytes(),
            Selection::Auto,
            scene.policy(),
            &endpoint(port),
            same_file,
        ),
    )
    .await;
    (result, server.join().unwrap())
}

/// A listener that must never see a connection.
fn silent() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn untouched(listener: &TcpListener) -> bool {
    listener.set_nonblocking(true).unwrap();
    matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
}

async fn refused_before_request(scene: &Scene, path: &Path) -> Failure {
    let (listener, port) = silent();
    let result = within(
        Duration::from_secs(20),
        exchange(
            path.as_os_str().as_bytes(),
            Selection::Auto,
            scene.policy(),
            &endpoint(port),
            same_file,
        ),
    )
    .await;
    assert!(untouched(&listener), "a request was made");
    result.unwrap_err()
}

const OK_REPLY: &str =
    r#"{"status":"ok","text":"Olá, tudo bem? Ação às três.","language":"pt-BR","cost":0}"#;

/// What the mock gateway does with one attempt.
enum Reply {
    /// Write the whole reply, then close.
    Whole(Vec<u8>),
    /// Read half the tone, then drop the connection.
    Dropped,
    /// Write these bytes, then keep the connection open and silent until
    /// the exchange is over.
    Stalled(Vec<u8>),
    /// Write the first bytes at once and the rest at the given time after
    /// the first send, on the paused clock, then close.
    Late(Vec<u8>, Duration, Vec<u8>),
}

/// Use real HTTPS over a Unix socket for each attempt, with Tokio's paused
/// clock for backoff.
/// Returning None drops the connection after reading half the tone.
async fn scripted(
    mut reply: impl FnMut(Duration) -> Option<Vec<u8>>,
) -> (Result<Record, Failure>, Vec<(u64, Seen)>) {
    replay(|elapsed| reply(elapsed).map_or(Reply::Dropped, Reply::Whole)).await
}

/// As `scripted`, with any `Reply`, under the command's deadline as main
/// runs it.
async fn replay(
    reply: impl FnMut(Duration) -> Reply,
) -> (Result<Record, Failure>, Vec<(u64, Seen)>) {
    replay_for(Selection::Auto, reply).await
}

async fn replay_for(
    selection: Selection,
    mut reply: impl FnMut(Duration) -> Reply,
) -> (Result<Record, Failure>, Vec<(u64, Seen)>) {
    let scene = Scene::new();
    if selection == Selection::QwenMandarin {
        let dir = scene.base.join("etc/boxboxbox");
        assert_eq!(read_grant(&scene.policy(), selection).unwrap_err(), Invalid);
        std::fs::rename(dir.join(CREDENTIAL_NAME), dir.join(QWEN_CREDENTIAL)).unwrap();
    }
    let audio = scene.audio("note.opus", TONE);
    let gateway = scene.base.join("gateway.sock");
    let listener = tokio::net::UnixListener::bind(&gateway).unwrap();
    let endpoint = local_endpoint(&gateway);
    let config = server_config(LEAF, LEAF_KEY);
    let start = tokio::time::Instant::now();
    let request = within(
        DEADLINE,
        exchange(
            audio.as_os_str().as_bytes(),
            selection,
            scene.policy(),
            &endpoint,
            same_file,
        ),
    );
    tokio::pin!(request);
    let mut attempts = Vec::new();
    let result = loop {
        let socket = tokio::select! {
            result = &mut request => break result,
            accepted = listener.accept() => accepted.unwrap().0,
        };
        let elapsed = start.elapsed();
        assert!(attempts.len() < 12, "unbounded retries");
        let response = reply(elapsed);
        let config = config.clone();
        attempts.push(tokio::spawn(async move {
            // The paused clock stands still while a blocking task runs, so
            // a stalled or late reply ends its blocking part early.
            let (seen, open) = tokio::task::spawn_blocking(move || {
                let stream = socket.into_std().unwrap();
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let conn = rustls::ServerConnection::new(config).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, stream);
                let limit = if matches!(response, Reply::Dropped) {
                    TONE.len() / 2
                } else {
                    usize::MAX
                };
                let seen = read_request(&mut tls, limit).unwrap();
                let open = match response {
                    Reply::Whole(response) => {
                        tls.write_all(&response).unwrap();
                        tls.flush().unwrap();
                        tls.conn.send_close_notify();
                        let _ = tls.flush();
                        None
                    }
                    Reply::Dropped => None,
                    Reply::Stalled(first) => {
                        tls.write_all(&first).unwrap();
                        tls.flush().unwrap();
                        Some((tls, None))
                    }
                    Reply::Late(first, at, rest) => {
                        tls.write_all(&first).unwrap();
                        tls.flush().unwrap();
                        Some((tls, Some((at, rest))))
                    }
                };
                (seen, open)
            })
            .await
            .unwrap();
            // A stalled connection stays open in this result until the
            // exchange is over; a late one sends its rest on time.
            let held = match open {
                Some((mut tls, Some((at, rest)))) => {
                    tokio::time::sleep_until(start + at).await;
                    tokio::task::spawn_blocking(move || {
                        // The client may have stopped reading by now.
                        let _ = tls.write_all(&rest);
                        let _ = tls.flush();
                        tls.conn.send_close_notify();
                        let _ = tls.flush();
                    })
                    .await
                    .unwrap();
                    None
                }
                open => open.map(|(tls, _)| tls),
            };
            (elapsed.as_secs(), seen, held)
        }));
    };
    let mut seen = Vec::new();
    for attempt in attempts {
        let (elapsed, request, _held) = attempt.await.unwrap();
        seen.push((elapsed, request));
    }
    (result, seen)
}

/// Run a script and finish it as main does: the exit code, what was
/// printed, and the second of each send.
async fn printed(reply: impl FnMut(Duration) -> Reply) -> (i32, String, Vec<u64>) {
    let (result, attempts) = replay(reply).await;
    let mut out = Vec::new();
    let code = finish(result.map(|record| (record, false)), &mut out);
    let sends = attempts.iter().map(|a| a.0).collect();
    (code, String::from_utf8(out).unwrap(), sends)
}

/// Answer the first sends with `first`, in order, and every later send
/// with a valid transcript.
fn then_ok(first: Vec<Reply>) -> impl FnMut(Duration) -> Reply {
    let mut first = first.into_iter();
    move |_| {
        first
            .next()
            .unwrap_or_else(|| Reply::Whole(json_reply("200 OK", OK_REPLY)))
    }
}

const UNAVAILABLE: &str = r#"{"error":"unavailable"}"#;

/// A JSON reply split `at` bytes into its body: the headers with the first
/// bytes of the body, and the rest.
fn split_reply(status: &str, body: &str, at: usize) -> (Vec<u8>, Vec<u8>) {
    let mut first = json_reply(status, body);
    let rest = first.split_off(first.len() - body.len() + at);
    (first, rest)
}

/// `count` complete 503 "unavailable" replies.
fn unavailable_replies(count: usize) -> Vec<Reply> {
    (0..count)
        .map(|_| Reply::Whole(json_reply("503 Service Unavailable", UNAVAILABLE)))
        .collect()
}

fn outage(seconds: u64) -> impl Fn(Duration) -> Option<Vec<u8>> {
    move |elapsed| {
        Some(if elapsed < Duration::from_secs(seconds) {
            json_reply("503 Service Unavailable", r#"{"error":"unavailable"}"#)
        } else {
            json_reply("200 OK", OK_REPLY)
        })
    }
}

#[tokio::test(start_paused = true)]
async fn unanswered_handshakes_use_up_the_retry_window() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("gateway.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let gateway = Endpoint {
        url: "https://localhost/v1/chat/completions".parse().unwrap(),
        client: client_builder()
            // reqwest's connect timeout also covers the Unix socket's
            // connect and TLS handshake.
            .connect_timeout(CONNECT_TIMEOUT)
            .unix_socket(socket.as_path())
            .build()
            .unwrap(),
    };
    let start = tokio::time::Instant::now();
    let result = post(
        &gateway,
        &Grant(fake_grant()),
        TONE.to_vec(),
        Selection::Auto,
    )
    .await;
    assert_eq!(result.unwrap_err(), Unavailable);
    assert!((87..=90).contains(&start.elapsed().as_secs()));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.incoming().map_while(Result::ok).count(), 5);
}

#[tokio::test(start_paused = true)]
async fn recovers_from_a_30_second_gateway_outage() {
    let (result, attempts) = scripted(outage(30)).await;
    let record = result.unwrap();
    assert_eq!(
        attempts.iter().map(|a| a.0).collect::<Vec<_>>(),
        [0, 2, 7, 17, 37]
    );
    let key = attempts[0].1.header("idempotency-key").unwrap();
    assert!(!key.is_empty());
    for (_, seen) in &attempts {
        assert_eq!(seen.header("idempotency-key"), Some(key));
        assert_eq!(seen.body, TONE);
    }
    let json: serde_json::Value = serde_json::from_str(&render(&record, true)).unwrap();
    assert_eq!(json["tries"], 5);
}

#[tokio::test(start_paused = true)]
async fn gives_up_during_a_120_second_gateway_outage() {
    let start = tokio::time::Instant::now();
    let (result, attempts) = scripted(outage(120)).await;
    let failure = result.unwrap_err();
    assert_eq!((failure.code(), failure.message()), (3, "unavailable"));
    assert_eq!(
        attempts.iter().map(|a| a.0).collect::<Vec<_>>(),
        [0, 2, 7, 17, 37, 57, 77]
    );
    assert!(start.elapsed() <= Duration::from_secs(90));
}

#[tokio::test(start_paused = true)]
async fn dropped_upload_restarts_at_byte_zero_and_prints_once() {
    let mut first = true;
    let (result, attempts) = scripted(|_| {
        if std::mem::take(&mut first) {
            None
        } else {
            Some(json_reply("200 OK", OK_REPLY))
        }
    })
    .await;
    let mut out = Vec::new();
    assert_eq!(finish(Ok((result.unwrap(), false)), &mut out), 0);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "Olá, tudo bem? Ação às três.\n"
    );
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].1.body, &TONE[..TONE.len() / 2]);
    assert_eq!(attempts[1].1.body, TONE);
    let key = attempts[0].1.header("idempotency-key").unwrap();
    assert_eq!(attempts[1].1.header("idempotency-key"), Some(key));
}

#[tokio::test(start_paused = true)]
async fn lost_reply_then_proxy_errors_reuse_one_key_per_invocation() {
    let mut replies = [
        Vec::new(),
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_vec(),
        b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n".to_vec(),
        json_reply("200 OK", OK_REPLY),
    ]
    .into_iter();
    let (result, attempts) = scripted(|_| replies.next()).await;
    assert_eq!(result.unwrap().tries, 4);
    let key = attempts[0].1.header("idempotency-key").unwrap();
    for (_, seen) in &attempts {
        assert_eq!(seen.header("idempotency-key"), Some(key));
    }
    let (result, next) = scripted(outage(0)).await;
    assert_eq!(result.unwrap().tries, 1);
    assert_ne!(next[0].1.header("idempotency-key").unwrap(), key);
}

#[tokio::test(start_paused = true)]
async fn refusals_make_exactly_one_request() {
    for (status, expected) in [
        ("401 Unauthorized", Unavailable),
        ("402 Payment Required", DeclinedCost),
        ("403 Forbidden", Unavailable),
        ("422 Unprocessable Entity", Invalid),
        ("429 Too Many Requests", Unavailable),
        ("500 Internal Server Error", Unavailable),
    ] {
        let (result, attempts) =
            scripted(|_| Some(json_reply(status, r#"{"error":"denied"}"#))).await;
        assert_eq!(result.unwrap_err(), expected, "{status}");
        assert_eq!(attempts.len(), 1, "{status}");
    }
    let (result, attempts) = scripted(|_| Some(json_reply("200 OK", "{}"))).await;
    assert_eq!(result.unwrap_err(), Unavailable);
    assert_eq!(attempts.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cost_refusal_in_a_proxy_error_is_not_retried() {
    let mut seen = Vec::new();
    for status in [
        "502 Bad Gateway",
        "503 Service Unavailable",
        "504 Gateway Timeout",
    ] {
        for error in ["cost_declined", "declined_cost"] {
            let mut first = true;
            let (result, attempts) = scripted(|_| {
                Some(if std::mem::take(&mut first) {
                    json_reply(status, &format!(r#"{{"error":"{error}"}}"#))
                } else {
                    json_reply("200 OK", OK_REPLY)
                })
            })
            .await;
            let mut out = Vec::new();
            let code = finish(result.map(|record| (record, false)), &mut out);
            let out = String::from_utf8(out).unwrap();
            seen.push((status, error, attempts.len(), out, code));
        }
    }
    // One request, nothing printed, exit 4: the refusal ends the call.
    let expected: Vec<_> = seen
        .iter()
        .map(|(status, error, ..)| (*status, *error, 1, String::new(), 4))
        .collect();
    assert_eq!(seen, expected);
}

#[tokio::test(start_paused = true)]
async fn a_stalled_proxy_reply_leaves_time_to_recover() {
    // A 503 with JSON headers and one byte of its body, then nothing.
    let (first, _) = split_reply("503 Service Unavailable", UNAVAILABLE, 1);
    let outcome = printed(then_ok(vec![Reply::Stalled(first)])).await;
    // The read ends at 10 s; the second send goes at 12 s and succeeds.
    let expected = (0, "Olá, tudo bem? Ação às três.\n".to_string(), vec![0, 12]);
    assert_eq!(outcome, expected);
}

#[tokio::test(start_paused = true)]
async fn a_slow_proxy_reply_leaves_time_to_recover() {
    // A 503 with JSON headers at once and its whole body at 81 s.
    let (first, rest) = split_reply("503 Service Unavailable", UNAVAILABLE, 0);
    let late = Reply::Late(first, Duration::from_secs(81), rest);
    let outcome = printed(then_ok(vec![late])).await;
    let expected = (0, "Olá, tudo bem? Ação às três.\n".to_string(), vec![0, 12]);
    assert_eq!(outcome, expected);
}

#[tokio::test(start_paused = true)]
async fn a_late_stalled_proxy_reply_keeps_time_for_the_next_try() {
    // Five 503s, then at 57 s a stalled one. Ten seconds of reading would
    // end at 67 s and push the next send to 87 s, past the window; the
    // read ends at 59 s instead, so the next send goes at 79 s.
    let (first, _) = split_reply("503 Service Unavailable", UNAVAILABLE, 1);
    let mut script = unavailable_replies(5);
    script.push(Reply::Stalled(first));
    let outcome = printed(then_ok(script)).await;
    let expected = (
        0,
        "Olá, tudo bem? Ação às três.\n".to_string(),
        vec![0, 2, 7, 17, 37, 57, 79],
    );
    assert_eq!(outcome, expected);
}

#[tokio::test(start_paused = true)]
async fn the_last_try_still_reads_a_slow_cost_refusal() {
    // Six 503s, then at 77 s, the last send, a 503 whose cost refusal
    // arrives at 80 s. No try follows, so the read still has time for it.
    let refusal = r#"{"error":"cost_declined"}"#;
    let (first, rest) = split_reply("503 Service Unavailable", refusal, 0);
    let mut script = unavailable_replies(6);
    script.push(Reply::Late(first, Duration::from_secs(80), rest));
    let outcome = printed(then_ok(script)).await;
    let expected = (4, String::new(), vec![0, 2, 7, 17, 37, 57, 77]);
    assert_eq!(outcome, expected);
}

#[test]
fn a_local_permission_error_is_not_retried() {
    use std::io::ErrorKind;
    assert!(!dropped_io(ErrorKind::PermissionDenied, true));
    assert!(dropped_io(ErrorKind::ConnectionRefused, true));
    assert!(dropped_io(ErrorKind::Other, true));
    assert!(!dropped_io(ErrorKind::Other, false));
}

// ------------------------------------------------------------ working path

#[tokio::test]
async fn success_sends_raw_ogg_with_exact_headers_and_prints_text() {
    let (result, seen) = against(json_reply("200 OK", OK_REPLY)).await;
    let record = result.unwrap();
    assert_eq!(record.text, "Olá, tudo bem? Ação às três.");
    assert_eq!(record.language.as_deref(), Some("pt-BR"));
    let seen = seen.unwrap();
    assert_eq!(seen.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(seen.body, TONE);
    let length = TONE.len().to_string();
    let bearer = format!("Bearer {}", fake_grant());
    let mut names: Vec<&str> = seen.headers.iter().map(|(k, _)| k.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accept",
            "authorization",
            "content-length",
            "content-type",
            "host",
            "idempotency-key",
            "teale-max-cost",
            "teale-model",
            "teale-task"
        ]
    );
    assert_eq!(seen.header("authorization"), Some(bearer.as_str()));
    assert_eq!(seen.header("teale-max-cost"), Some("0"));
    assert_eq!(seen.header("teale-task"), Some("audio.transcribe.v1"));
    assert_eq!(seen.header("teale-model"), Some("teale/audio-auto"));
    assert_eq!(seen.header("content-type"), Some("audio/ogg"));
    assert_eq!(seen.header("content-length"), Some(length.as_str()));

    let mut out = Vec::new();
    assert_eq!(finish(Ok((record, false)), &mut out), 0);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "Olá, tudo bem? Ação às três.\n"
    );
}

#[tokio::test]
async fn success_json_output_keeps_accents() {
    let (result, _) = against(json_reply("200 OK", OK_REPLY)).await;
    let mut out = Vec::new();
    assert_eq!(finish(Ok((result.unwrap(), true)), &mut out), 0);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "{\"status\":\"ok\",\"text\":\"Olá, tudo bem? Ação às três.\",\"language\":\"pt-BR\",\"cost\":0,\"tries\":1}\n"
    );
}

#[tokio::test]
async fn no_speech_exits_2() {
    let body = r#"{"status":"no_speech","text":"","language":null,"cost":0}"#;
    let (result, _) = against(json_reply("200 OK", body)).await;
    let record = result.unwrap();
    let mut out = Vec::new();
    assert_eq!(finish(Ok((record, false)), &mut out), 2);
    assert!(out.is_empty());
    let (result, _) = against(json_reply("200 OK", body)).await;
    let mut out = Vec::new();
    assert_eq!(finish(Ok((result.unwrap(), true)), &mut out), 2);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "{\"status\":\"no_speech\",\"text\":\"\",\"language\":null,\"cost\":0,\"tries\":1}\n"
    );
}

#[tokio::test(start_paused = true)]
async fn gateway_errors_map_to_reference_exits() {
    let cases = [
        (
            "503 Service Unavailable",
            r#"{"error":"unavailable"}"#,
            Unavailable,
        ),
        ("401 Unauthorized", r#"{"error":"denied"}"#, Unavailable),
        (
            "401 Unauthorized",
            r#"{"error":"grant_expired"}"#,
            Unavailable,
        ),
        ("403 Forbidden", r#"{"error":"wrong_grant"}"#, Unavailable),
        (
            "402 Payment Required",
            r#"{"error":"insufficient_credits"}"#,
            DeclinedCost,
        ),
        ("409 Conflict", r#"{"error":"cost_declined"}"#, DeclinedCost),
        (
            "415 Unsupported Media Type",
            r#"{"error":"unsupported_audio"}"#,
            Invalid,
        ),
        ("413 Payload Too Large", r#"{"error":"too_large"}"#, Invalid),
    ];
    for (status, body, expected) in cases {
        let (result, _) = scripted(|_| Some(json_reply(status, body))).await;
        assert_eq!(result.unwrap_err(), expected, "{status} {body}");
    }
    assert_eq!(Unavailable.code(), 3);
    assert_eq!(DeclinedCost.code(), 4);
    assert_eq!(Invalid.code(), 5);
}

#[tokio::test]
async fn nonzero_cost_is_declined() {
    let body = r#"{"status":"ok","text":"x","language":"pt","cost":0.0001}"#;
    let (result, _) = against(json_reply("200 OK", body)).await;
    assert_eq!(result.unwrap_err(), DeclinedCost);
}

#[tokio::test]
async fn malformed_duplicate_unknown_and_wrong_type_replies_fail_closed() {
    let bodies = [
        "not json",
        r#"{"status":"ok","text":"x","language":"pt","cost":0"#,
        r#"{"status":"ok","text":"x","text":"y","language":"pt","cost":0}"#,
        r#"{"status":"ok","text":"x","language":"pt","cost":0,"extra":1}"#,
        r#"{"status":"ok","text":"x","language":"pt"}"#,
        r#"{"status":"ok","text":"x","language":"pt","cost":"0"}"#,
        r#"{"status":"ok","text":"","language":"pt","cost":0}"#,
        r#"{"status":"ok","text":"x","language":"p","cost":0}"#,
        r#"{"status":"ok","text":"x\u0007","language":"pt","cost":0}"#,
        r#"{"status":"done","text":"x","language":"pt","cost":0}"#,
        r#"[{"status":"ok","text":"x","language":"pt","cost":0}]"#,
        r#"{"status":"ok","text":"x","language":"pt","cost":NaN}"#,
    ];
    for body in bodies {
        let (result, _) = against(json_reply("200 OK", body)).await;
        assert_eq!(result.unwrap_err(), Unavailable, "{body}");
    }
}

#[tokio::test]
async fn truncated_oversized_and_wrong_type_replies_fail_closed() {
    let truncated = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\n\r\n{\"status\":\"ok\"".to_vec();
    let oversized = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{}}",
        MAX_REPLY + 1
    )
    .into_bytes();
    let wrong_type = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{OK_REPLY}",
        OK_REPLY.len()
    )
    .into_bytes();
    let mut chunked_big =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_vec();
    for _ in 0..70 {
        chunked_big.extend_from_slice(b"10000\r\n");
        chunked_big.extend(std::iter::repeat_n(b' ', 0x10000));
        chunked_big.extend_from_slice(b"\r\n");
    }
    chunked_big.extend_from_slice(b"0\r\n\r\n");
    for reply in [truncated, oversized, wrong_type, chunked_big] {
        let (result, _) = against(reply).await;
        assert_eq!(result.unwrap_err(), Unavailable);
    }
}

#[tokio::test]
async fn redirect_is_refused_and_not_followed() {
    let (second, second_port) = silent();
    let reply = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://localhost:{second_port}/v1/chat/completions\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes();
    let (result, seen) = against(reply).await;
    assert_eq!(result.unwrap_err(), Unavailable);
    assert!(seen.is_some());
    assert!(untouched(&second));
}

#[tokio::test(start_paused = true)]
async fn wrong_host_certificate_is_refused() {
    let start = tokio::time::Instant::now();
    let scene = Scene::new();
    let audio = scene.audio("note.opus", TONE);
    let gateway = scene.base.join("gateway.sock");
    let server = serve_at(&gateway, WRONG, WRONG_KEY, json_reply("200 OK", OK_REPLY));
    let result = exchange(
        audio.as_os_str().as_bytes(),
        Selection::Auto,
        scene.policy(),
        &local_endpoint(&gateway),
        same_file,
    )
    .await;
    assert_eq!(result.unwrap_err(), Unavailable);
    assert_eq!(
        start.elapsed(),
        Duration::ZERO,
        "certificate failure retried"
    );
    assert!(
        server.join().unwrap().is_none(),
        "no request may cross a bad certificate"
    );
}

#[tokio::test]
async fn deadline_ends_a_stalled_gateway() {
    let scene = Scene::new();
    let audio = scene.audio("note.opus", TONE);
    let (port, _server) = serve(
        LEAF,
        LEAF_KEY,
        json_reply("200 OK", OK_REPLY),
        Duration::from_secs(5),
    );
    let started = std::time::Instant::now();
    let result = within(
        Duration::from_millis(500),
        exchange(
            audio.as_os_str().as_bytes(),
            Selection::Auto,
            scene.policy(),
            &endpoint(port),
            same_file,
        ),
    )
    .await;
    assert_eq!(result.unwrap_err(), Unavailable);
    assert!(started.elapsed() < Duration::from_secs(4));
}

// ------------------------------------------------------------ refusals

#[tokio::test]
async fn symlinked_file_and_symlinked_directory_are_refused() {
    let scene = Scene::new();
    let real = scene.audio("real.opus", TONE);
    let link = scene.base.join("link.opus");
    symlink(&real, &link).unwrap();
    assert_eq!(refused_before_request(&scene, &link).await, Invalid);
    std::fs::create_dir(scene.base.join("realdir")).unwrap();
    std::fs::write(scene.base.join("realdir/note.opus"), TONE).unwrap();
    symlink(scene.base.join("realdir"), scene.base.join("linkdir")).unwrap();
    assert_eq!(
        refused_before_request(&scene, &scene.base.join("linkdir/note.opus")).await,
        Invalid
    );
}

#[tokio::test]
async fn symlinked_credential_is_refused() {
    let scene = Scene::new();
    let boxdir = scene.base.join("etc/boxboxbox");
    std::fs::rename(boxdir.join(CREDENTIAL_NAME), boxdir.join("real")).unwrap();
    symlink(boxdir.join("real"), boxdir.join(CREDENTIAL_NAME)).unwrap();
    let audio = scene.audio("note.opus", TONE);
    assert_eq!(refused_before_request(&scene, &audio).await, Invalid);
}

#[tokio::test]
async fn credential_mode_owner_and_shape_are_enforced() {
    let grant = format!("{}\n", fake_grant());
    for (content, mode) in [
        (grant.as_bytes().to_vec(), 0o440),
        (grant.as_bytes().to_vec(), 0o600),
        (grant.as_bytes()[..42].to_vec(), 0o400),
        (format!("{:0<42}B", "fake").into_bytes(), 0o400),
        (format!("{:0<42}A", "fake+").into_bytes(), 0o400),
    ] {
        let scene = Scene::with_grant(&content, mode);
        let audio = scene.audio("note.opus", TONE);
        assert_eq!(refused_before_request(&scene, &audio).await, Invalid);
    }
    let scene = Scene::new();
    let audio = scene.audio("note.opus", TONE);
    let mut policy = scene.policy();
    policy.agent_uid += 1;
    assert_eq!(read_grant(&policy, Selection::Auto).unwrap_err(), Invalid);
    let mut policy = scene.policy();
    policy.agent_gid += 1;
    assert_eq!(read_grant(&policy, Selection::Auto).unwrap_err(), Invalid);
    std::fs::set_permissions(
        scene.base.join("etc/boxboxbox"),
        std::fs::Permissions::from_mode(0o775),
    )
    .unwrap();
    assert_eq!(refused_before_request(&scene, &audio).await, Invalid);
    std::fs::set_permissions(
        scene.base.join("etc/boxboxbox"),
        std::fs::Permissions::from_mode(0o1771),
    )
    .unwrap();
    assert!(
        read_grant(&scene.policy(), Selection::Auto).is_ok(),
        "provisioning mode 1771 with the agent group"
    );
    std::fs::set_permissions(
        scene.base.join("etc"),
        std::fs::Permissions::from_mode(0o1771),
    )
    .unwrap();
    assert_eq!(
        read_grant(&scene.policy(), Selection::Auto).unwrap_err(),
        Invalid
    );
}

#[tokio::test]
async fn non_ogg_and_oversized_files_are_refused_before_any_request() {
    let scene = Scene::new();
    let mut wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
    wav.resize(4096, 0);
    let non_ogg = scene.audio("note.wav", &wav);
    assert_eq!(refused_before_request(&scene, &non_ogg).await, Invalid);
    let big = scene.base.join("big.opus");
    let file = File::create(&big).unwrap();
    file.set_len(MAX_FILE + 1).unwrap();
    assert_eq!(refused_before_request(&scene, &big).await, Invalid);
    let empty = scene.audio("empty.opus", b"");
    assert_eq!(refused_before_request(&scene, &empty).await, Invalid);
}

struct ShortReader(Vec<u8>);

impl Read for ShortReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.0.len()).min(1000);
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0.drain(..n);
        Ok(n)
    }
}

#[tokio::test]
async fn short_read_is_refused_before_any_request() {
    let scene = Scene::new();
    let audio = scene.audio("note.opus", TONE);
    let (listener, port) = silent();
    let result = exchange(
        audio.as_os_str().as_bytes(),
        Selection::Auto,
        scene.policy(),
        &endpoint(port),
        |_: &File| Ok(ShortReader(TONE[..TONE.len() / 2].to_vec())),
    )
    .await;
    assert_eq!(result.unwrap_err(), Invalid);
    assert!(untouched(&listener));
}

#[test]
fn tone_fixture_is_valid_48k_mono_ogg_opus() {
    validate_ogg_opus(TONE).unwrap();
    assert_eq!(&TONE[28..36], b"OpusHead");
    assert_eq!(TONE[37], 1, "mono");
    assert_eq!(u32::from_le_bytes(TONE[40..44].try_into().unwrap()), 48_000);
}

#[test]
fn damaged_ogg_is_refused() {
    let mut flipped = TONE.to_vec();
    let at = flipped.len() - 10;
    flipped[at] ^= 0x55;
    let mut trailing = TONE.to_vec();
    trailing.extend_from_slice(b"junk");
    for bad in [
        &flipped[..],
        &TONE[..TONE.len() - 7],
        &trailing[..],
        &TONE[..200],
    ] {
        assert_eq!(validate_ogg_opus(bad).unwrap_err(), Invalid);
    }
}

#[test]
fn arguments_are_exact() {
    let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(
        parse_args(&words(&["/a/b.opus"])).unwrap(),
        (b"/a/b.opus".to_vec(), false, Selection::Auto)
    );
    assert_eq!(
        parse_args(&words(&["/a/b.opus", "--json"])).unwrap(),
        (b"/a/b.opus".to_vec(), true, Selection::Auto)
    );
    for bad in [
        &[][..],
        &["b.opus"][..],
        &["/a/../b.opus"][..],
        &["/a/"][..],
        &["/a/b.opus", "--addr"][..],
        &["/a/b.opus", "--json", "x"][..],
        &["--addr", "x", "/a/b.opus"][..],
    ] {
        assert_eq!(parse_args(&words(bad)).unwrap_err(), Invalid, "{bad:?}");
    }
}

#[test]
fn agent_identity_parsing() {
    assert_eq!(
        local_agent_id(b"root:x:0:0::/root:/bin/sh\nagent:x:1001:1001::/home/agent:/bin/sh\n")
            .unwrap(),
        1001
    );
    assert_eq!(local_agent_id(b"agent:x:1002:\n").unwrap(), 1002);
    assert!(local_agent_id(b"root:x:0:0\n").is_err());
    assert!(local_agent_id(b"agent:x:1:\nagent:x:2:\n").is_err());
    assert!(local_agent_id(b"agent:x:12a:\n").is_err());
    assert!(local_agent_id(b"agent:x:99999999999:\n").is_err());
}

#[test]
fn cost_zero_is_exact() {
    for zero in ["0", "-0", "0.0", "0e5", "0.000E-3"] {
        assert_eq!(number_is_zero(zero), Some(true), "{zero}");
    }
    for nonzero in ["1", "0.0001", "1e-400", "-2"] {
        assert_eq!(number_is_zero(nonzero), Some(false), "{nonzero}");
    }
    assert_eq!(number_is_zero("\"0\""), None);
    assert_eq!(number_is_zero("null"), None);
}

#[test]
fn transcript_rules() {
    assert_eq!(transcript("a\tb\nc").unwrap(), "a b c");
    assert!(transcript(" \n ").is_err());
    assert!(transcript("a\u{200B}b").is_err());
    assert!(transcript("a\u{2028}b").is_err());
    assert_eq!(transcript("a\u{200D}b").unwrap(), "a\u{200D}b");
    assert!(transcript("\u{200D}b").is_err());
    assert_eq!(transcript("Olá, ação").unwrap(), "Olá, ação");
}

#[tokio::test(start_paused = true)]
async fn explicit_request_replays_only_the_selected_model_and_accepts_only_zh() {
    let mut first = true;
    let (result, attempts) = replay_for(Selection::QwenMandarin, |_| {
        if std::mem::take(&mut first) {
            Reply::Dropped
        } else {
            Reply::Whole(json_reply(
                "200 OK",
                r#"{"status":"ok","text":"你好。","language":"zh","cost":0}"#,
            ))
        }
    })
    .await;
    assert_eq!(result.unwrap().text, "你好。");
    assert_eq!(attempts.len(), 2);
    for (_, req) in &attempts {
        assert_eq!(req.header("teale-model"), Some(QWEN_MODEL));
        assert_eq!(req.header("teale-language"), Some("zh"));
        assert_eq!(req.header("teale-task"), Some("audio.transcribe.v2"));
        assert_eq!(
            req.header("idempotency-key"),
            attempts[0].1.header("idempotency-key")
        );
    }
    assert_eq!(
        parse_reply(200, OK_REPLY.as_bytes(), 1, Selection::QwenMandarin).unwrap_err(),
        Unavailable
    );
}

#[test]
fn explicit_selection_requires_the_exact_model_and_language_together() {
    let parse = |args: &[&str]| parse_args(&args.iter().map(OsString::from).collect::<Vec<_>>());
    assert_eq!(
        parse(&["/note", "--model", QWEN_MODEL, "--language", "zh"])
            .unwrap()
            .2,
        Selection::QwenMandarin
    );
    assert_eq!(
        parse(&["--language", "zh", "--json", "--model", QWEN_MODEL, "/note"]).unwrap(),
        (b"/note".to_vec(), true, Selection::QwenMandarin)
    );
    for args in [
        &["/note", "--language", "zh"][..],
        &["/note", "--model", QWEN_MODEL],
        &["/note", "--model", "whisper", "--language", "zh"],
        &["/note", "--model", QWEN_MODEL, "--language", "auto"],
        &[
            "/note",
            "--model",
            QWEN_MODEL,
            "--language",
            "zh",
            "--language",
            "zh",
        ],
    ] {
        assert_eq!(parse(args), Err(Invalid));
    }
}

// ------------------------------------------------------------ a Mac account

/// A temp Mac account: <base>/Users/sender/Library/Application Support/
/// Teale/<grant>, read by the walk a Mac builds for /Users/sender.
struct Account {
    _dir: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
    uid: u32,
}

impl Account {
    fn new() -> Account {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("Users/sender");
        let teale = home.join("Library/Application Support/Teale");
        std::fs::create_dir_all(&teale).unwrap();
        for d in [
            base.join("Users"),
            home.clone(),
            home.join("Library"),
            home.join("Library/Application Support"),
            teale.clone(),
        ] {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let grant = teale.join(CREDENTIAL_NAME);
        std::fs::write(&grant, format!("{}\n", fake_grant())).unwrap();
        std::fs::set_permissions(&grant, std::fs::Permissions::from_mode(0o400)).unwrap();
        let uid = std::fs::metadata(&base).unwrap().uid();
        Account {
            _dir: dir,
            base,
            home,
            uid,
        }
    }

    fn teale(&self) -> PathBuf {
        self.home.join("Library/Application Support/Teale")
    }

    /// The walk a Mac builds for this account, started at the temp base.
    fn walk(&self) -> CredentialWalk {
        let mut walk = account_walk(self.uid, self.uid, b"/Users/sender").unwrap();
        walk.base = self.base.clone();
        walk
    }

    /// Every folder the walk checks, from the base down to Teale.
    fn folders(&self) -> Vec<PathBuf> {
        let home = &self.home;
        vec![
            self.base.clone(),
            self.base.join("Users"),
            home.clone(),
            home.join("Library"),
            home.join("Library/Application Support"),
            self.teale(),
        ]
    }

    fn chmod(&self, path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn read(&self) -> Result<Grant, Failure> {
        read_grant(&self.walk(), Selection::Auto)
    }
}

#[tokio::test]
async fn a_mac_account_reads_its_own_grant_and_sends_it() {
    let walk = account_walk(501, 501, b"/Users/sender").unwrap();
    assert_eq!(walk.base, Path::new("/"));
    let parts: Vec<&[u8]> = walk.dirs.iter().map(Vec::as_slice).collect();
    let expected: [&[u8]; 5] = [
        b"Users",
        b"sender",
        b"Library",
        b"Application Support",
        b"Teale",
    ];
    assert_eq!(parts, expected);
    assert_eq!(walk.dir_owners, [0, 501]);
    assert_eq!(walk.provisioning_group, None);
    assert_eq!((walk.owner, walk.group), (501, None));

    let account = Account::new();
    assert_eq!(account.read().unwrap().0, fake_grant());
    // The group is not checked: the same file under a walk that checks a
    // group it does not have is refused, the Mac's walk reads it.
    let gid = std::fs::metadata(account.teale().join(CREDENTIAL_NAME))
        .unwrap()
        .gid();
    let mut walk = account.walk();
    walk.group = Some(gid + 1);
    assert_eq!(read_grant(&walk, Selection::Auto).unwrap_err(), Invalid);

    // The whole exchange with the Mac walk sends that grant.
    let audio = account.base.join("note.opus");
    std::fs::write(&audio, TONE).unwrap();
    let (port, server) = serve(
        LEAF,
        LEAF_KEY,
        json_reply("200 OK", OK_REPLY),
        Duration::ZERO,
    );
    let result = within(
        Duration::from_secs(20),
        exchange(
            audio.as_os_str().as_bytes(),
            Selection::Auto,
            account.walk(),
            &endpoint(port),
            same_file,
        ),
    )
    .await;
    assert_eq!(result.unwrap().text, "Olá, tudo bem? Ação às três.");
    let bearer = format!("Bearer {}", fake_grant());
    let seen = server.join().unwrap().unwrap();
    assert_eq!(seen.header("authorization"), Some(bearer.as_str()));

    // The Mandarin grant is the second name in the same folder.
    let teale = account.teale();
    std::fs::rename(teale.join(CREDENTIAL_NAME), teale.join(QWEN_CREDENTIAL)).unwrap();
    assert_eq!(account.read().unwrap_err(), Invalid);
    let grant = read_grant(&account.walk(), Selection::QwenMandarin).unwrap();
    assert_eq!(grant.0, fake_grant());
}

#[test]
fn a_mac_folder_writable_by_group_or_others_is_refused() {
    let account = Account::new();
    for folder in account.folders() {
        let mode = std::fs::metadata(&folder).unwrap().mode() & 0o7777;
        for bad in [mode | 0o020, mode | 0o002] {
            account.chmod(&folder, bad);
            assert_eq!(account.read().unwrap_err(), Invalid, "{folder:?} {bad:o}");
        }
        account.chmod(&folder, mode);
        assert!(account.read().is_ok(), "{folder:?}");
    }
    // A Mac has no provisioning mode, not even on the grant's own folder.
    account.chmod(&account.teale(), 0o1771);
    assert_eq!(account.read().unwrap_err(), Invalid);
}

#[test]
fn a_mac_folder_owned_by_neither_root_nor_the_caller_is_refused() {
    let account = Account::new();
    // The temp tree is ours alone, so the policy's caller for the folders
    // is someone else: no folder on the way is root's or that caller's.
    let mut walk = account.walk();
    walk.dir_owners = vec![0, account.uid + 1];
    assert_eq!(read_grant(&walk, Selection::Auto).unwrap_err(), Invalid);
    // Root may own a folder on the way: `/` is root's.
    let root = open_path(b"/", DIR_FLAGS).unwrap();
    assert!(check_parent(&root, &account.walk().dir_owners, None).is_ok());
    assert_eq!(
        check_parent(&root, &[account.uid + 1], None).unwrap_err(),
        Invalid
    );
}

#[test]
fn a_link_in_place_of_the_home_folder_library_or_teale_is_refused() {
    let account = Account::new();
    let home = account.home.clone();
    for folder in [home.clone(), home.join("Library"), account.teale()] {
        let real = folder.with_file_name("real");
        std::fs::rename(&folder, &real).unwrap();
        symlink(&real, &folder).unwrap();
        assert_eq!(account.read().unwrap_err(), Invalid, "{folder:?}");
        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(&real, &folder).unwrap();
        assert!(account.read().is_ok(), "{folder:?}");
    }
}

#[test]
fn a_mac_grant_must_be_mode_0400_with_one_link_and_the_callers() {
    let account = Account::new();
    let grant = account.teale().join(CREDENTIAL_NAME);
    account.chmod(&grant, 0o600);
    assert_eq!(account.read().unwrap_err(), Invalid);
    account.chmod(&grant, 0o400);
    assert!(account.read().is_ok());

    let second = account.teale().join("second");
    std::fs::hard_link(&grant, &second).unwrap();
    assert_eq!(account.read().unwrap_err(), Invalid);
    std::fs::remove_file(&second).unwrap();
    assert!(account.read().is_ok());

    let mut walk = account.walk();
    walk.owner = account.uid + 1;
    assert_eq!(read_grant(&walk, Selection::Auto).unwrap_err(), Invalid);
}

#[test]
fn a_mac_walk_needs_one_user_not_root_and_an_absolute_home() {
    assert!(account_walk(501, 501, b"/Users/sender").is_ok());
    for (uid, euid, home) in [
        (0, 0, &b"/var/root"[..]),
        (501, 0, b"/Users/sender"),
        (0, 501, b"/Users/sender"),
        (501, 502, b"/Users/sender"),
        (501, 501, b"Users/sender"),
        (501, 501, b""),
    ] {
        assert_eq!(
            account_walk(uid, euid, home).err(),
            Some(Invalid),
            "{uid} {euid} {home:?}"
        );
    }
}

#[test]
fn the_home_folder_comes_from_the_account_record_not_from_home() {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let home = account_home(uid).unwrap();
    assert!(home.starts_with(b"/"));
    if let Some(expected) = std::env::var_os("TEALE_TEST_ACCOUNT_HOME") {
        // The child, with HOME set to somewhere else.
        let elsewhere = std::env::var_os("HOME").unwrap();
        assert_ne!(elsewhere.as_bytes(), &home[..]);
        assert_eq!(expected.as_bytes(), &home[..]);
        return;
    }
    // SAFETY: getpwuid has no preconditions; its record is read at once,
    // and no other test calls it.
    let record = unsafe { libc::getpwuid(uid) };
    assert!(!record.is_null());
    // SAFETY: a record from getpwuid has a NUL-terminated pw_dir.
    let pw_dir = unsafe { std::ffi::CStr::from_ptr((*record).pw_dir) };
    assert_eq!(pw_dir.to_bytes(), &home[..]);
    let elsewhere = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "transcribe::tests::the_home_folder_comes_from_the_account_record_not_from_home",
            "--test-threads=1",
        ])
        .env("HOME", elsewhere.path())
        .env(
            "TEALE_TEST_ACCOUNT_HOME",
            std::ffi::OsStr::from_bytes(&home),
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{stdout}");
}
