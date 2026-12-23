use super::*;
use axum::{
    body::{to_bytes, Body, Bytes},
    http::HeaderValue,
    middleware,
    routing::post,
    Router,
};
use futures_util::{future, stream};
use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tower::ServiceExt;

pub(crate) const TEST_TOKEN: &str = "disposable-offline-audio-fixture";
const STARTUP_BUDGET: Duration = Duration::from_secs(120);
const PT_DIR: &str = "tests/fixtures/teale-audio";
const LONG_DIR: &str = PT_DIR;
const PT: [(&str, usize, &str); 3] = [
    (
        "pt-br-1.ogg",
        20800,
        "ff263ebe4a872115042a822d68fdb52ef533848bba9fb911e98c7758b431fb4d",
    ),
    (
        "pt-br-2.ogg",
        17886,
        "188646fe5110db8c57d7230d7a6f9364c67e529b1ed317c3298c1d7a4309cf07",
    ),
    (
        "pt-br-3.ogg",
        20369,
        "8116f41b36f1e1ce237163f1e60cbc960823c7689de38cbf20bd781dd32285fa",
    ),
];
const LONG: (&str, usize, &str) = (
    "synthetic-121.ogg",
    251953,
    "d39f0eeadc702e3c929a8fd15004617243c84d297a6bfa76ff85378d86d3f8c4",
);

fn fixture(dir: &str, (name, size, digest): (&str, usize, &str)) -> Bytes {
    let data =
        std::fs::read(std::path::Path::new(dir).join(name)).expect("missing synthetic fixture");
    assert!(
        data.len() == size && format!("{:x}", Sha256::digest(&data)) == digest,
        "fixture pin mismatch"
    );
    data.into()
}

#[derive(Default)]
struct Peer {
    mode: usize,
    calls: AtomicUsize,
    samples: AtomicUsize,
    active: AtomicUsize,
    started: Notify,
}

struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl AudioPeer for Peer {
    async fn transcribe(&self, w: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        assert!(w.task == TASK && w.model == MODEL && w.max_cost == 0);
        assert!(matches!(w.lifetime.has_changed(), Ok(false)));
        assert!(!w.pcm.is_empty() && w.pcm.len().is_multiple_of(2) && w.pcm.len() <= 960_000);
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.samples.fetch_add(w.pcm.len() / 2, Ordering::SeqCst);
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.active);
        self.started.notify_one();
        match self.mode {
            1 => future::pending().await,
            2 if index > 0 => Err(Failure::Unavailable),
            3 => Ok(Segment::NoSpeech),
            4 => Ok(Segment::Speech {
                text: String::from("x\u{202e}x"),
                language: "pt".into(),
            }),
            5 => Ok(Segment::Speech {
                text: "\u{ad}".repeat(8_384) + "x", // 16,769 bytes before cleaning
                language: "pt".into(),
            }),
            6 => Ok(Segment::Speech {
                text: "x".into(),
                language: "x1".into(),
            }),
            // The long note's first, a middle and its last (eighth) window.
            8 if matches!(index, 0 | 3 | 7) => Ok(Segment::NoSpeech),
            7 | 8 => Ok(Segment::Speech {
                text: format!("segment-{index}"),
                language: "pt".into(),
            }),
            // Alternating languages, from en (9) or from pt (10).
            9 | 10 => Ok(Segment::Speech {
                text: format!("segment-{index}"),
                language: ["pt", "en"][(index + self.mode) % 2].into(),
            }),
            11 => Ok(Segment::Speech {
                text: "\u{200b}".into(),
                language: "th".into(),
            }),
            _ => Ok(Segment::Speech {
                text: "Olá.".into(),
                language: "pt".into(),
            }),
        }
    }
}

fn setup(mode: usize) -> (Arc<AudioGrant>, Arc<Peer>, watch::Sender<()>) {
    let peer = Arc::new(Peer {
        mode,
        ..Peer::default()
    });
    let (sender, lifetime) = watch::channel(());
    let grant = Arc::new(AudioGrant {
        verifier: Sha256::digest(TEST_TOKEN).into(),
        scope: "audio-transcription".into(),
        task: TASK.into(),
        model: MODEL.into(),
        max_cost: 0,
        access: Access::Pilot(Instant::now() + Duration::from_secs(900)),
        lifetime,
        slot: Arc::new(Semaphore::new(1)),
        pilot_slot: None,
        peer: peer.clone(),
    });
    (grant, peer, sender)
}

fn request(grant: &Arc<AudioGrant>, length: usize, body: Body) -> Request {
    Request::builder()
        .uri(INFERENCE)
        .method("POST")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .header("teale-task", TASK)
        .header("teale-model", MODEL)
        .header("teale-max-cost", "0")
        .header("content-type", "audio/ogg")
        .header("content-length", length)
        .extension(AudioGrants(Arc::from([grant.clone()])))
        .body(body)
        .unwrap()
}

fn chunks(bytes: Bytes) -> Body {
    let pieces: Vec<_> = (0..bytes.len())
        .step_by(251)
        .map(|i| Ok::<_, io::Error>(bytes.slice(i..(i + 251).min(bytes.len()))))
        .collect();
    Body::from_stream(stream::iter(pieces))
}

async fn reaped(grant: &AudioGrant) {
    let permit = time::timeout(Duration::from_secs(10), grant.slot.acquire())
        .await
        .expect("decoder cleanup timed out")
        .unwrap();
    drop(permit);
    assert_eq!(grant.slot.available_permits(), 1);
}

async fn run(req: Request) -> (StatusCode, serde_json::Value) {
    async fn auth(mut req: Request, next: Next) -> Response {
        if let Err(failure) = admit(&mut req) {
            return failure.into_response();
        }
        next.run(req).await
    }
    let route = post(|Json(_): Json<serde_json::Value>| async { Json(json!({"legacy": true})) })
        .route_layer(middleware::from_fn(inference));
    let app = Router::new()
        .route(INFERENCE, route)
        .layer(middleware::from_fn(auth));
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

pub(crate) async fn post_short_note(grant: &Arc<AudioGrant>) -> (StatusCode, serde_json::Value) {
    let data = fixture(PT_DIR, PT[0]);
    run(request(grant, data.len(), chunks(data))).await
}

/// The pinned long note (eight speech windows) on `grant`'s Whisper route.
pub(crate) async fn post_long_note(grant: &Arc<AudioGrant>) -> (StatusCode, serde_json::Value) {
    let data = fixture(LONG_DIR, LONG);
    run(request(grant, data.len(), chunks(data))).await
}

pub(crate) const QWEN_TEST_TOKEN: &str = "disposable-offline-explicit-fixture";

pub(crate) async fn post_qwen_note(
    grants: &AudioGrants,
    long: bool,
) -> (StatusCode, serde_json::Value) {
    post_qwen_ogg(grants, fixture(PT_DIR, if long { LONG } else { PT[0] })).await
}

async fn post_qwen_ogg(grants: &AudioGrants, data: Bytes) -> (StatusCode, serde_json::Value) {
    use teale_protocol::audio::{QWEN_MODEL, QWEN_TASK};
    let req = Request::builder()
        .uri(INFERENCE)
        .method("POST")
        .header("authorization", format!("Bearer {QWEN_TEST_TOKEN}"))
        .header("teale-task", QWEN_TASK)
        .header("teale-model", QWEN_MODEL)
        .header("teale-language", "zh")
        .header("teale-max-cost", "0")
        .header("content-type", "audio/ogg")
        .header("content-length", data.len())
        .extension(grants.clone())
        .body(chunks(data))
        .unwrap();
    run(req).await
}

#[tokio::test]
async fn pinned_portuguese_ogg_reaches_inference_and_returns_one_free_result() {
    let (grant, peer, _sender) = setup(0);
    for (item, samples) in PT.into_iter().zip([117186, 101626, 115218]) {
        let before = peer.samples.load(Ordering::SeqCst);
        let bytes = fixture(PT_DIR, item);
        let (status, result) = run(request(&grant, bytes.len(), chunks(bytes))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            result == json!({"status":"ok", "text":"Olá.", "language":"pt", "cost":0}),
            "success contract mismatch"
        );
        // Independent 48 kHz end granule minus pre-skip, divided by three.
        assert_eq!(peer.samples.load(Ordering::SeqCst) - before, samples);
    }
    assert_eq!(peer.calls.load(Ordering::SeqCst), 3);
    assert_eq!(grant.slot.available_permits(), 1);
}

fn set_page_checksum(page: &mut [u8]) {
    page[22..26].fill(0);
    let mut crc = 0u32;
    for &byte in page.iter() {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c1_1db7 } else { 0 };
        }
    }
    page[22..26].copy_from_slice(&crc.to_le_bytes());
}

