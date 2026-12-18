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

const TEST_TOKEN: &str = "disposable-offline-audio-fixture";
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
                text: "x".repeat(16769),
                language: "pt".into(),
            }),
            6 => Ok(Segment::Speech {
                text: "x".into(),
                language: "xx".into(),
            }),
            7 => Ok(Segment::Speech {
                text: format!("segment-{index}"),
                language: "pt".into(),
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
        peers: vec![peer.clone() as Arc<dyn AudioPeer>].into(),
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
    Arc::get_mut(&mut first).unwrap().access = Access::Member(Arc::new(|_| false));
    let member = Arc::get_mut(&mut second).unwrap();
    member.verifier = Sha256::digest(other).into();
    member.access = Access::Member(Arc::new(|_| true));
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
        Access::Member(Arc::new(move |_| check.load(Ordering::SeqCst)));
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
async fn a_live_backup_does_not_mask_revocation_of_the_current_supplier() {
    let (mut grant, primary, _sender) = setup(1);
    let backup = Arc::new(Peer::default());
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let check = active.clone();
    let record = Arc::get_mut(&mut grant).unwrap();
    record.peers = vec![primary.clone() as Arc<dyn AudioPeer>, backup.clone()].into();
    record.access = Access::Member(Arc::new(move |i| i == 1 || check.load(Ordering::SeqCst)));
    let data = fixture(PT_DIR, PT[0]);
    let work = tokio::spawn(run(request(&grant, data.len(), chunks(data.clone()))));
    time::timeout(STARTUP_BUDGET, primary.started.notified())
        .await
        .unwrap();
    active.store(false, Ordering::SeqCst);
    let (status, _) = time::timeout(Duration::from_secs(5), work)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(primary.active.load(Ordering::SeqCst), 0);
    assert_eq!(backup.calls.load(Ordering::SeqCst), 0);
    reaped(&grant).await;
    assert_eq!(
        run(request(&grant, data.len(), chunks(data))).await.0,
        StatusCode::OK
    );
    assert_eq!(primary.calls.load(Ordering::SeqCst), 1);
    assert_eq!(backup.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_ineligible_backup_never_receives_pcm_or_returns_partial_text() {
    let (mut grant, primary, _sender) = setup(2);
    let backup = Arc::new(Peer::default());
    let record = Arc::get_mut(&mut grant).unwrap();
    record.peers = vec![primary.clone() as Arc<dyn AudioPeer>, backup.clone()].into();
    record.access = Access::Member(Arc::new(|i| i == 0));
    let data = fixture(LONG_DIR, LONG);
    let (status, response) = run(request(&grant, data.len(), chunks(data))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response, json!({"error":"unavailable"}));
    assert_eq!(primary.calls.load(Ordering::SeqCst), 2);
    assert_eq!(backup.calls.load(Ordering::SeqCst), 0);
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
        if mode == 3 {
            assert_eq!(status, StatusCode::OK);
            assert!(result == json!({"status":"no_speech","text":"","language":null,"cost":0}));
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(result == json!({"error":"unavailable"}));
        }
        if mode == 2 {
            assert_eq!(peer.calls.load(Ordering::SeqCst), 2);
        }
        assert_eq!(grant.slot.available_permits(), 1);
    }
    assert!(!media::speech(&[0; 640]).unwrap());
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