#[tokio::test]
async fn whatsapp_opus_without_eos_requires_a_complete_final_page_and_packet() {
    let (grant, peer, _sender) = setup(0);
    let mut note = fixture(PT_DIR, PT[0]).to_vec();
    let last = note.windows(4).rposition(|bytes| bytes == b"OggS").unwrap();
    assert_eq!(note[last + 5] & 4, 4);
    note[last + 5] &= !4;
    note[40..44].copy_from_slice(&48_000u32.to_le_bytes());
    set_page_checksum(&mut note[..47]);
    set_page_checksum(&mut note[last..]);

    let mut corrupt = note.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut unfinished = note.clone();
    let lace = last + 26 + usize::from(unfinished[last + 26]);
    unfinished.resize(unfinished.len() + 255 - usize::from(unfinished[lace]), 0);
    unfinished[lace] = 255;
    set_page_checksum(&mut unfinished[last..]);
    for bad in [
        corrupt,
        unfinished,
        note[..note.len() - 1].to_vec(),
        [&note[..], b"junk"].concat(),
        note.repeat(2),
    ] {
        let (status, _) = run(request(&grant, bad.len(), Body::from(bad))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    let (status, result) = run(request(&grant, note.len(), chunks(note.into()))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!({"status":"ok", "text":"Olá.", "language":"pt", "cost":0})
    );
    assert_eq!(peer.calls.load(Ordering::SeqCst), 1);
}

fn unread() -> Body {
    Body::from_stream(stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<Bytes, io::Error>>> { panic!("denied body polled") },
    ))
}

#[tokio::test]
async fn auth_and_framing_reject_before_polling_body() {
    let (grant, peer, _sender) = setup(0);
    for (key, value) in [
        ("authorization", "Bearer general"),
        ("teale-task", "chat"),
        ("teale-model", "other"),
        ("teale-max-cost", "1"),
        ("content-type", "audio/wav"),
        ("content-length", "67108865"),
        ("content-length", "+1"),
        ("content-length", "0"),
        ("transfer-encoding", "chunked"),
        ("content-encoding", "gzip"),
        ("x-api-key", "other"),
    ] {
        let mut req = request(&grant, 8, unread());
        req.headers_mut()
            .insert(key, HeaderValue::from_static(value));
        assert!(run(req).await.0.is_client_error());
    }
    for key in [
        "authorization",
        "teale-task",
        "teale-model",
        "teale-max-cost",
        "content-type",
        "content-length",
    ] {
        let mut req = request(&grant, 8, unread());
        let value = req.headers()[key].clone();
        req.headers_mut().append(key, value);
        assert!(run(req).await.0.is_client_error());
    }
    assert!(matches!(
        admit(&mut request(&grant, MAX_BODY, unread())),
        Ok(true)
    ));
    let mut disabled = request(&grant, 8, unread());
    disabled.extensions_mut().remove::<AudioGrants>();
    assert_eq!(run(disabled).await.0, StatusCode::FORBIDDEN);
    for key in ["authorization", "x-api-key"] {
        let val = if key == "authorization" {
            format!("Bearer {TEST_TOKEN}")
        } else {
            TEST_TOKEN.to_string()
        };
        let req = Request::builder()
            .uri(INFERENCE)
            .method("POST")
            .header(key, val)
            .header("content-type", "application/json")
            .extension(AudioGrants(Arc::from([grant.clone()])))
            .body(unread())
            .unwrap();
        assert_eq!(run(req).await.0, StatusCode::FORBIDDEN);
    }
    let legacy = Request::builder()
        .method("POST")
        .uri(INFERENCE)
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert!(run(legacy).await.1 == json!({"legacy":true}));
    let mut req = request(&grant, 8, unread());
    *req.uri_mut() = "/v1/responses".parse().unwrap();
    assert!(matches!(admit(&mut req), Err(Failure::Denied)));
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn private_requesters_are_independent_and_never_fall_back_to_chat() {
    let (mut first, first_peer, _first_lifetime) = setup(0);
    let (mut second, second_peer, _second_lifetime) = setup(0);
    let other = "separate-test-credential";
    Arc::get_mut(&mut first).unwrap().access = Access::Member(Arc::new(|| false));
    let member = Arc::get_mut(&mut second).unwrap();
    member.verifier = Sha256::digest(other).into();
    member.access = Access::Member(Arc::new(|| true));
    member.slot = first.slot.clone();
    let grants = AudioGrants(Arc::from([first.clone(), second.clone()]));
    let make = |token: &str, length, body| {
        let mut req = request(&first, length, body);
        req.extensions_mut().insert(grants.clone());
        req.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        req
    };
    for token in [TEST_TOKEN, "unknown", "separate-test-credential "] {
        assert_eq!(run(make(token, 1, unread())).await.0, StatusCode::FORBIDDEN);
    }
    for token in [TEST_TOKEN, other] {
        let mut chat = make(token, 1, unread());
        chat.headers_mut().remove("teale-task");
        chat.headers_mut().remove("teale-model");
        chat.headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        assert_eq!(run(chat).await.0, StatusCode::FORBIDDEN);
    }
    let mut paid = make(other, 1, unread());
    paid.headers_mut()
        .insert("teale-max-cost", HeaderValue::from_static("1"));
    assert_eq!(run(paid).await.0, StatusCode::PAYMENT_REQUIRED);
    let bytes = fixture(PT_DIR, PT[0]);
    let (status, response) = run(make(other, bytes.len(), chunks(bytes))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["cost"], 0);
    assert_eq!(first_peer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(second_peer.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn private_membership_revocation_cancels_in_flight_work() {
    let (mut grant, peer, _sender) = setup(1);
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let check = active.clone();
    Arc::get_mut(&mut grant).unwrap().access =
        Access::Member(Arc::new(move || check.load(Ordering::SeqCst)));
    let data = fixture(PT_DIR, PT[0]);
    let work = tokio::spawn(run(request(&grant, data.len(), chunks(data))));
    time::timeout(STARTUP_BUDGET, peer.started.notified())
        .await
        .unwrap();
    active.store(false, Ordering::SeqCst);
    let (status, _) = time::timeout(Duration::from_secs(5), work)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(peer.active.load(Ordering::SeqCst), 0);
    reaped(&grant).await;
    assert_eq!(
        run(request(&grant, 1, unread())).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn expired_wrong_scope_and_billed_grants_are_rejected() {
    for case in 0..5 {
        let (mut grant, peer, _sender) = setup(0);
        let record = Arc::get_mut(&mut grant).unwrap();
        match case {
            0 => record.access = Access::Pilot(Instant::now()),
            1 => record.task = "chat".into(),
            2 => record.model = "general".into(),
            3 => record.max_cost = 1,
            _ => record.scope = "general".into(),
        }
        let status = run(request(&grant, 1, Body::empty())).await.0;
        assert_eq!(
            status,
            if case == 3 {
                StatusCode::PAYMENT_REQUIRED
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn malformation_truncation_and_read_errors_never_dispatch() {
    let (grant, peer, _sender) = setup(0);
    let data = fixture(PT_DIR, PT[0]);
    let mut corrupt = data.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut chained = data.to_vec();
    chained.extend_from_slice(&data);
    for (length, body) in [
        (data.len() + 1, chunks(data.clone())),
        (data.len() - 1, chunks(data.clone())),
        (data.len() - 1, chunks(data.slice(..data.len() - 1))),
        (corrupt.len(), Body::from(corrupt)),
        (chained.len(), Body::from(chained)),
        (4, Body::from("OggS")),
        (
            8,
            Body::from_stream(stream::iter([Err::<Bytes, _>(io::Error::other(
                "unreadable",
            ))])),
        ),
    ] {
        let (status, result) = run(request(&grant, length, body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(result == json!({"error":"invalid_audio"}));
    }
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(grant.slot.available_permits(), 1);
}

#[tokio::test]
async fn revocation_during_upload_and_active_dispatch_releases_capacity() {
    for upload in [true, false] {
        let (grant, peer, sender) = setup(1);
        let data = fixture(PT_DIR, PT[0]);
        let polled = Arc::new(Notify::new());
        let notify = polled.clone();
        let body = if upload {
            Body::from_stream(stream::poll_fn(move |_| {
                notify.notify_one();
                std::task::Poll::Pending::<Option<Result<Bytes, io::Error>>>
            }))
        } else {
            chunks(data.clone())
        };
        let work = tokio::spawn(run(request(&grant, data.len(), body)));
        let active = if upload { &*polled } else { &peer.started };
        time::timeout(STARTUP_BUDGET, active.notified())
            .await
            .expect("work did not start");
        assert_eq!(
            run(request(&grant, 1, Body::empty())).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        sender.send(()).unwrap();
        let (status, result) = work.await.unwrap();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(result == json!({"error":"denied"}));
        assert_eq!(peer.active.load(Ordering::SeqCst), 0);
        reaped(&grant).await;
        assert_eq!(
            run(request(&grant, 1, Body::empty())).await.0,
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn caller_drop_cancels_peer_and_releases_capacity() {
    let (grant, peer, _sender) = setup(1);
    let data = fixture(PT_DIR, PT[0]);
    let work = tokio::spawn(run(request(&grant, data.len(), chunks(data))));
    time::timeout(STARTUP_BUDGET, peer.started.notified())
        .await
        .expect("peer did not start");
    work.abort();
    assert!(
        matches!(work.await, Err(error) if error.is_cancelled()),
        "handler was not cancelled"
    );
    assert_eq!(peer.active.load(Ordering::SeqCst), 0);
    reaped(&grant).await;
}

#[tokio::test]
async fn transport_eof_and_expiry_cancel_in_flight_work() {
    let (grant, peer, _sender) = setup(1);
    let data = fixture(PT_DIR, PT[0]);
    let (closed, caller) = watch::channel(());
    let mut req = request(&grant, data.len(), chunks(data));
    req.extensions_mut().insert(CallerGone(caller));
    let work = tokio::spawn(run(req));
    time::timeout(STARTUP_BUDGET, peer.started.notified())
        .await
        .expect("peer did not start");
    drop(closed);
    let (status, result) = work.await.unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(result == json!({"error":"unavailable"}));
    assert_eq!(peer.active.load(Ordering::SeqCst), 0);
    reaped(&grant).await;

    let (mut grant, peer, _sender) = setup(0);
    Arc::get_mut(&mut grant).unwrap().access =
        Access::Pilot(Instant::now() + Duration::from_millis(100));
    let pending = Body::from_stream(stream::pending::<Result<Bytes, io::Error>>());
    let (status, _) = time::timeout(Duration::from_secs(3), run(request(&grant, 1, pending)))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(grant.slot.available_permits(), 1);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn peer_errors_discard_partial_results_and_silence_is_typed() {
    for mode in 2..=6 {
        let (grant, peer, _sender) = setup(mode);
        let data = if mode == 2 {
            fixture(LONG_DIR, LONG)
        } else {
            fixture(PT_DIR, PT[0])
        };
        let (status, result) = run(request(&grant, data.len(), chunks(data))).await;
        let expected = match mode {
            3 => (
                StatusCode::OK,
                json!({"status":"no_speech","text":"","language":null,"cost":0}),
            ),
            4 => (
                StatusCode::OK,
                json!({"status":"ok","text":"xx","language":"pt","cost":0}),
            ),
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":"unavailable"}),
            ),
        };
        assert_eq!((status, result), expected);
        if mode == 2 {
            assert_eq!(peer.calls.load(Ordering::SeqCst), 2);
        }
        assert_eq!(grant.slot.available_permits(), 1);
    }
    assert!(!media::speech(&[0; 640]));
}

#[tokio::test]
async fn cleaned_empty_windows_use_no_language_or_note_bytes() {
    let (empty, _, _empty_sender) = setup(11);
    let (speech, _, _speech_sender) = setup(4);
    let tone = tone(200.0);
    let pcm = window(10, |frame, sample| {
        (frame + 1) as f64 * 400.0 * tone(frame, sample)
    });
    let mut note = Note::default();
    note.submit(&pcm, &empty, &empty.lifetime).await.unwrap();
    assert!(note.text.is_empty() && note.language.is_none());
    note.submit(&pcm, &speech, &speech.lifetime).await.unwrap();
    assert_eq!(note.language.as_deref(), Some("pt"));
    assert_eq!(note.text, "xx");

    // Leave room for exactly one separator and the two visible bytes.
    note.text = "x".repeat(MAX_TEXT - 3);
    note.submit(&pcm, &empty, &empty.lifetime).await.unwrap();
    note.submit(&pcm, &speech, &speech.lifetime).await.unwrap();
    note.submit(&pcm, &empty, &empty.lifetime).await.unwrap();
    assert_eq!(note.text.len(), MAX_TEXT);
    assert!(note.text.ends_with("x xx"));
    assert_eq!(note.language.as_deref(), Some("pt"));
    assert_eq!(
        note.submit(&pcm, &speech, &speech.lifetime).await,
        Err(Failure::Unavailable)
    );
    assert_eq!(note.text.len(), MAX_TEXT);
}

/// A Qwen supplier: window n (from 1) reads "第n段。" in zh. It keeps the
/// size of each window.
#[derive(Default)]
struct Mandarin(std::sync::Mutex<Vec<usize>>);

#[async_trait]
impl AudioPeer for Mandarin {
    async fn transcribe(&self, w: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        use teale_protocol::audio::{QWEN_MODEL, QWEN_TASK};
        assert!(w.task == QWEN_TASK && w.model == QWEN_MODEL && w.max_cost == 0);
        let mut windows = self.0.lock().unwrap();
        windows.push(w.pcm.len());
        Ok(Segment::Speech {
            text: format!("第{}段。", windows.len()),
            language: "zh".into(),
        })
    }
}

/// `setup` for the Qwen service, its bearer `QWEN_TEST_TOKEN`.
fn qwen_setup() -> (Arc<AudioGrant>, Arc<Mandarin>, watch::Sender<()>) {
    use teale_protocol::audio::{QWEN_MODEL, QWEN_TASK};
    let peer = Arc::new(Mandarin::default());
    let (sender, lifetime) = watch::channel(());
    let grant = Arc::new(AudioGrant {
        verifier: Sha256::digest(QWEN_TEST_TOKEN).into(),
        scope: "audio-transcription".into(),
        task: QWEN_TASK.into(),
        model: QWEN_MODEL.into(),
        max_cost: 0,
        access: Access::Pilot(Instant::now() + Duration::from_secs(900)),
        lifetime,
        slot: Arc::new(Semaphore::new(1)),
        pilot_slot: None,
        peer: peer.clone(),
    });
    (grant, peer, sender)
}

/// The first `samples` (48 kHz) of the pinned long note: its whole pages,
/// then the 20 ms packets of the next page that reach the end, on a last
/// page whose granule trims the rest, as its encoder ends the note.
fn long_note_prefix(samples: u64) -> Bytes {
    let data = fixture(LONG_DIR, LONG);
    let end = u64::from(u16::from_le_bytes([data[38], data[39]])) + samples;
    let (mut pos, mut granule) = (0, 0);
    loop {
        let laces = &data[pos + 27..pos + 27 + usize::from(data[pos + 26])];
        let body = pos + 27 + laces.len();
        let size: usize = laces.iter().map(|&n| usize::from(n)).sum();
        let page_end = u64::from_le_bytes(data[pos + 6..pos + 14].try_into().unwrap());
        if page_end < end {
            (pos, granule) = (body + size, page_end);
            continue;
        }
        let (mut kept, mut bytes, mut packets) = (0, 0, 0);
        while packets < (end - granule).div_ceil(960) {
            bytes += usize::from(laces[kept]);
            packets += u64::from(laces[kept] < 255);
            kept += 1;
        }
        let mut note = data[..pos + 27].to_vec();
        note[pos + 5] |= 4;
        note[pos + 6..pos + 14].copy_from_slice(&end.to_le_bytes());
        note[pos + 26] = kept as u8;
        note.extend_from_slice(&laces[..kept]);
        note.extend_from_slice(&data[body..body + bytes]);
        set_page_checksum(&mut note[pos..]);
        return note.into();
    }
}

#[tokio::test]
async fn a_31_12_s_mandarin_note_is_joined_without_a_space_and_a_v1_note_with_one() {
    // 31.12 s: windows of 15.12 s, ending in a pause, and 16.00 s.
    let note = long_note_prefix(1_493_760);
    let (grant, peer, _sender) = qwen_setup();
    let (status, result) = post_qwen_ogg(&AudioGrants(Arc::from([grant])), note.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!({"status":"ok","text":"第1段。第2段。","language":"zh","cost":0})
    );
    assert_eq!(*peer.0.lock().unwrap(), [483_840, 512_000]);
    let (grant, peer, _sender) = setup(7);
    let (status, result) = run(request(&grant, note.len(), chunks(note))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!({"status":"ok","text":"segment-0 segment-1","language":"pt","cost":0})
    );
    assert_eq!(peer.samples.load(Ordering::SeqCst), 497_920);
    reaped(&grant).await;
}

#[tokio::test]
async fn the_note_length_limit_counts_a_separator_for_v1_and_none_for_mandarin() {
    let tone = tone(200.0);
    let pcm = window(10, |frame, sample| {
        (frame + 1) as f64 * 400.0 * tone(frame, sample)
    });
    let (v1, _, _v1_sender) = setup(0);
    let (qwen, _, _qwen_sender) = qwen_setup();
    for (grant, joined) in [(&v1, "x Olá."), (&qwen, "x第1段。")] {
        // Room for exactly one window and its separator, then one byte less.
        let room = joined.len() - 1;
        let mut note = Note {
            text: "x".repeat(MAX_TEXT - room),
            ..Default::default()
        };
        note.submit(&pcm, grant, &grant.lifetime).await.unwrap();
        assert!(note.text.len() == MAX_TEXT && note.text.ends_with(joined));
        note.text = "x".repeat(MAX_TEXT - room + 1);
        assert_eq!(
            note.submit(&pcm, grant, &grant.lifetime).await,
            Err(Failure::Unavailable)
        );
        assert_eq!(note.text.len(), MAX_TEXT - room + 1);
    }
}

#[tokio::test]
async fn peer_no_speech_is_skipped_wherever_it_falls() {
    let (grant, peer, _sender) = setup(8);
    let data = fixture(LONG_DIR, LONG);
    let (status, result) = run(request(&grant, data.len(), chunks(data.clone()))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 8);
    let text = [1, 2, 4, 5, 6].map(|i| format!("segment-{i}")).join(" ");
    assert!(result == json!({"status":"ok","text":text,"language":"pt","cost":0}));
    reaped(&grant).await;
    let (grant, peer, _sender) = setup(3);
    let (status, result) = run(request(&grant, data.len(), chunks(data))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 8);
    assert!(result == json!({"status":"no_speech","text":"","language":null,"cost":0}));
    reaped(&grant).await;
}

#[tokio::test]
async fn a_later_window_in_the_other_language_keeps_the_first() {
    for (mode, first) in [(9, "en"), (10, "pt")] {
        let (grant, peer, _sender) = setup(mode);
        let data = fixture(LONG_DIR, LONG);
        let (status, result) = run(request(&grant, data.len(), chunks(data))).await;
        assert_eq!(status, StatusCode::OK);
        let count = peer.calls.load(Ordering::SeqCst);
        assert_eq!(count, 8);
        let text: Vec<_> = (0..count).map(|i| format!("segment-{i}")).collect();
        assert!(
            result == json!({"status":"ok","text":text.join(" "),"language":first,"cost":0}),
            "{mode}"
        );
        reaped(&grant).await;
    }
}

// Synthetic 16 kHz windows: `sample(f, n)` is sample n (0..320) of 20 ms frame f.
fn window(frames: usize, sample: impl Fn(usize, usize) -> f64) -> Vec<u8> {
    (0..frames * 320)
        .flat_map(|i| (sample(i / 320, i % 320) as i16).to_le_bytes())
        .collect()
}

// Deterministic white noise in [-1, 1).
fn hiss(seed: u64) -> impl Fn(usize, usize) -> f64 {
    move |f, n| {
        let mut x = (seed << 32 | (f * 320 + n) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (x ^ (x >> 31)) as f64 / 2f64.powi(63) - 1.0
    }
}

fn tone(hz: f64) -> impl Fn(usize, usize) -> f64 {
    move |f, n| (std::f64::consts::TAU * hz * (f * 320 + n) as f64 / 16_000.0).sin()
}

/// Run decoded synthetic windows through the speech screen and the real note accumulator.
pub(crate) async fn submit_windows(
    grant: &AudioGrant,
    lifetime: &watch::Receiver<()>,
    voiced: &[bool],
) -> Result<(String, Option<String>), Failure> {
    let tone = tone(200.0);
    let mut note = Note::default();
    for &speech in voiced {
        let pcm = window(10, |f, n| {
            let level = if f < 5 { 800.0 } else { 3200.0 };
            if speech {
                level * tone(f, n)
            } else {
                0.0
            }
        });
        assert_eq!(media::speech(&pcm), speech);
        note.submit(&pcm, grant, lifetime).await?;
    }
    Ok((note.text, note.language))
}

// One window per branch of the old screen, with its verdict now: true goes
// to the model, false is skipped. The old verdict is in each comment.
fn screen_cases() -> Vec<(&'static str, Vec<u8>, bool)> {
    let (noise, hum, high) = (hiss(1), tone(200.0), tone(600.0));
    let syllable = |f: usize| 300.0 + 3000.0 * (std::f64::consts::PI * f as f64 / 10.0).sin().abs();
    let swell = |f: usize| {
        if (f / 5).is_multiple_of(2) {
            2000.0
        } else {
            3200.0
        }
    };
    let drift = [2000.0, 2400.0, 3200.0, 2800.0, 2600.0];
    vec![
        // Skipped before and now: silence, steady and slowly drifting noise.
        ("silence", window(50, |_, _| 0.0), false),
        (
            "steady noise",
            window(50, |f, n| 3000.0 * noise(f, n)),
            false,
        ),
        (
            "drifting noise",
            window(50, |f, n| drift[f % 5] * noise(f, n)),
            false,
        ),
        // Refused before (fewer than 8 active frames); skipped now.
        (
            "140 ms blip",
            window(50, |f, n| {
                if (20..27).contains(&f) {
                    3000.0 * noise(f, n)
                } else {
                    0.0
                }
            }),
            false,
        ),
        // Refused before (modulation under 1.8, not the steady case).
        (
            "hum and hiss",
            window(50, |f, n| {
                if f.is_multiple_of(2) {
                    2500.0 * hum(f, n)
                } else {
                    3000.0 * noise(f, n)
                }
            }),
            true,
        ),
        (
            "swelling hum",
            window(50, |f, n| swell(f) * hum(f, n)),
            true,
        ),
        (
            "swelling noise",
            window(50, |f, n| swell(f) * noise(f, n)),
            true,
        ),
        // Refused before (too few voiced frames): none, and 5 of the 50
        // sampled frames (every second one) as in a real phone note.
        (
            "whisper",
            window(100, |f, n| syllable(f) * noise(f, n)),
            true,
        ),
        (
            "mostly unvoiced",
            window(100, |f, n| {
                syllable(f) * if f % 20 == 4 { hum(f, n) } else { noise(f, n) }
            }),
            true,
        ),
        // Refused before (narrow crossings).
        (
            "syllabic hum",
            window(100, |f, n| syllable(f) * hum(f, n)),
            true,
        ),
        // Speech before and now.
        (
            "voiced syllables",
            window(100, |f, n| {
                syllable(f)
                    * if (f / 10).is_multiple_of(2) {
                        hum(f, n)
                    } else {
                        high(f, n)
                    }
            }),
            true,
        ),
    ]
}

// Noise, tones and mixes under many levels, lengths and envelopes.
fn sweep() -> impl Iterator<Item = Vec<u8>> {
    let sources = [0.0, 90.0, 150.0, 300.0, 1000.0, 4000.0];
    let shapes = 0..6;
    let product = sources.into_iter().flat_map(move |hz| {
        shapes
            .clone()
            .flat_map(move |shape| [6, 12, 40].map(move |frames| (hz, shape, frames)))
    });
    product.flat_map(|(hz, shape, frames)| {
        [40.0, 400.0, 4000.0, 30000.0].map(move |level| {
            let (noise, pitch) = (hiss(frames as u64), tone(hz));
            window(frames, move |f, n| {
                let source = if hz == 0.0 || (shape == 5 && f.is_multiple_of(3)) {
                    noise(f, n)
                } else {
                    pitch(f, n)
                };
                let envelope = match shape {
                    0 => 1.0,
                    1 => [1.0, 1.25, 1.5][f % 3],
                    2 => 1.0 + (f / 4 % 2) as f64,
                    3 => 0.1 + (std::f64::consts::PI * f as f64 / 7.0).sin().abs(),
                    4 => f64::from(u8::from(f % 9 < 2)),
                    _ => 0.2 + (f % 5) as f64 / 4.0,
                };
                level * envelope * source
            })
        })
    })
}

#[tokio::test]
async fn old_screen_refusals_now_reach_the_model_or_are_skipped() {
    let (grant, peer, _sender) = setup(0);
    let (_alive, lifetime) = watch::channel(());
    let mut dispatched = 0;
    for (name, pcm, verdict) in screen_cases() {
        assert_eq!(media::speech(&pcm), verdict, "{name}");
        let mut note = Note::default();
        assert!(note.submit(&pcm, &grant, &lifetime).await.is_ok(), "{name}");
        dispatched += usize::from(verdict);
        assert_eq!(peer.calls.load(Ordering::SeqCst), dispatched, "{name}");
        assert_eq!(note.language.is_some(), verdict, "{name}");
    }
}

#[tokio::test]
async fn speech_screen_never_refuses_a_window() {
    let (grant, peer, _sender) = setup(0);
    let (_alive, lifetime) = watch::channel(());
    let (mut windows, mut dispatched) = (0, 0);
    for pcm in sweep() {
        let mut note = Note::default();
        assert!(note.submit(&pcm, &grant, &lifetime).await.is_ok());
        dispatched += usize::from(media::speech(&pcm));
        windows += 1;
        assert_eq!(peer.calls.load(Ordering::SeqCst), dispatched);
    }
    assert_eq!(windows, 432);
    assert!(dispatched > 0 && dispatched < windows);
}

#[tokio::test]
async fn speech_just_past_a_window_boundary_keeps_every_sample() {
    let (grant, peer, _sender) = setup(7);
    let sample = std::process::Command::new("/usr/bin/ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(std::path::Path::new(LONG_DIR).join(LONG.0))
        .args(["-t", "16.08", "-c:a", "copy", "-f", "ogg", "pipe:1"])
        .output()
        .unwrap();
    assert!(sample.status.success());
    let data = Bytes::from(sample.stdout);
    let last = data.windows(4).rposition(|bytes| bytes == b"OggS").unwrap();
    let end = u64::from_le_bytes(data[last + 6..last + 14].try_into().unwrap());
    let skip = u16::from_le_bytes(data[38..40].try_into().unwrap());
    let samples = (end as usize - usize::from(skip)).div_ceil(3);
    assert!((256_001..258_560).contains(&samples));
    let (status, result) = run(request(&grant, data.len(), chunks(data))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 2);
    assert_eq!(peer.samples.load(Ordering::SeqCst), samples);
    assert_eq!(result["text"], "segment-0 segment-1");
    assert_eq!(result["cost"], 0);
    reaped(&grant).await;
}

#[tokio::test]
async fn long_note_aggregates_every_admitted_window_in_order() {
    let (grant, peer, _sender) = setup(7);
    let data = fixture(LONG_DIR, LONG);
    let (status, result) = run(request(&grant, data.len(), chunks(data))).await;
    assert_eq!(status, StatusCode::OK);
    let count = peer.calls.load(Ordering::SeqCst);
    assert_eq!(count, 8);
    assert_eq!(peer.samples.load(Ordering::SeqCst), 1_936_000);
    let ordered: Vec<_> = (0..count).map(|i| format!("segment-{i}")).collect();
    assert!(result == json!({"status":"ok","text":ordered.join(" "),"language":"pt","cost":0}));
    reaped(&grant).await;
}

// Voiced syllables of two tones, with pauses: each `(first frame, frames,
// level)` is hiss at that level, or silence at 0.
fn syllables(frames: usize, pauses: &[(usize, usize, f64)]) -> Vec<u8> {
    let mut quiet = vec![None; frames];
    for &(first, length, level) in pauses {
        quiet[first.min(frames)..(first + length).min(frames)].fill(Some(level));
    }
    let noise = hiss(3);
    window(frames, |f, n| match quiet[f] {
        Some(level) => level * noise(f, n),
        None => {
            let level = 1200.0 + 2400.0 * (std::f64::consts::PI * f as f64 / 10.0).sin().abs();
            level * tone([200.0, 600.0][f / 10 % 2])(f, n)
        }
    })
}

// A 200 Hz tone whose 20 ms frames are all alike, so every place is as quiet.
fn steady(frames: usize) -> Vec<u8> {
    window(frames, |_, n| {
        3000.0 * (std::f64::consts::TAU * 200.0 * n as f64 / 16_000.0).sin()
    })
}

// Byte offset of the boundary before 20 ms frame `f`.
fn at(f: usize) -> usize {
    f * 640
}

#[test]
fn a_full_buffer_ends_its_window_in_the_quietest_pause_between_10_and_16_s() {
    // 24 s. Silence at 8.1 s and 16.5 s is out of reach; of the two pauses
    // within it the quieter wins, though it is the earlier.
    let pauses = [
        (400, 10, 0.0),
        (640, 10, 30.0),
        (740, 10, 40.0),
        (820, 10, 0.0),
    ];
    assert_eq!(media::cut(&syllables(1200, &pauses)), at(645));
    // A pause anywhere in reach, 10.00 and 16.00 s included.
    for middle in [500, 501, 620, 799, 800] {
        let pcm = syllables(1200, &[(middle - 5, 10, 0.0)]);
        assert_eq!(media::cut(&pcm), at(middle), "{middle}");
    }
    // Without a pause the cut falls in the sound, at its quietest 200 ms.
    let pcm = syllables(1200, &[]);
    let end = media::cut(&pcm);
    assert!((at(500)..=at(800)).contains(&end) && end.is_multiple_of(640));
}

#[test]
fn equally_quiet_places_end_a_full_buffer_window_at_the_latest() {
    let pauses = [(540, 10, 0.0), (700, 10, 0.0)];
    assert_eq!(media::cut(&syllables(1200, &pauses)), at(705));
    // A silence of 8 s: its latest 200 ms in reach.
    assert_eq!(media::cut(&syllables(1200, &[(600, 400, 0.0)])), at(800));
    // Steady sound and pure silence end at 16.00 s, where the fixed cut was.
    assert_eq!(media::cut(&steady(1200)), at(800));
    assert_eq!(media::cut(&window(1200, |_, _| 0.0)), at(800));
}

#[test]
fn a_last_part_over_16_s_is_split_in_its_quietest_pause_within_4_s_of_its_middle() {
    // 20 s (reach 6 to 14 s): silence at 5.1 s is out of reach.
    let pauses = [(250, 10, 0.0), (350, 10, 20.0), (600, 10, 60.0)];
    assert_eq!(media::cut(&syllables(1000, &pauses)), at(355));
    // 23 s (reach 7.5 to 15.5 s): silence at 15.7 s is out of reach, the
    // faint pause at 15.4 s is in it; both windows are at most 16 s.
    let pcm = syllables(1150, &[(780, 10, 0.0), (765, 10, 40.0)]);
    assert_eq!(media::cut(&pcm), at(770));
    // The first and last places in reach of 16.02 s (4.01 to 12.01 s) and
    // of 23.98 s (7.99 to 15.99 s).
    assert_eq!(media::cut(&syllables(801, &[(196, 10, 0.0)])), at(201));
    assert_eq!(media::cut(&syllables(801, &[(595, 10, 0.0)])), at(600));
    assert_eq!(media::cut(&syllables(1199, &[(395, 10, 0.0)])), at(400));
    assert_eq!(media::cut(&syllables(1199, &[(794, 10, 0.0)])), at(799));
}

#[test]
fn equally_quiet_places_split_a_last_part_nearest_its_middle_then_at_the_later() {
    // 20 s, middle 10 s: of silences 2 s either side the later, and a
    // silence 1 s away before one 2.5 s away.
    let pauses = [(395, 10, 0.0), (595, 10, 0.0)];
    assert_eq!(media::cut(&syllables(1000, &pauses)), at(600));
    let pauses = [(370, 10, 0.0), (545, 10, 0.0)];
    assert_eq!(media::cut(&syllables(1000, &pauses)), at(550));
    // Steady sound and pure silence: at the middle.
    assert_eq!(media::cut(&steady(1000)), at(500));
    assert_eq!(media::cut(&window(1000, |_, _| 0.0)), at(500));
    // 20.02 s: its middle 10.01 s lies between two frame boundaries.
    assert_eq!(media::cut(&steady(1001)), at(501));
    assert_eq!(media::cut(&window(1001, |_, _| 0.0)), at(501));
}

// The stdout of ffmpeg run with `before` its input, `input` on stdin, then
// `after`.
fn ffmpeg(input: &[u8], before: &[&str], after: &[&str]) -> Vec<u8> {
    use std::io::Write;
    let mut child = std::process::Command::new("/usr/bin/ffmpeg")
        .args(["-nostdin", "-v", "error"])
        .args(before)
        .args(["-i", "pipe:0"])
        .args(after)
        .arg("pipe:1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    writer.join().unwrap().unwrap();
    output.stdout
}

// Generated 16 kHz audio as a phone sends it (Ogg Opus at 24 kbit/s), and
// every sample of that note as the gateway decodes it.
fn encoded(pcm: &[u8]) -> (Bytes, Vec<u8>) {
    let raw = ["-f", "s16le", "-ar", "16000", "-ac", "1"];
    let ogg = ffmpeg(pcm, &raw, &["-c:a", "libopus", "-b:a", "24k", "-f", "ogg"]);
    let decoded = ffmpeg(&ogg, &[], &["-ac", "1", "-ar", "16000", "-f", "s16le"]);
    (ogg.into(), decoded)
}

/// A generated note as sent and as decoded, and the windows a recording
/// peer was asked when it was posted in 251-byte chunks.
struct Posted {
    ogg: Bytes,
    decoded: Vec<u8>,
    windows: Vec<Vec<u8>>,
}

// Notes of 15.98 s to 125 s with pauses of every length and level at
// irregular places, and one of 40 s without a pause, each posted once.
async fn layouts() -> &'static [Posted] {
    static LAYOUTS: tokio::sync::OnceCell<Vec<Posted>> = tokio::sync::OnceCell::const_new();
    let post = || async {
        let lengths = [799, 800, 801, 1199, 1200, 1201, 1600, 2000, 6250];
        let mut notes: Vec<_> = (0..lengths.len())
            .map(|seed| {
                let draw = hiss(100 + seed as u64);
                let unit = |i: usize| (draw(i, 0) + 1.0) / 2.0;
                let mut pauses: Vec<(usize, usize, f64)> = vec![];
                let mut start = 0;
                while start < lengths[seed] {
                    let i = 3 * pauses.len();
                    start += 100 + (250.0 * unit(i)) as usize;
                    let level = [0.0, 10.0, 50.0, 200.0][(4.0 * unit(i + 2)) as usize];
                    pauses.push((start, 5 + (25.0 * unit(i + 1)) as usize, level));
                }
                syllables(lengths[seed], &pauses)
            })
            .collect();
        notes.push(syllables(2000, &[]));
        let mut posted = vec![];
        for pcm in notes {
            let (ogg, decoded) = encoded(&pcm);
            let windows = windows_of(&ogg, chunks).await;
            posted.push(Posted {
                ogg,
                decoded,
                windows,
            });
        }
        posted
    };
    LAYOUTS.get_or_init(post).await
}

/// Keeps every window it is asked; window n reads "segment-n".
#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<Vec<u8>>>);

#[async_trait]
impl AudioPeer for Recorder {
    async fn transcribe(&self, w: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        let mut windows = self.0.lock().unwrap();
        windows.push(w.pcm.to_vec());
        Ok(Segment::Speech {
            text: format!("segment-{}", windows.len() - 1),
            language: "pt".into(),
        })
    }
}

/// `setup` for any peer.
fn grant_for(peer: Arc<dyn AudioPeer>) -> (Arc<AudioGrant>, watch::Sender<()>) {
    let (sender, lifetime) = watch::channel(());
    let grant = Arc::new(AudioGrant {
        verifier: Sha256::digest(TEST_TOKEN).into(),
        scope: "audio-transcription".into(),
        task: TASK.into(),
        model: MODEL.into(),
        max_cost: 0,
        access: Access::Pilot(Instant::now() + Duration::from_secs(900)),
        lifetime,
        slot: Arc::new(Semaphore::new(1)),
        pilot_slot: None,
        peer,
    });
    (grant, sender)
}

// The windows a recording peer is asked when `ogg` is posted as `body`.
async fn windows_of(ogg: &Bytes, body: fn(Bytes) -> Body) -> Vec<Vec<u8>> {
    let peer = Arc::new(Recorder::default());
    let (grant, _sender) = grant_for(peer.clone());
    let (status, result) = run(request(&grant, ogg.len(), body(ogg.clone()))).await;
    assert_eq!(status, StatusCode::OK);
    let windows = std::mem::take(&mut *peer.0.lock().unwrap());
    let ordered: Vec<_> = (0..windows.len()).map(|i| format!("segment-{i}")).collect();
    assert_eq!(result["text"], ordered.join(" "));
    reaped(&grant).await;
    windows
}

#[tokio::test]
async fn every_decoded_sample_is_in_exactly_one_window_in_order() {
    for note in layouts().await {
        let bytes = note.decoded.len();
        assert!(note.windows.concat() == note.decoded, "{bytes} bytes");
    }
}

#[tokio::test]
async fn no_window_is_longer_than_16_s() {
    for note in layouts().await {
        let longest = note.windows.iter().map(Vec::len).max().unwrap();
        assert!(
            longest <= 512_000,
            "{longest} of {} bytes",
            note.decoded.len()
        );
    }
}

#[tokio::test]
async fn every_cut_is_on_a_whole_sample() {
    for note in layouts().await {
        let mut end = 0;
        for window in &note.windows {
            end += window.len();
            assert!(end.is_multiple_of(2), "{} bytes", note.decoded.len());
        }
    }
}

#[tokio::test]
async fn the_same_audio_is_cut_the_same_way_every_time() {
    // Posted again, as one body instead of 251-byte chunks.
    for note in layouts().await {
        let again = windows_of(&note.ogg, Body::from).await;
        assert!(again == note.windows, "{} bytes", note.decoded.len());
    }
}

#[tokio::test]
async fn a_note_of_16_s_or_less_is_one_window_of_every_sample() {
    let notes = layouts().await.iter();
    let short: Vec<_> = notes.filter(|note| note.decoded.len() <= 512_000).collect();
    assert_eq!(short.len(), 2);
    for note in short {
        assert!(note.windows == [note.decoded.clone()]);
    }
    for ogg in PT.map(|pin| fixture(PT_DIR, pin)) {
        let decoded = ffmpeg(&ogg, &[], &["-ac", "1", "-ar", "16000", "-f", "s16le"]);
        assert!(decoded.len() <= 512_000);
        assert!(windows_of(&ogg, chunks).await == [decoded]);
    }
}

// The real note of ten read sentences (75.18 s, pt) cut in its pauses: each
// part's samples and what the Mac answered for that part alone. The
// sentences are from Google FLEURS (pt_br test split, CC BY 4.0).
const TEN_SENTENCES: [(usize, &str); 5] = [
    (
        240_640,
        "O gabinete do governador afirmou que 19 dos feridos eram agentes policiais. \
         Leões são os felinos mais sociais, vivendo em grandes grupos chamados de alcateias.",
    ),
    (
        242_880,
        "Só podemos imaginar o que o teclado irá se tornar quando algo mais novo surgir. \
         Dois anos após o fim da guerra, os ex-aliados eram agora inimigos e a Guerra Fria \
         começou.",
    ),
    (
        222_400,
        "Após o acidente, Gibson foi movido para um hospital, mas morreu pouco tempo depois. \
         Desse modo, é provável que uma nota foi simplesmente adicionada como rótulo.",
    ),
    (
        254_400,
        "Posteriormente, ele foi transferido para o Ardenbrookes Hospital em Cambridge. \
         Não danificar o lugar manchando ou rachando as construções com pichações.",
    ),
    (
        242_560,
        "Esta é uma maneira importante de distinguir entre alguns verbos e objetos. \
         Muitas pessoas não pensam neles como dinossauros porque têm penas e podem voar.",
    ),
];

/// A Mac that answers part n as the real Mac answered the real part n, only
/// for a part of exactly that length.
#[derive(Default)]
struct Replayed(AtomicUsize);

#[async_trait]
impl AudioPeer for Replayed {
    async fn transcribe(&self, w: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        let index = self.0.fetch_add(1, Ordering::SeqCst);
        let samples = w.pcm.len() / 2;
        let text = match TEN_SENTENCES.get(index) {
            Some(&(length, text)) if length == samples => text.into(),
            _ => format!("[part {index}: {samples} samples]"),
        };
        Ok(Segment::Speech {
            text,
            language: "pt".into(),
        })
    }
}

#[tokio::test]
async fn a_75_s_note_cut_in_its_pauses_keeps_all_ten_sentences_once_in_order() {
    // Faint pauses where the real note's parts end: 15.04, 30.22, 44.12, 60.02 s.
    let pauses = [747, 1506, 2201, 2996].map(|first| (first, 10, 40.0));
    let (ogg, decoded) = encoded(&syllables(3759, &pauses));
    assert_eq!(decoded.len(), 2 * 1_202_880);
    let peer = Arc::new(Replayed::default());
    let (grant, _sender) = grant_for(peer.clone());
    let (status, result) = run(request(&grant, ogg.len(), chunks(ogg))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["language"], "pt");
    let text = result["text"].as_str().unwrap();
    let words = text.to_lowercase().replace([',', '.'], "");
    // As read, but for the Mac's spelling of one name ("Addenbrooke's").
    let sentences = [
        "o gabinete do governador afirmou que 19 dos feridos eram agentes policiais",
        "leões são os felinos mais sociais vivendo em grandes grupos chamados de alcateias",
        "só podemos imaginar o que o teclado irá se tornar quando algo mais novo surgir",
        "dois anos após o fim da guerra os ex-aliados eram agora inimigos e a guerra fria começou",
        "após o acidente gibson foi movido para um hospital mas morreu pouco tempo depois",
        "desse modo é provável que uma nota foi simplesmente adicionada como rótulo",
        "posteriormente ele foi transferido para o ardenbrookes hospital em cambridge",
        "não danificar o lugar manchando ou rachando as construções com pichações",
        "esta é uma maneira importante de distinguir entre alguns verbos e objetos",
        "muitas pessoas não pensam neles como dinossauros porque têm penas e podem voar",
    ];
    let mut from = 0;
    for sentence in sentences {
        assert_eq!(
            words.matches(sentence).count(),
            1,
            "{sentence:?} in {text:?}"
        );
        let found = words.find(sentence).unwrap();
        assert!(found >= from, "{sentence:?} out of order in {text:?}");
        from = found + sentence.len();
    }
    assert_eq!(peer.0.load(Ordering::SeqCst), 5);
    reaped(&grant).await;
}

#[tokio::test]
async fn audio_pool_rejects_excess_pilot_and_member_notes_before_reading_the_body() {
    let (mut pilot, _, _pilot_live) = setup(0);
    let (mut member, _, _member_live) = setup(0);
    let aggregate = Arc::new(Semaphore::new(2));
    let pilot_limit = Arc::new(Semaphore::new(1));
    let record = Arc::get_mut(&mut pilot).unwrap();
    record.slot = aggregate.clone();
    record.pilot_slot = Some(pilot_limit.clone());
    let record = Arc::get_mut(&mut member).unwrap();
    record.slot = aggregate.clone();
    record.access = Access::Member(Arc::new(|| true));

    let pending_note = |grant: &Arc<AudioGrant>| {
        let polled = Arc::new(Notify::new());
        let signal = polled.clone();
        let body = Body::from_stream(stream::poll_fn(move |_| {
            signal.notify_one();
            std::task::Poll::Pending::<Option<Result<Bytes, io::Error>>>
        }));
        (tokio::spawn(run(request(grant, 1, body))), polled)
    };
    let (first, started) = pending_note(&pilot);
    time::timeout(STARTUP_BUDGET, started.notified())
        .await
        .unwrap();
    assert_eq!(
        run(request(&pilot, 1, unread())).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(aggregate.available_permits(), 1);
    let (second, started) = pending_note(&member);
    time::timeout(STARTUP_BUDGET, started.notified())
        .await
        .unwrap();
    // A member's note too large to wait is refused before its body is read;
    // a small one reads its upload and waits its turn.
    assert_eq!(
        run(request(&member, LINE_BODY + 1, unread())).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (third, started) = pending_note(&member);
    time::timeout(STARTUP_BUDGET, started.notified())
        .await
        .unwrap();
    first.abort();
    second.abort();
    third.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert!(second.await.unwrap_err().is_cancelled());
    assert!(third.await.unwrap_err().is_cancelled());
    assert_eq!(aggregate.available_permits(), 2);
    assert_eq!(pilot_limit.available_permits(), 1);
}

#[tokio::test]
async fn admission_binds_requester_grant_to_exact_model_and_language() {
    use teale_protocol::audio::{QWEN_MODEL, QWEN_TASK};
    for explicit_grant in [false, true] {
        let (mut grant, _, alive) = setup(0);
        if explicit_grant {
            let policy = Arc::get_mut(&mut grant).unwrap();
            policy.task = QWEN_TASK.into();
            policy.model = QWEN_MODEL.into();
        }
        for (task, model, languages, explicit_request) in [
            (TASK, MODEL, vec![], Some(false)),
            (QWEN_TASK, QWEN_MODEL, vec!["zh"], Some(true)),
            (TASK, QWEN_MODEL, vec!["zh"], None),
            (QWEN_TASK, MODEL, vec!["zh"], None),
            (TASK, MODEL, vec!["zh"], None),
            (QWEN_TASK, QWEN_MODEL, vec![], None),
            (QWEN_TASK, QWEN_MODEL, vec!["auto"], None),
            (QWEN_TASK, QWEN_MODEL, vec!["zh", "zh"], None),
        ] {
            let mut req = request(&grant, 2, Body::empty());
            let headers = req.headers_mut();
            headers.insert("teale-task", HeaderValue::from_static(task));
            headers.insert("teale-model", HeaderValue::from_static(model));
            for value in languages {
                headers.append("teale-language", HeaderValue::from_static(value));
            }
            let expected = explicit_request == Some(explicit_grant);
            assert_eq!(
                admit(&mut req),
                if expected {
                    Ok(true)
                } else {
                    Err(Failure::Denied)
                }
            );
            assert_eq!(req.extensions().get::<Permit>().is_some(), expected);
        }
        drop(alive);
        assert_eq!(grant.check(), Err(Failure::Denied));
    }
}

/// Each window's segment and engine, in order: a note's scripted peer.
struct Scripted(std::sync::Mutex<std::collections::VecDeque<(Segment, Option<Engine>)>>);

#[async_trait]
impl AudioPeer for Scripted {
    async fn transcribe(&self, w: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        self.answer(w).await.map(|(segment, _)| segment)
    }

    async fn answer(&self, _: AdmittedPcm<'_>) -> Result<(Segment, Option<Engine>), Failure> {
        Ok(self.0.lock().unwrap().pop_front().unwrap())
    }
}

#[tokio::test]
async fn a_note_that_asks_qwen_first_joins_by_script_whichever_engine_answered() {
    use teale_protocol::audio::{QWEN_MODEL, QWEN_TASK};
    let join = |first: &str, second: &str, engine: Option<Engine>, explicit: bool| {
        let windows = [first, second].map(|text| {
            let segment = Segment::Speech {
                text: text.into(),
                language: "zh".into(),
            };
            (segment, engine)
        });
        let (_sender, lifetime) = watch::channel(());
        let grant = AudioGrant {
            verifier: [1; 32],
            scope: "audio-transcription".into(),
            task: if explicit { QWEN_TASK } else { TASK }.into(),
            model: if explicit { QWEN_MODEL } else { MODEL }.into(),
            max_cost: 0,
            access: Access::Pilot(Instant::now() + Duration::from_secs(900)),
            lifetime: lifetime.clone(),
            slot: Arc::new(Semaphore::new(1)),
            pilot_slot: None,
            peer: Arc::new(Scripted(std::sync::Mutex::new(windows.into()))),
        };
        async move {
            let (text, _) = submit_windows(&grant, &lifetime, &[true, true])
                .await
                .unwrap();
            drop(_sender);
            text
        }
    };
    let qwen = Some(Engine::Qwen);
    let whisper = Some(Engine::Whisper);
    for (first, second, joined) in [
        ("你好。", "再见。", "你好。再见。"),
        ("Bom dia.", "Tudo bem?", "Bom dia. Tudo bem?"),
        ("ok", "你好", "ok你好"),
        ("你好", "ok", "你好ok"),
        ("こんにちは", "Tokyo", "こんにちはTokyo"),
        ("カタカナ", "x", "カタカナx"),
        ("x", "สวัสดี", "xสวัสดี"),
        ("ສະບາຍດີ", "x", "ສະບາຍດີx"),
        ("x", "សួស្តី", "xសួស្តី"),
        ("မင်္ဂလာပါ", "x", "မင်္ဂလာပါx"),
        ("x", "「引用」", "x「引用」"),
        ("ｏｋ", "go", "ｏｋgo"),
        ("x", "。y", "x。y"),
        // Hangul is written with spaces.
        ("안녕", "하세요", "안녕 하세요"),
        ("Olá.", "Привет.", "Olá. Привет."),
    ] {
        for engine in [qwen, whisper] {
            assert_eq!(join(first, second, engine, false).await, joined, "{first}");
        }
    }
    // A note of a single-engine peer (no shared list) keeps one space, and an
    // explicit zh note none.
    assert_eq!(join("你好。", "再见。", None, false).await, "你好。 再见。");
    assert_eq!(join("ok", "你好", None, false).await, "ok 你好");
    assert_eq!(
        join("Bom dia.", "Tudo bem?", None, true).await,
        "Bom dia.Tudo bem?"
    );
}

/// This thread's `audio note:` lines, with their level.
#[derive(Clone, Default)]
struct NoteLines(Arc<std::sync::Mutex<Vec<String>>>);

impl NoteLines {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for NoteLines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        if message.0.starts_with("audio note:") {
            let line = format!("{} {}", event.metadata().level(), message.0);
            self.0.lock().unwrap().push(line);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

const WAITED: &str = "INFO audio note: waited";
const LINE_FULL: &str = "WARN audio note: line full";
const WAIT_ENDED: &str = "WARN audio note: wait ended";

/// A member's grant on `slot`; storing false in the flag ends the membership.
fn member_on(
    slot: &Arc<Semaphore>,
    mode: usize,
) -> (
    Arc<AudioGrant>,
    Arc<Peer>,
    watch::Sender<()>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (mut grant, peer, sender) = setup(mode);
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let check = active.clone();
    let record = Arc::get_mut(&mut grant).unwrap();
    record.access = Access::Member(Arc::new(move || check.load(Ordering::SeqCst)));
    record.slot = slot.clone();
    (grant, peer, sender, active)
}

/// The notes waiting for `grant`'s counter, and of `grant` itself.
pub(crate) fn waiting(grant: &Arc<AudioGrant>) -> [usize; 2] {
    let line = LINE.lock().unwrap();
    keys(grant).map(|key| line.get(&key).copied().unwrap_or(0))
}

/// Counts the test bodies not yet dropped.
#[derive(Clone, Default)]
struct Bodies(Arc<AtomicUsize>);

struct Held(Arc<AtomicUsize>);
impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Bodies {
    /// `data` in one piece and then its end, or, for `None`, an upload that
    /// never ends. Every poll notifies `polled`.
    fn body(&self, data: Option<Bytes>, polled: &Arc<Notify>) -> Body {
        self.0.fetch_add(1, Ordering::SeqCst);
        let held = Held(self.0.clone());
        let polled = polled.clone();
        let mut data = data.map(Some);
        Body::from_stream(stream::poll_fn(move |_| {
            let _held = &held;
            polled.notify_one();
            match &mut data {
                Some(piece) => std::task::Poll::Ready(piece.take().map(Ok::<_, io::Error>)),
                None => std::task::Poll::Pending,
            }
        }))
    }

    fn live(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// A note of `grant` whose upload has been read up to `data`'s end, or (for
/// `None`) has started. A note whose upload ended is then in line for the slot.
async fn note(
    grant: &Arc<AudioGrant>,
    bodies: &Bodies,
    length: usize,
    data: Option<Bytes>,
    caller: Option<watch::Receiver<()>>,
) -> tokio::task::JoinHandle<(StatusCode, serde_json::Value)> {
    let polled = Arc::new(Notify::new());
    let mut req = request(grant, length, bodies.body(data, &polled));
    if let Some(caller) = caller {
        req.extensions_mut().insert(CallerGone(caller));
    }
    let note = tokio::spawn(run(req));
    time::timeout(STARTUP_BUDGET, polled.notified())
        .await
        .expect("upload not read");
    note
}

fn unavailable() -> (StatusCode, serde_json::Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":"unavailable"}),
    )
}

#[tokio::test]
async fn three_small_notes_on_one_slot_are_answered_in_the_order_they_arrived() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let (grant, peer, _sender, _active) = member_on(&slot, 7);
    let (mut other, _, _other_sender, _other_active) = member_on(&slot, 7);
    // Another box on the same peer, which numbers every note's windows.
    Arc::get_mut(&mut other).unwrap().peer = peer.clone();
    let data = fixture(PT_DIR, PT[0]);
    let bodies = Bodies::default();
    // The first note takes the slot and holds it while its upload waits.
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (signal, gate, first_data) = (started.clone(), release.clone(), data.clone());
    let gated = Body::from_stream(stream::once(async move {
        signal.notify_one();
        gate.notified().await;
        Ok::<_, io::Error>(first_data)
    }));
    let first = tokio::spawn(run(request(&grant, data.len(), gated)));
    time::timeout(STARTUP_BUDGET, started.notified())
        .await
        .unwrap();
    assert_eq!(slot.available_permits(), 0);
    let second = note(&other, &bodies, data.len(), Some(data.clone()), None).await;
    let third = note(&grant, &bodies, data.len(), Some(data.clone()), None).await;
    assert_eq!(waiting(&grant), [2, 1]);
    assert_eq!(waiting(&other), [2, 1]);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    release.notify_one();
    for (note, index) in [(first, 0), (second, 1), (third, 2)] {
        let (status, result) = time::timeout(STARTUP_BUDGET, note).await.unwrap().unwrap();
        assert_eq!(status, StatusCode::OK);
        let text = format!("segment-{index}");
        assert!(result == json!({"status":"ok","text":text,"language":"pt","cost":0}));
    }
    assert_eq!(peer.calls.load(Ordering::SeqCst), 3);
    assert_eq!(lines.take(), [WAITED, WAITED]);
    assert_eq!(waiting(&grant), [0, 0]);
    assert_eq!(bodies.live(), 0);
    reaped(&grant).await;
}

#[tokio::test(start_paused = true)]
async fn a_slot_given_back_goes_to_the_head_of_the_line_before_a_newcomer() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let (grant, peer, _sender, _active) = member_on(&slot, 0);
    let (newcomer, _, _newcomer_sender, _newcomer_active) = member_on(&slot, 0);
    let bodies = Bodies::default();
    // Container checks refuse these bytes at once: only a note that has the
    // slot gets that far.
    let junk = Bytes::from_static(b"not an ogg upload");
    let held = slot.clone().try_acquire_owned().unwrap();
    let queued = note(&grant, &bodies, junk.len(), Some(junk.clone()), None).await;
    assert_eq!(waiting(&grant), [1, 1]);
    drop(held);
    // The permit went to the queued note, which leaves the line when it next
    // runs: a newcomer's try finds none.
    assert_eq!(slot.available_permits(), 0);
    assert!(slot.clone().try_acquire_owned().is_err());
    // A newcomer's note, polled once before the queued note runs again:
    // its own try finds no permit, and it queues behind.
    let polled = Arc::new(Notify::new());
    let mut late = Box::pin(run(request(
        &newcomer,
        junk.len(),
        bodies.body(Some(junk), &polled),
    )));
    let first = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(late.as_mut(), cx))
    })
    .await;
    assert!(first.is_pending());
    assert_eq!(waiting(&newcomer), [2, 1]);
    let invalid = (
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error":"invalid_audio"}),
    );
    assert_eq!(queued.await.unwrap(), invalid);
    assert_eq!(late.await, invalid);
    assert_eq!(lines.take(), [WAITED, WAITED]);
    assert_eq!(waiting(&grant), [0, 0]);
    assert_eq!(waiting(&newcomer), [0, 0]);
    assert_eq!((slot.available_permits(), bodies.live()), (1, 0));
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_member_note_that_finds_the_slot_free_is_handled_as_before() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let (pilot, pilot_peer, _pilot_sender) = setup(0);
    let (member, member_peer, _sender, _active) = member_on(&pilot.slot, 0);
    let pilot_note = post_short_note(&pilot).await;
    reaped(&pilot).await;
    let member_note = post_short_note(&member).await;
    assert_eq!(member_note.0, StatusCode::OK);
    assert_eq!(member_note, pilot_note);
    for counter in [&pilot_peer.calls, &pilot_peer.samples] {
        assert_ne!(counter.load(Ordering::SeqCst), 0);
    }
    assert_eq!(
        member_peer.calls.load(Ordering::SeqCst),
        pilot_peer.calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        member_peer.samples.load(Ordering::SeqCst),
        pilot_peer.samples.load(Ordering::SeqCst)
    );
    assert!(lines.take().is_empty());
    assert_eq!(waiting(&member), [0, 0]);
    reaped(&member).await;
}

#[tokio::test(start_paused = true)]
async fn the_line_holds_eight_notes_for_a_counter_and_two_for_a_grant() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let grants: Vec<_> = (0..5).map(|_| member_on(&slot, 0)).collect();
    let (mut pilot, pilot_peer, _pilot_sender) = setup(0);
    Arc::get_mut(&mut pilot).unwrap().slot = slot.clone();
    let bodies = Bodies::default();
    let held = slot.clone().try_acquire_owned().unwrap();
    let mut notes = Vec::new();
    // Two of one box wait; its third is refused at once, unread.
    for _ in 0..2 {
        notes.push(note(&grants[0].0, &bodies, 1, None, None).await);
    }
    assert_eq!(waiting(&grants[0].0), [2, 2]);
    assert_eq!(run(request(&grants[0].0, 1, unread())).await, unavailable());
    assert_eq!(lines.take(), [LINE_FULL]);
    // Another box's notes still take places, up to eight for the counter.
    for (grant, ..) in &grants[1..4] {
        for _ in 0..2 {
            notes.push(note(grant, &bodies, 1, None, None).await);
        }
    }
    assert_eq!(waiting(&grants[4].0), [8, 0]);
    assert_eq!(run(request(&grants[4].0, 1, unread())).await, unavailable());
    assert_eq!(lines.take(), [LINE_FULL]);
    // The pilot never waits and logs nothing new.
    assert_eq!(run(request(&pilot, 1, unread())).await, unavailable());
    assert!(lines.take().is_empty());
    assert_eq!(waiting(&pilot), [8, 0]);
    // A place given back is free for the next note.
    let last = notes.pop().unwrap();
    last.abort();
    assert!(last.await.unwrap_err().is_cancelled());
    assert_eq!(waiting(&grants[4].0), [7, 0]);
    notes.push(note(&grants[4].0, &bodies, 1, None, None).await);
    assert_eq!(waiting(&grants[4].0), [8, 1]);
    for note in notes {
        note.abort();
        assert!(note.await.unwrap_err().is_cancelled());
    }
    assert_eq!(waiting(&pilot), [0, 0]);
    for (grant, peer, ..) in &grants {
        assert_eq!(waiting(grant), [0, 0]);
        assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    }
    assert_eq!(bodies.live(), 0);
    drop(held);
    assert_eq!(slot.available_permits(), 1);
    assert_eq!(pilot_peer.calls.load(Ordering::SeqCst), 0);
    assert!(lines.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_note_waits_at_most_30_seconds_from_its_arrival_upload_included() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let (grant, peer, _sender, _active) = member_on(&slot, 0);
    let data = fixture(PT_DIR, PT[0]);
    let bodies = Bodies::default();
    let held = slot.clone().try_acquire_owned().unwrap();
    // Its upload read at once, never read, and read 20 s after its arrival.
    for case in 0..3 {
        let arrival = Instant::now();
        let waiter = match case {
            0 => note(&grant, &bodies, data.len(), Some(data.clone()), None).await,
            1 => note(&grant, &bodies, data.len(), None, None).await,
            _ => {
                let late = data.clone();
                let body = Body::from_stream(stream::once(async move {
                    time::sleep(Duration::from_secs(20)).await;
                    Ok::<_, io::Error>(late)
                }));
                tokio::spawn(run(request(&grant, data.len(), body)))
            }
        };
        assert_eq!(waiter.await.unwrap(), unavailable(), "{case}");
        assert_eq!(arrival.elapsed(), MAX_WAIT, "{case}");
        assert_eq!(lines.take(), [WAIT_ENDED], "{case}");
        assert_eq!(waiting(&grant), [0, 0], "{case}");
    }
    assert_eq!(bodies.live(), 0);
    drop(held);
    assert_eq!(slot.available_permits(), 1);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_waiting_note_ends_as_an_admitted_note_ends_and_takes_no_slot_afterwards() {
    let forbidden = (StatusCode::FORBIDDEN, json!({"error":"denied"}));
    let data = fixture(PT_DIR, PT[0]);
    for queued in [false, true] {
        for case in [
            "caller gone",
            "dropped",
            "revoked",
            "sigusr1",
            "member gone",
        ] {
            let lines = NoteLines::default();
            let _log = tracing::subscriber::set_default(lines.clone());
            let slot = Arc::new(Semaphore::new(1));
            let (grant, peer, sender, active) = member_on(&slot, 0);
            let bodies = Bodies::default();
            let held = slot.clone().try_acquire_owned().unwrap();
            let (gone, caller) = watch::channel(());
            let upload = queued.then(|| data.clone());
            let waiter = note(&grant, &bodies, data.len(), upload, Some(caller)).await;
            assert_eq!(waiting(&grant), [1, 1]);
            let start = Instant::now();
            match case {
                "caller gone" => drop(gone),
                "dropped" => waiter.abort(),
                "revoked" => sender.send(()).unwrap(),
                // What the SIGUSR1 task does to every grant's lifetime.
                "sigusr1" => drop(sender),
                _ => active.store(false, Ordering::SeqCst),
            }
            let ended = waiter.await;
            match case {
                "caller gone" => assert_eq!(ended.unwrap(), unavailable()),
                "dropped" => assert!(ended.unwrap_err().is_cancelled()),
                _ => assert_eq!(ended.unwrap(), forbidden, "{case}"),
            }
            // Membership is checked once a second, as for an admitted note.
            let polled = if case == "member gone" { 1 } else { 0 };
            assert!(start.elapsed() <= Duration::from_secs(polled), "{case}");
            assert_eq!(waiting(&grant), [0, 0], "{case} {queued}");
            assert_eq!(bodies.live(), 0, "{case} {queued}");
            drop(held);
            assert_eq!(slot.available_permits(), 1, "{case} {queued}");
            assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
            assert!(lines.take().is_empty(), "{case} {queued}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_note_above_4_mib_waits_for_nothing() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let (grant, peer, _sender, _active) = member_on(&slot, 0);
    let bodies = Bodies::default();
    let held = slot.clone().try_acquire_owned().unwrap();
    // With no free slot: refused before its body is read.
    let large = run(request(&grant, LINE_BODY + 1, unread())).await;
    assert_eq!(large, unavailable());
    assert_eq!(lines.take(), [LINE_FULL]);
    // A note of exactly 4 MiB still waits.
    let waiter = note(&grant, &bodies, LINE_BODY, None, None).await;
    assert_eq!(waiting(&grant), [1, 1]);
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    drop(held);
    // With the slot free: read under the slot and checked, as before.
    let zeros = Bytes::from(vec![0; LINE_BODY + 1]);
    let read = note(&grant, &bodies, zeros.len(), Some(zeros), None).await;
    assert_eq!(waiting(&grant), [0, 0]);
    assert_eq!(
        read.await.unwrap(),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"invalid_audio"})
        )
    );
    assert!(lines.take().is_empty());
    assert_eq!((slot.available_permits(), bodies.live()), (1, 0));
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_waiting_note_with_a_short_or_long_upload_is_invalid_audio() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(1));
    let (grant, peer, _sender, _active) = member_on(&slot, 0);
    let data = fixture(PT_DIR, PT[0]);
    let bodies = Bodies::default();
    let held = slot.clone().try_acquire_owned().unwrap();
    for length in [data.len() + 1, data.len() - 1] {
        let waiter = note(&grant, &bodies, length, Some(data.clone()), None).await;
        assert_eq!(
            waiter.await.unwrap(),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error":"invalid_audio"})
            )
        );
        assert_eq!(waiting(&grant), [0, 0]);
    }
    assert!(lines.take().is_empty());
    assert_eq!(bodies.live(), 0);
    drop(held);
    assert_eq!(slot.available_permits(), 1);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
}

/// The notes over 4 MiB in progress on `grant`'s counter.
fn large(grant: &AudioGrant) -> usize {
    let large = LARGE.lock().unwrap();
    let counter = Arc::as_ptr(&grant.slot) as usize;
    large.get(&counter).copied().unwrap_or(0)
}

#[tokio::test(start_paused = true)]
async fn two_large_notes_are_in_progress_per_counter_and_a_third_is_refused_unread() {
    let lines = NoteLines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let slot = Arc::new(Semaphore::new(6));
    let (grant, peer, _sender, _active) = member_on(&slot, 0);
    let (other, other_peer, _other_sender, _other_active) = member_on(&slot, 0);
    // The pilot's notes count like any other's.
    let (mut pilot, pilot_peer, _pilot_sender) = setup(0);
    Arc::get_mut(&mut pilot).unwrap().slot = slot.clone();
    let bodies = Bodies::default();
    let mut notes = vec![
        note(&pilot, &bodies, LINE_BODY + 1, None, None).await,
        note(&grant, &bodies, MAX_BODY, None, None).await,
    ];
    assert_eq!(large(&grant), 2);
    // A third is refused at once, unread; a small note sent with it is
    // admitted, and so is a note of exactly 4 MiB.
    let (third, small) = tokio::join!(
        run(request(&other, LINE_BODY + 1, unread())),
        note(&other, &bodies, 1, None, None),
    );
    assert_eq!(third, unavailable());
    assert_eq!(lines.take(), [LINE_FULL]);
    notes.push(small);
    notes.push(note(&other, &bodies, LINE_BODY, None, None).await);
    assert_eq!(slot.available_permits(), 2);
    assert_eq!(waiting(&other), [0, 0]);
    assert_eq!(large(&grant), 2);
    // Another counter's large notes are counted apart.
    let (apart, apart_peer, _apart_sender, _apart_active) =
        member_on(&Arc::new(Semaphore::new(1)), 0);
    notes.push(note(&apart, &bodies, LINE_BODY + 1, None, None).await);
    assert_eq!((large(&apart), large(&grant)), (1, 2));
    // When one large note ends, the next is admitted, and a third is refused.
    let first = notes.remove(0);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert_eq!(large(&grant), 1);
    notes.push(note(&other, &bodies, LINE_BODY + 1, None, None).await);
    assert_eq!(large(&grant), 2);
    assert_eq!(
        run(request(&pilot, MAX_BODY, unread())).await,
        unavailable()
    );
    assert_eq!(lines.take(), [LINE_FULL]);
    for note in notes {
        note.abort();
        assert!(note.await.unwrap_err().is_cancelled());
    }
    assert_eq!((large(&grant), large(&apart)), (0, 0));
    assert_eq!((slot.available_permits(), bodies.live()), (6, 0));
    for peer in [peer, other_peer, pilot_peer, apart_peer] {
        assert_eq!(peer.calls.load(Ordering::SeqCst), 0);
    }
    assert!(lines.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_large_note_gives_its_count_back_by_its_answer_its_caller_leaving_or_revocation() {
    let forbidden = (StatusCode::FORBIDDEN, json!({"error":"denied"}));
    let invalid = (
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error":"invalid_audio"}),
    );
    for case in ["answer", "caller gone", "dropped", "revoked", "sigusr1"] {
        let lines = NoteLines::default();
        let _log = tracing::subscriber::set_default(lines.clone());
        let slot = Arc::new(Semaphore::new(3));
        let (grant, peer, sender, _active) = member_on(&slot, 0);
        let (next, next_peer, _next_sender, _next_active) = member_on(&slot, 0);
        let bodies = Bodies::default();
        // Its upload of zeros arrives on `release`; the container check then
        // answers.
        let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (signal, gate) = (started.clone(), release.clone());
        let zeros = Bytes::from(vec![0; LINE_BODY + 1]);
        let gated = Body::from_stream(stream::once(async move {
            signal.notify_one();
            gate.notified().await;
            Ok::<_, io::Error>(zeros)
        }));
        let (gone, caller) = watch::channel(());
        let mut req = request(&grant, LINE_BODY + 1, gated);
        req.extensions_mut().insert(CallerGone(caller));
        let ending = tokio::spawn(run(req));
        time::timeout(STARTUP_BUDGET, started.notified())
            .await
            .unwrap();
        let held = note(&next, &bodies, LINE_BODY + 1, None, None).await;
        assert_eq!(large(&grant), 2, "{case}");
        assert_eq!(
            run(request(&next, LINE_BODY + 1, unread())).await,
            unavailable()
        );
        assert_eq!(lines.take(), [LINE_FULL], "{case}");
        match case {
            "answer" => release.notify_one(),
            "caller gone" => drop(gone),
            "dropped" => ending.abort(),
            "revoked" => sender.send(()).unwrap(),
            // What the SIGUSR1 task does to every grant's lifetime.
            _ => drop(sender),
        }
        let ended = ending.await;
        match case {
            "answer" => assert_eq!(ended.unwrap(), invalid),
            "caller gone" => assert_eq!(ended.unwrap(), unavailable()),
            "dropped" => assert!(ended.unwrap_err().is_cancelled()),
            _ => assert_eq!(ended.unwrap(), forbidden, "{case}"),
        }
        assert_eq!(large(&grant), 1, "{case}");
        let admitted = note(&next, &bodies, LINE_BODY + 1, None, None).await;
        assert_eq!(large(&grant), 2, "{case}");
        for note in [held, admitted] {
            note.abort();
            assert!(note.await.unwrap_err().is_cancelled());
        }
        assert_eq!(large(&grant), 0, "{case}");
        assert_eq!((slot.available_permits(), bodies.live()), (3, 0), "{case}");
        for peer in [&peer, &next_peer] {
            assert_eq!(peer.calls.load(Ordering::SeqCst), 0, "{case}");
        }
        assert!(lines.take().is_empty(), "{case}");
    }
}
