use super::{caps, handle_incoming, relay_with_outbox};
use crate::audio::{
    noise, AttemptError, AudioDispatcher, AuthorizedWindow, Budget, Limits, NOTES_IN_PROGRESS,
    WINDOW_TIMEOUT,
};
use crate::handlers::{
    audio_http::{AdmittedPcm, AudioGrants, AudioPeer, Failure as HttpFailure, Segment},
    audio_relay::configured_grants,
};
use crate::{
    config::{ReliabilityConfig, SchedulerConfig},
    registry::Registry,
    relay_client::RelayHandle,
    scheduler::Scheduler,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::Arc;
use teale_protocol::{
    audio::{ErrorCode, Failure, Frame, MAX_REPLY, MAX_REQUEST, MODEL, TASK},
    IncomingRelayMessage, RelayDataPayload, RelaySessionPayload,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use x25519_dalek::{PublicKey, StaticSecret};

const FIXTURES: &str = include_str!("../../protocol/tests/fixtures/audio_relay_v1.jsonl");
const QWEN_FIXTURES: &str = include_str!("../../protocol/tests/fixtures/audio_relay_v2.jsonl");
fn qwen_verifier() -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(crate::handlers::audio_http::QWEN_TEST_TOKEN).into()
}
const PEER: &str = "synthetic-supplier-id";

/// One attempt with the whole budget to `end` and no in-flight cap.
fn whole(end: tokio::time::Instant) -> Budget {
    Budget {
        segment: end,
        setup: end,
        in_flight: None,
    }
}

/// What the Mac (PR 419) lists under `audioCapabilities`.
fn whisper_advert() -> serde_json::Value {
    serde_json::json!([{"capability": TASK, "model": MODEL, "languages": ["pt", "en"]}])
}

async fn inbound(registry: &Arc<Registry>, relay: &RelayHandle, message: IncomingRelayMessage) {
    handle_incoming(
        message,
        registry,
        &relay.sessions,
        &relay.ready_waiters,
        60,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        relay,
        &Default::default(),
    )
    .await;
}

/// A Mac-shaped relay registration: NO chat models in `loadedModels`;
/// Whisper only under `audioCapabilities` (omitted when `audio` is false).
async fn register_mac(registry: &Arc<Registry>, relay: &RelayHandle, audio: bool) {
    let mut capabilities = serde_json::to_value(caps(&[])).unwrap();
    if audio {
        capabilities["audioCapabilities"] = whisper_advert();
    }
    let peers = vec![
        serde_json::json!({"nodeID": PEER, "displayName": "Mac Studio", "capabilities": capabilities}),
    ];
    inbound(
        registry,
        relay,
        IncomingRelayMessage::DiscoverResponse { peers },
    )
    .await;
}

/// A Mac-shaped WAN heartbeat message (Swift's `_0` wrapper).
fn mac_heartbeat_json(audio: bool) -> Vec<u8> {
    let mut payload = serde_json::json!({"deviceID": "5B1F3C2E-8D7A-4E59-9C61-2A4B7D8E9F10",
        "timestamp": 787_000_000.0, "thermalLevel": "nominal", "throttleLevel": 100,
        "loadedModels": [], "isGenerating": false, "queueDepth": 0});
    if audio {
        payload["audioCapabilities"] = whisper_advert();
    }
    serde_json::to_vec(&serde_json::json!({"heartbeat": {"_0": payload}})).unwrap()
}

/// A Mac-shaped WAN heartbeat on a chat session.
async fn heartbeat_mac(registry: &Arc<Registry>, relay: &RelayHandle, audio: bool) {
    let message = mac_heartbeat_json(audio);
    inbound(
        registry,
        relay,
        IncomingRelayMessage::RelayData(RelayDataPayload {
            from_node_id: PEER.into(),
            to_node_id: relay.node_id().into(),
            session_id: "0d9c1f4e-7b2a-4c3d-9e8f-1a2b3c4d5e6f".into(),
            data: STANDARD.encode(message).into(),
        }),
    )
    .await;
}

/// One `discoverResponse` entry as relay/server.ts:80-90 (`peerInfo`)
/// serves it: the saved registration plus a lastSeen any traffic refreshes.
fn snapshot(audio: bool, last_seen: f64) -> IncomingRelayMessage {
    let mut capabilities = serde_json::to_value(caps(&[])).unwrap();
    if audio {
        capabilities["audioCapabilities"] = whisper_advert();
    }
    let peer = serde_json::json!({"nodeID": PEER, "publicKey": "mac-key", "wgPublicKey": null,
        "displayName": "Mac Studio", "capabilities": capabilities, "lastSeen": last_seen,
        "natType": "unknown", "endpoints": []});
    IncomingRelayMessage::DiscoverResponse { peers: vec![peer] }
}

/// The Mac's heartbeatAck exactly as it builds one
/// (WANManager.swift:902-907 at fd80aa93): `HeartbeatPayload(deviceID:,
/// timestamp:)`, every other field its default, no audioCapabilities.
fn mac_heartbeat_ack_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"heartbeatAck": {"_0": {
        "deviceID": "5B1F3C2E-8D7A-4E59-9C61-2A4B7D8E9F10", "timestamp": 787_000_000.0,
        "thermalLevel": "nominal", "throttleLevel": 100, "loadedModels": [],
        "isGenerating": false, "queueDepth": 0}}}))
    .unwrap()
}

/// A relay message on a chat session (not the audio job's).
async fn chat_data(registry: &Arc<Registry>, relay: &RelayHandle, message: &[u8]) {
    inbound(
        registry,
        relay,
        IncomingRelayMessage::RelayData(RelayDataPayload {
            from_node_id: PEER.into(),
            to_node_id: relay.node_id().into(),
            session_id: "0d9c1f4e-7b2a-4c3d-9e8f-1a2b3c4d5e6f".into(),
            data: STANDARD.encode(message).into(),
        }),
    )
    .await;
}

/// Whether a new job opens a relay session to the Mac (then drops it).
async fn new_job_opens(
    dispatcher: &AudioDispatcher<'_>,
    out: &mut mpsc::UnboundedReceiver<Message>,
    lifetime: &watch::Receiver<()>,
) -> bool {
    let window =
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime.clone())
            .unwrap();
    let mut job = Box::pin(dispatcher.transcribe(window));
    let opened = tokio::select! {
        biased;
        result = &mut job => { assert!(matches!(result, Err(Failure::Unavailable))); false }
        event = out.recv() => {
            let open: serde_json::Value = serde_json::from_str(event.unwrap().to_text().unwrap()).unwrap();
            assert!(open["relayOpen"]["toNodeID"] == PEER);
            true
        }
    };
    drop(job);
    if opened {
        assert!(out
            .recv()
            .await
            .unwrap()
            .to_text()
            .unwrap()
            .contains("relayClose"));
    }
    assert!(out.try_recv().is_err());
    opened
}

#[tokio::test(start_paused = true)]
async fn mac_registration_without_chat_models_is_audio_supply_only() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    register_mac(&registry, &relay, true).await;
    let devices = registry.snapshot_devices();
    assert!(devices.len() == 1 && devices[0].capabilities.loaded_models.is_empty());
    // Chat and completion routing never pick it, and Whisper is no chat model.
    for model in ["teale/auto", MODEL] {
        for supply in [
            registry.eligible_devices(model),
            registry.eligible_supply(model, true),
        ] {
            assert!(supply.is_empty());
            assert!(scheduler
                .pick(&supply, model, &[], &registry, None)
                .is_none());
        }
        assert!(registry.loaded_count(model) == 0);
    }
    assert!(registry.supplying_device_count() == 0);
    // Audio dispatch picks it: the job opens a relay session to the Mac.
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window =
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime).unwrap();
    let mut job = Box::pin(dispatcher.transcribe(window));
    tokio::select! {
        _ = &mut job => panic!("expected a pending relay open"),
        event = out.recv() => {
            let open: serde_json::Value = serde_json::from_str(event.unwrap().to_text().unwrap()).unwrap();
            assert!(open["relayOpen"]["toNodeID"] == PEER);
        }
    }
    assert!(registry.in_flight(PEER) == 1);
    drop(job);
    assert!(out
        .recv()
        .await
        .unwrap()
        .to_text()
        .unwrap()
        .contains("relayClose"));
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_without_audio_capability_withdraws_audio_supply() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = || {
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime.clone())
            .unwrap()
    };
    register_mac(&registry, &relay, true).await;
    heartbeat_mac(&registry, &relay, true).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    // The Mac unloads Whisper: its next heartbeat omits audioCapabilities.
    heartbeat_mac(&registry, &relay, false).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    assert!(matches!(
        dispatcher.transcribe(window()).await,
        Err(Failure::Unavailable)
    ));
    assert!(
        out.try_recv().is_err() && registry.in_flight(PEER) == 0 && relay.audio.lock().is_empty()
    );
    // Still a live, registered node, and still no chat supply.
    assert!(registry.device_count() == 1 && registry.eligible_devices(MODEL).is_empty());
    // A later heartbeat that advertises it again restores it; a registration
    // without it withdraws it the same way.
    heartbeat_mac(&registry, &relay, true).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    register_mac(&registry, &relay, false).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    assert!(matches!(
        dispatcher.transcribe(window()).await,
        Err(Failure::Unavailable)
    ));
    assert!(out.try_recv().is_err());
}

#[test]
fn audio_frames_match_supplier_transport_vectors() {
    let handshake: serde_json::Value = serde_json::from_str(include_str!(
        "../../protocol/tests/fixtures/noise_vectors.json"
    ))
    .unwrap();
    let transport: serde_json::Value = serde_json::from_str(include_str!(
        "../../protocol/tests/fixtures/audio_transport_v1.json"
    ))
    .unwrap();
    let key = |name: &str| -> [u8; 32] {
        hex::decode(handshake[name].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap()
    };
    let mut client = noise::NoiseSession::new(noise::TransportKeys {
        send_key: key("initiatorSendKey"),
        receive_key: key("initiatorReceiveKey"),
        handshake_hash: key("handshakeHash"),
    });
    let mut supplier = noise::NoiseSession::new(noise::TransportKeys {
        send_key: key("initiatorReceiveKey"),
        receive_key: key("initiatorSendKey"),
        handshake_hash: key("handshakeHash"),
    });
    for (kind, json) in ["hello", "request", "result"]
        .into_iter()
        .zip(FIXTURES.lines())
    {
        let packet = if kind == "request" {
            client.encrypt(json.as_bytes())
        } else {
            supplier.encrypt(json.as_bytes())
        };
        assert!(hex::encode(packet) == transport[kind].as_str().unwrap());
    }
}

/// A job holds the slot (handshake done, hello not yet in) when the Mac's
/// heartbeat on its chat session withdraws Whisper; `replay`: the relay then
/// serves the same saved registration again. No audio leaves either way.
async fn withdrawal_while_a_job_holds_its_slot(replay: bool) {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let mut peer = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PEER,
        id: String::new(),
    };
    peer.inbound(snapshot(true, 787_000_000.0)).await;
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = || {
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime.clone())
            .unwrap()
    };
    let client = async {
        let open = peer.outgoing("relayOpen").await;
        peer.id = open["sessionID"].as_str().unwrap().into();
        peer.inbound(IncomingRelayMessage::RelayReady(peer.address()))
            .await;
        let msg1 = peer.packet().await;
        let (msg2, keys, _) = noise::responder_complete(
            &StaticSecret::from([22; 32]),
            &msg1[1..],
            StaticSecret::from([33; 32]),
            &[0; 12],
        )
        .unwrap();
        let mut noise = noise::NoiseSession::new(keys);
        let mut reply = vec![2];
        reply.extend_from_slice(&msg2);
        peer.data(&reply, peer.address()).await;
        assert!(registry.in_flight(PEER) == 1);
        chat_data(&registry, &relay, &mac_heartbeat_json(false)).await;
        if replay {
            // The identical relay snapshot, lastSeen included: no new register.
            peer.inbound(snapshot(true, 787_000_000.0)).await;
            peer.inbound(snapshot(true, 787_000_000.0)).await;
        }
        assert!(registry.audio_transcribe_supply(PEER).is_none());
        peer.data(
            &noise.encrypt(FIXTURES.lines().next().unwrap().as_bytes()),
            peer.address(),
        )
        .await;
        // No AudioRequest: the session closes with nothing sent after msg1.
        peer.finish().await;
    };
    let (result, ()) = tokio::join!(dispatcher.transcribe(window()), client);
    assert!(matches!(result, Err(Failure::Unavailable)));
    // No new job opens the withdrawn Mac either.
    let mut out = peer.out;
    assert!(!new_job_opens(&dispatcher, &mut out, &lifetime).await);
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_empty());
    assert!(relay.ready_waiters.lock().is_empty() && relay.sessions.is_empty());
}

#[tokio::test(start_paused = true)]
async fn withdrawal_mid_job_sends_no_audio_request() {
    withdrawal_while_a_job_holds_its_slot(false).await;
}

#[tokio::test(start_paused = true)]
async fn withdrawal_mid_job_holds_over_a_replayed_snapshot() {
    withdrawal_while_a_job_holds_its_slot(true).await;
}

/// Shared set-up: a Mac that advertised Whisper, then withdrew it by
/// heartbeat; the relay replays its saved registration with only lastSeen
/// refreshed (relay/server.ts:218-226), over several discovery polls.
async fn withdrawn_mac(registry: &Arc<Registry>, relay: &RelayHandle) {
    inbound(registry, relay, snapshot(true, 787_000_000.0)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    chat_data(registry, relay, &mac_heartbeat_json(false)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    for tick in 1..=3 {
        inbound(
            registry,
            relay,
            snapshot(true, 787_000_000.0 + 15.0 * f64::from(tick)),
        )
        .await;
        assert!(registry.audio_transcribe_supply(PEER).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn withdrawal_holds_over_snapshots_with_only_last_seen_refreshed() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    withdrawn_mac(&registry, &relay).await;
    // No relayOpen for a new job.
    assert!(!new_job_opens(&dispatcher, &mut out, &lifetime).await);
    // Other relay events change nothing: a chat-session heartbeatAck, a
    // peerLeft-free relay flap's further snapshots.
    chat_data(&registry, &relay, &mac_heartbeat_ack_json()).await;
    inbound(&registry, &relay, snapshot(true, 787_000_100.0)).await;
    assert!(!new_job_opens(&dispatcher, &mut out, &lifetime).await);
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn withdrawal_ends_on_an_affirmative_heartbeat() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    withdrawn_mac(&registry, &relay).await;
    chat_data(&registry, &relay, &mac_heartbeat_json(true)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    // The hold is gone: the next snapshot rules as before, and a job opens.
    inbound(&registry, &relay, snapshot(true, 787_000_200.0)).await;
    assert!(new_job_opens(&dispatcher, &mut out, &lifetime).await);
    // A later withdrawal holds again, over the same replayed snapshot.
    chat_data(&registry, &relay, &mac_heartbeat_json(false)).await;
    inbound(&registry, &relay, snapshot(true, 787_000_215.0)).await;
    inbound(&registry, &relay, snapshot(true, 787_000_230.0)).await;
    assert!(!new_job_opens(&dispatcher, &mut out, &lifetime).await);
}

#[tokio::test(start_paused = true)]
async fn withdrawal_ends_on_a_new_registration() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());

    // (a) Same socket: the Mac's capability update after the withdrawal
    // stored a registration without the advert (the first snapshot after it),
    // then it re-registers WITH it: the relay's saved fields changed.
    inbound(&registry, &relay, snapshot(true, 787_000_000.0)).await;
    chat_data(&registry, &relay, &mac_heartbeat_json(false)).await;
    inbound(&registry, &relay, snapshot(false, 787_000_015.0)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    inbound(&registry, &relay, snapshot(true, 787_000_030.0)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    assert!(new_job_opens(&dispatcher, &mut out, &lifetime).await);

    // (b) New socket: the Mac reconnects and registers the same fields; the
    // relay broadcasts peerJoined (server.ts:176-185), then serves it.
    chat_data(&registry, &relay, &mac_heartbeat_json(false)).await;
    inbound(&registry, &relay, snapshot(true, 787_000_045.0)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    inbound(
        &registry,
        &relay,
        IncomingRelayMessage::parse(
            &serde_json::json!({"peerJoined": {"nodeID": PEER, "displayName": "Mac Studio"}})
                .to_string(),
        )
        .unwrap(),
    )
    .await;
    inbound(&registry, &relay, snapshot(true, 787_000_060.0)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    assert!(new_job_opens(&dispatcher, &mut out, &lifetime).await);
}

#[tokio::test(start_paused = true)]
async fn mac_heartbeat_ack_is_neither_advert_nor_withdrawal() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, _out) = relay_with_outbox(&Default::default());
    register_mac(&registry, &relay, true).await;
    chat_data(&registry, &relay, &mac_heartbeat_ack_json()).await;
    assert!(
        registry.audio_transcribe_supply(PEER).is_some(),
        "the bare ack withdrew Whisper"
    );
    // An ordinary heartbeat's omission stays authoritative, and an ack does
    // not restore what it withdrew.
    chat_data(&registry, &relay, &mac_heartbeat_json(false)).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    let mut ack: serde_json::Value = serde_json::from_slice(&mac_heartbeat_ack_json()).unwrap();
    ack["heartbeatAck"]["_0"]["audioCapabilities"] = whisper_advert();
    chat_data(&registry, &relay, &serde_json::to_vec(&ack).unwrap()).await;
    assert!(
        registry.audio_transcribe_supply(PEER).is_none(),
        "an ack restored Whisper"
    );
}

/// This thread's warn lines: the message, then ` name=` for every other
/// field (values left out).
#[derive(Clone, Default)]
struct Warnings(Arc<std::sync::Mutex<Vec<String>>>);

impl Warnings {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String, String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                } else {
                    self.1 += &format!(" {}=", field.name());
                }
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut line = Line(String::new(), String::new());
            event.record(&mut line);
            self.0.lock().unwrap().push(line.0 + &line.1);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    Success,
    Refused(ErrorCode),
    // Whisper heard nothing: the Mac replies code=ok with empty or blank text,
    // in pt, or with no language ("") when Whisper returned no result.
    EmptyText,
    BlankText,
    EmptyOtherLanguage,
    MalformedLanguage,
    WrongReady,
    WrongSender,
    WrongDestination,
    WrongSession,
    WrongPin,
    ShortHandshake,
    PlainHello,
    Billed,
    WrongId,
    Revoke,
    DropCaller,
    Timeout,
    Close,
    RelayLoss,
    Truncated,
    Oversized,
    Replay,
    DuplicateField,
    Flood,
    // The Mac's 15 s heartbeat loop writes on every connected peer, the
    // gateway's audio session included: one lands mid-job, with or without
    // the audio advert (and an audioHello from a Whisper reload).
    HeartbeatMidJob,
    WithdrawMidJob,
    // A heartbeat without the advert already queued behind the reply: the
    // job is done, its result stands, and the withdrawal still applies.
    WithdrawBehindReply,
    // Five heartbeats back to back, then the reply; heartbeats every 14 s
    // and no reply (the job still ends at its original 60 s deadline).
    HeartbeatBurst,
    HeartbeatsPastDeadline,
    // Mid-job, before the reply: a reply to another request id, a message
    // type the Mac never sends unprompted (modelQuery; heartbeatAck), a frame
    // that does not decode. Each fails the job at once.
    OtherIdMidJob,
    UnknownTypeMidJob,
    AckMidJob,
    BadFrameMidJob,
}

/// Sent, then lost before an authenticated terminal reply: the relay
/// session failed or closed, the supplier withdrew, or the reply could not
/// be authenticated or decoded as this request's.
const LOST: [Case; 15] = [
    Case::WrongSender,
    Case::WrongDestination,
    Case::WrongSession,
    Case::WrongId,
    Case::Close,
    Case::RelayLoss,
    Case::Truncated,
    Case::Oversized,
    Case::Replay,
    Case::DuplicateField,
    Case::WithdrawMidJob,
    Case::OtherIdMidJob,
    Case::UnknownTypeMidJob,
    Case::AckMidJob,
    Case::BadFrameMidJob,
];

struct Peer<'a> {
    relay: &'a RelayHandle,
    registry: &'a Arc<Registry>,
    out: mpsc::UnboundedReceiver<Message>,
    target: &'a str,
    id: String,
}

impl Peer<'_> {
    async fn outgoing(&mut self, kind: &str) -> serde_json::Value {
        let msg = tokio::time::timeout(WINDOW_TIMEOUT * 2, self.out.recv())
            .await
            .expect("timed out waiting for relay event")
            .expect("missing relay event");
        let frame: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        let p = frame.get(kind).expect("wrong event type");
        assert!(p["toNodeID"] == self.target && p["fromNodeID"] == self.relay.node_id());
        if !self.id.is_empty() {
            assert!(p["sessionID"] == self.id);
        }
        p.clone()
    }
    fn address(&self) -> RelaySessionPayload {
        RelaySessionPayload {
            from_node_id: self.target.into(),
            to_node_id: self.relay.node_id().into(),
            session_id: self.id.clone(),
        }
    }
    async fn inbound(&self, message: IncomingRelayMessage) {
        handle_incoming(
            message,
            self.registry,
            &self.relay.sessions,
            &self.relay.ready_waiters,
            60,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            self.relay,
            &Default::default(),
        )
        .await;
    }
    async fn data(&self, bytes: &[u8], address: RelaySessionPayload) {
        self.inbound(IncomingRelayMessage::RelayData(RelayDataPayload {
            from_node_id: address.from_node_id,
            to_node_id: address.to_node_id,
            session_id: address.session_id,
            data: STANDARD.encode(bytes).into(),
        }))
        .await;
    }
    async fn packet(&mut self) -> Vec<u8> {
        let data = self.outgoing("relayData").await;
        STANDARD.decode(data["data"].as_str().unwrap()).unwrap()
    }
    async fn finish(&mut self) {
        self.outgoing("relayClose").await;
        assert!(self.out.try_recv().is_err());
    }
    async fn simulate(
        &mut self,
        case: Case,
        revoke: watch::Sender<()>,
        caller: oneshot::Sender<()>,
    ) {
        let open = self.outgoing("relayOpen").await;
        self.id = open["sessionID"].as_str().unwrap().into();
        let mut addr = self.address();
        if case == Case::WrongReady {
            addr.from_node_id = "wrong-id".into();
        }
        self.inbound(IncomingRelayMessage::RelayReady(addr)).await;
        if case == Case::WrongReady {
            self.finish().await;
            return;
        }
        let msg1 = self.packet().await;
        assert!(msg1.len() == 109 && msg1[0] == 1);
        let secret = StaticSecret::from(if case == Case::WrongPin {
            [99; 32]
        } else {
            [22; 32]
        });
        let reply =
            noise::responder_complete(&secret, &msg1[1..], StaticSecret::from([33; 32]), &[0; 12]);
        if case == Case::WrongPin {
            assert!(reply.is_err());
            self.inbound(IncomingRelayMessage::RelayClose(self.address()))
                .await;
            self.finish().await;
            return;
        }
        let (msg2, keys, initiator) = reply.unwrap();
        assert!(initiator == PublicKey::from(&StaticSecret::from([11; 32])));
        let mut handshake = vec![2];
        handshake.extend_from_slice(&msg2);
        if case == Case::ShortHandshake {
            handshake.truncate(33);
        }
        self.data(&handshake, self.address()).await;
        if case == Case::ShortHandshake {
            self.finish().await;
            return;
        }
        let mut noise = noise::NoiseSession::new(keys);
        let mut hello = FIXTURES.lines().next().unwrap().to_owned();
        if case == Case::Billed {
            hello = hello.replace("\"maxCost\":0", "\"maxCost\":1");
        }
        let hello = if case == Case::PlainHello {
            hello.into_bytes()
        } else {
            noise.encrypt(hello.as_bytes())
        };
        self.data(&hello, self.address()).await;
        if matches!(case, Case::Billed | Case::PlainHello) {
            self.finish().await;
            return;
        }
        let packet = self.packet().await;
        assert!(!packet.starts_with(b"{"));
        let plain = noise.decrypt(&packet).unwrap();
        let Frame::AudioRequest {
            request_id, pcm, ..
        } = Frame::decode(&plain, MAX_REQUEST).unwrap()
        else {
            panic!("expected audio request")
        };
        assert!(STANDARD.decode(pcm).unwrap() == [0; 2]);
        let mut address = self.address();
        let mut id = request_id.clone();
        if case == Case::WrongId {
            let suffix = if id.ends_with('0') { "1" } else { "0" };
            id.replace_range(35.., suffix);
        }
        let result = if let Case::Refused(code) = case {
            Frame::AudioError {
                request_id: id,
                code,
            }
        } else {
            let text = match case {
                Case::EmptyText | Case::EmptyOtherLanguage => "",
                Case::BlankText => " \n ",
                Case::MalformedLanguage => "Hola.",
                _ => "Olá.",
            };
            let language = match case {
                Case::EmptyOtherLanguage => "",
                Case::MalformedLanguage => "other",
                _ => "pt",
            };
            Frame::AudioResult {
                request_id: id,
                text: text.into(),
                language: language.into(),
            }
        };
        let mut json = result.encode().unwrap();
        if case == Case::Refused(ErrorCode::Unknown) {
            // A code this gateway has never heard of, not the word "unknown".
            json = String::from_utf8(json)
                .unwrap()
                .replace("\"unknown\"", "\"gpu_on_fire\"")
                .into_bytes();
        }
        if case == Case::DuplicateField {
            json = String::from_utf8(json)
                .unwrap()
                .replace("\"language\":", "\"language\":\"pt\",\"language\":")
                .into_bytes();
        }
        // Sealed in send order: the counters must run 1, 2, 3, ...
        let before: Vec<Vec<u8>> = match case {
            Case::HeartbeatMidJob => vec![
                noise.encrypt(&mac_heartbeat_json(true)),
                noise.encrypt(FIXTURES.lines().next().unwrap().as_bytes()),
            ],
            Case::WithdrawMidJob => vec![noise.encrypt(&mac_heartbeat_json(false))],
            Case::HeartbeatBurst | Case::HeartbeatsPastDeadline => (0..5)
                .map(|_| noise.encrypt(&mac_heartbeat_json(true)))
                .collect(),
            Case::OtherIdMidJob => vec![noise.encrypt(
                &Frame::AudioResult {
                    request_id: "3f8e2a71-5c4d-4b6e-9a1f-7d2c8b0e4a95".into(),
                    text: "Outro.".into(),
                    language: "pt".into(),
                }
                .encode()
                .unwrap(),
            )],
            Case::UnknownTypeMidJob => {
                vec![noise.encrypt(br#"{"modelQuery":{"_0":{"requestID":"x"}}}"#)]
            }
            Case::AckMidJob => vec![noise.encrypt(&mac_heartbeat_ack_json())],
            Case::BadFrameMidJob => vec![noise.encrypt(br#"{"audioResult":{"requestId":"#)],
            _ => vec![],
        };
        let spacing = std::time::Duration::from_millis(if case == Case::HeartbeatsPastDeadline {
            14_000
        } else {
            10
        });
        let mut data = noise.encrypt(&json);
        let behind = match case {
            Case::HeartbeatMidJob => Some(noise.encrypt(&mac_heartbeat_json(true))),
            Case::WithdrawBehindReply => Some(noise.encrypt(&mac_heartbeat_json(false))),
            _ => None,
        };
        match case {
            Case::Revoke => {
                revoke.send(()).unwrap();
            }
            Case::DropCaller => {
                caller.send(()).unwrap();
            }
            Case::Timeout => {
                tokio::time::advance(std::time::Duration::from_secs(61)).await;
            }
            Case::Close => {
                self.inbound(IncomingRelayMessage::RelayClose(address))
                    .await
            }
            Case::RelayLoss => self.relay.fail_audio(None),
            _ => {
                match case {
                    Case::WrongSender => address.from_node_id = "other".into(),
                    Case::WrongDestination => address.to_node_id = "other".into(),
                    Case::WrongSession => address.session_id = "other".into(),
                    Case::Replay => data = hello,
                    Case::Truncated => {
                        data.pop();
                    }
                    Case::Oversized => data.resize(MAX_REPLY + 25, 0),
                    _ => {}
                }
                for packet in &before {
                    // Arrive spread in time, as they would from the Mac (the
                    // inbox holds 2 unread packets; a burst of 3 fails the job).
                    self.data(packet, self.address()).await;
                    tokio::time::sleep(spacing).await;
                }
                self.data(&data, address).await;
                if let Some(behind) = &behind {
                    // Already queued when the gateway takes the reply.
                    self.data(behind, self.address()).await;
                }
                if case == Case::WrongSession {
                    self.inbound(IncomingRelayMessage::RelayClose(self.address()))
                        .await;
                }
                if case == Case::Flood {
                    self.data(&data, self.address()).await;
                    self.data(&data, self.address()).await;
                }
            }
        }
        // A job that has its one terminal reply is finished: no audioCancel
        // follows it, even when its language code is malformed.
        // WithdrawMidJob is lost before its reply, so it is cancelled.
        if !matches!(
            case,
            Case::Success
                | Case::Flood
                | Case::Refused(_)
                | Case::EmptyText
                | Case::BlankText
                | Case::EmptyOtherLanguage
                | Case::MalformedLanguage
                | Case::HeartbeatMidJob
                | Case::WithdrawBehindReply
                | Case::HeartbeatBurst
        ) {
            let cancel = self.packet().await;
            let json = noise.decrypt(&cancel).unwrap();
            assert!(
                matches!(Frame::decode(&json, MAX_REPLY), Ok(Frame::AudioCancel { request_id: id }) if id == request_id)
            );
        }
        self.finish().await;
    }
}

#[tokio::test(start_paused = true)]
async fn exchange_and_cleanup_over_existing_relay_events() {
    // One Refused case per receiver code (the 12 of PR 419 plus a code this
    // gateway does not know).
    let cases = [
        Case::Success,
        Case::EmptyText,
        Case::BlankText,
        Case::EmptyOtherLanguage,
        Case::MalformedLanguage,
        Case::DuplicateField,
        Case::WrongReady,
        Case::WrongSender,
        Case::WrongDestination,
        Case::WrongSession,
        Case::WrongPin,
        Case::ShortHandshake,
        Case::PlainHello,
        Case::Billed,
        Case::WrongId,
        Case::Revoke,
        Case::DropCaller,
        Case::Timeout,
        Case::Close,
        Case::RelayLoss,
        Case::Truncated,
        Case::Oversized,
        Case::Replay,
        Case::Flood,
        Case::HeartbeatMidJob,
        Case::WithdrawMidJob,
        Case::WithdrawBehindReply,
        Case::HeartbeatBurst,
        Case::HeartbeatsPastDeadline,
        Case::OtherIdMidJob,
        Case::UnknownTypeMidJob,
        Case::AckMidJob,
        Case::BadFrameMidJob,
    ]
    .into_iter()
    .chain(ErrorCode::ALL.map(Case::Refused));
    for case in cases {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let scheduler = Scheduler::new(SchedulerConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        register_mac(&registry, &relay, true).await;
        let identity = StaticSecret::from([11; 32]);
        let dispatcher = AudioDispatcher::new(
            &registry,
            &scheduler,
            &relay,
            PEER,
            PublicKey::from(&StaticSecret::from([22; 32])),
            &identity,
        )
        .unwrap();
        let (sender, lifetime) = watch::channel(());
        let window =
            AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime)
                .unwrap();
        let (abort, aborted) = oneshot::channel();
        let start = tokio::time::Instant::now();
        let job = async {
            let attempt = dispatcher.attempt(
                &window,
                whole(start + WINDOW_TIMEOUT),
                Limits::SINGLE,
                &|| true,
                None,
            );
            let result = tokio::select! {
                biased;
                Ok(()) = aborted => Err(AttemptError::Stop(Failure::Cancelled)),
                result = attempt => result,
            };
            assert_eq!(
                matches!(result, Err(AttemptError::TryNext)),
                case == Case::Refused(ErrorCode::Busy),
                "{case:?}"
            );
            // The class a route may resend: sent, then no authenticated
            // terminal reply. Everything before the send, every terminal
            // reply, cancellation and the deadline are not in it.
            assert_eq!(
                matches!(result, Err(AttemptError::Lost)),
                LOST.contains(&case),
                "{case:?}"
            );
            (
                result
                    .map_err(AttemptError::failure)
                    .and_then(crate::audio::Answer::transcript),
                start.elapsed(),
            )
        };
        let mut peer = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PEER,
            id: String::new(),
        };
        let ((result, elapsed), ()) = tokio::join!(job, peer.simulate(case, sender, abort));
        let invalid = usize::from(matches!(result, Err(Failure::Invalid)));
        if matches!(
            case,
            Case::Success
                | Case::Flood
                | Case::HeartbeatMidJob
                | Case::HeartbeatBurst
                | Case::WithdrawBehindReply
        ) {
            assert!(
                matches!(result, Ok(t) if t.text == "Olá." && t.language == "pt"),
                "{case:?}"
            );
            assert_eq!(
                registry.audio_transcribe_supply(PEER).is_none(),
                case == Case::WithdrawBehindReply
            );
        } else if matches!(
            case,
            Case::EmptyText | Case::BlankText | Case::EmptyOtherLanguage
        ) {
            // No speech, not a refusal; the node stays in the pool.
            assert!(matches!(result, Err(Failure::NoSpeech)), "{case:?}");
            assert!(registry.audio_transcribe_supply(PEER).is_some());
        } else if case == Case::MalformedLanguage {
            // A malformed code on speech is a terminal refusal (422).
            assert!(matches!(result, Err(Failure::Invalid)));
            assert!(registry.audio_transcribe_supply(PEER).is_some());
        } else if matches!(
            case,
            Case::OtherIdMidJob | Case::UnknownTypeMidJob | Case::AckMidJob | Case::BadFrameMidJob
        ) {
            // Lost at once, not by the timeout (which ends the segment at 60 s).
            assert!(matches!(result, Err(Failure::Unavailable)), "{case:?}");
            assert!(
                elapsed < std::time::Duration::from_secs(1),
                "{case:?} took {elapsed:?}"
            );
        } else if case == Case::HeartbeatsPastDeadline {
            // Skipped heartbeats (the last at 56 s) never extend the deadline.
            assert!(matches!(result, Err(Failure::Unavailable)));
            let deadline = std::time::Duration::from_secs(60);
            assert!(
                elapsed >= deadline && elapsed < deadline + std::time::Duration::from_secs(1),
                "{elapsed:?}"
            );
        } else if case == Case::WithdrawMidJob {
            // The heartbeat withdrew Whisper before the reply: the job is lost
            // (and cancelled), and its later result is not used.
            assert!(matches!(result, Err(Failure::Unavailable)));
            assert!(registry.audio_transcribe_supply(PEER).is_none());
        } else if let Case::Refused(code) = case {
            assert!(
                matches!(result, Err(failure) if failure == code.failure()),
                "{}",
                code.as_str()
            );
            // No code removes the node: it stays in the pool for a later job.
            assert!(
                registry.audio_transcribe_supply(PEER).is_some(),
                "{}",
                code.as_str()
            );
        } else {
            assert!(result.is_err());
        }
        // No refusal is silent and none is logged twice: every Invalid (a 422
        // for the caller) writes exactly one static line where it starts.
        let lines = warnings.take();
        let count = |line: &str| lines.iter().filter(|l| l.starts_with(line)).count();
        // Static words only: each such line is one of these, whole, with no
        // field.
        let rejections = [
            "audio rejected: supplier reply",
            "audio rejected: request frame",
            "audio rejected: language",
        ];
        assert!(
            lines
                .iter()
                .filter(|l| l.starts_with("audio rejected: "))
                .all(|l| rejections.contains(&l.as_str())),
            "{case:?}: {lines:?}"
        );
        if let Case::Refused(code) = case {
            assert!(
                lines
                    .iter()
                    .any(|line| line == "audio job refused by supplier code=")
                    && count("audio job refused by supplier") == 1,
                "{case:?}: {lines:?}"
            );
            assert_eq!(
                count("audio rejected: supplier reply"),
                invalid,
                "{}",
                code.as_str()
            );
        } else {
            assert!(count("audio rejected: ") == invalid, "{case:?}: {lines:?}");
        }
        if case == Case::MalformedLanguage {
            assert!(count("audio rejected: language") == 1, "{lines:?}");
        }
        assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_empty());
        assert!(relay.ready_waiters.lock().is_empty() && relay.sessions.is_empty());
    }
}

#[tokio::test]
async fn admission_and_identity_gates_precede_relay_open() {
    let (tx, live) = watch::channel(());
    for (scope, model, cost) in [
        ("chat", "teale/audio-auto", 0),
        (TASK, "other", 0),
        (TASK, "teale/audio-auto", 1),
    ] {
        assert!(
            AuthorizedWindow::from_admission(scope, model, cost, &[0; 2], live.clone()).is_err()
        );
    }
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let supplier = PublicKey::from(&StaticSecret::from([22; 32]));
    let dispatcher =
        AudioDispatcher::new(&registry, &scheduler, &relay, PEER, supplier, &identity).unwrap();
    let window = || {
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], live.clone())
            .unwrap()
    };
    // Audio supply, but not the pinned node id.
    registry.upsert_device("other-id".into(), PEER.into(), caps(&[]));
    registry.audio_heartbeat("other-id", true);
    assert!(dispatcher.transcribe(window()).await.is_err());
    // The pinned node with a chat model only, or with Whisper only in
    // loadedModels: neither advertises the audio capability.
    registry.upsert_device(PEER.into(), "test".into(), caps(&["chat"]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[MODEL]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    // Advertised, but probation, or departed.
    registry.upsert_device_with_tier(PEER.into(), "test".into(), caps(&[]), false, true);
    registry.audio_heartbeat(PEER, true);
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[]));
    registry.mark_departed(PEER);
    assert!(dispatcher.transcribe(window()).await.is_err());
    drop(tx);
    assert!(AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], live).is_err());
    assert!(out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn dropped_open_releases_waiter_and_single_flight_slot() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    register_mac(&registry, &relay, true).await;
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        PEER,
        PublicKey::from(&StaticSecret::from([22; 32])),
        &identity,
    )
    .unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = || {
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0; 2], lifetime.clone())
            .unwrap()
    };
    let mut first = Box::pin(dispatcher.transcribe(window()));
    tokio::select! {
        _ = &mut first => panic!("expected pending open"),
        event = out.recv() => assert!(event.unwrap().to_text().unwrap().contains("relayOpen")),
    }
    assert!(matches!(
        dispatcher.transcribe(window()).await,
        Err(Failure::Unavailable)
    ));
    assert!(out.try_recv().is_err() && registry.in_flight(PEER) == 1);
    drop(first);
    assert!(out
        .recv()
        .await
        .unwrap()
        .to_text()
        .unwrap()
        .contains("relayClose"));
    assert!(relay.audio.lock().is_empty() && relay.ready_waiters.lock().is_empty());
    assert!(registry.in_flight(PEER) == 0);
}

#[tokio::test(start_paused = true)]
async fn audio_pool_fails_over_only_within_the_requesters_pin_route() {
    use crate::pins;
    use serde_json::json;
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
    let (relay, out) = relay_with_outbox(&Default::default());
    let db = crate::db::open_in_memory().unwrap();
    db.lock().execute("INSERT INTO account_wallets (account_user_id,balance_credits,usdc_cents,created_at,updated_at) VALUES ('owner',0,0,1,1)", []).unwrap();
    let pin = pins::create_pin(&db, "synthetic", "owner").unwrap().pin_id;
    let primary = "11".repeat(32);
    let backup = "22".repeat(32);
    let client = "33".repeat(32);
    let other = "44".repeat(32);
    let key = |n| hex::encode(PublicKey::from(&StaticSecret::from([n; 32])).as_bytes());
    for (id, seed) in [
        (&primary, Some(31)),
        (&backup, Some(22)),
        (&client, None),
        (&other, None),
    ] {
        pins::submit_join(&db, &pin, id, id, None).unwrap();
        pins::approve_member(&db, &pin, id, "owner").unwrap();
        if let Some(seed) = seed {
            pins::update_member_endpoints(&db, &pin, id, "[]", "[]", &key(seed)).unwrap();
        } else {
            pins::update_member(&db, &pin, id, None, Some(false)).unwrap();
        }
    }
    let pilot = json!({"supplier_id":primary,"supplier_public_hex":key(31),
        "gateway_secret_hex":hex::encode([11;32]),"grant_sha256":"55".repeat(32),
        "expires_unix":(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()+300)});
    let private = json!({"pin_id":pin,"requesters":[
        {"device_id":client,"grant_sha256":"66".repeat(32),"fallback_suppliers":[
            {"supplier_id":backup,"supplier_public_hex":key(22)}]},
        {"device_id":other,"grant_sha256":"77".repeat(32)}]});
    let grants = configured_grants(
        &serde_json::to_vec(&pilot).unwrap(),
        Some(&serde_json::to_vec(&private).unwrap()),
        &registry,
        &scheduler,
        &relay,
        Some(&db),
    )
    .unwrap();
    let grant = |digest| {
        grants
            .0
            .iter()
            .find(|g| g.verifier == [digest; 32])
            .unwrap()
    };
    let (sender, lifetime) = watch::channel(());
    let segment = || AdmittedPcm {
        task: TASK,
        model: "teale/audio-auto",
        max_cost: 0,
        pcm: &[0, 0],
        lifetime: lifetime.clone(),
    };
    registry.upsert_device(backup.clone(), "backup".into(), caps(&[]));
    registry.audio_heartbeat(&backup, true);
    for digest in [0x55, 0x77] {
        assert!(matches!(
            grant(digest).peer.transcribe(segment()).await,
            Err(HttpFailure::Unavailable)
        ));
    }
    assert!(grant(0x55).pilot_slot.is_some());
    assert_eq!(grant(0x66).slot.available_permits(), NOTES_IN_PROGRESS);
    // The primary advertises, then never acknowledges relayOpen. No PCM is
    // delivered to it. The one authorized backup completes exactly one segment.
    registry.upsert_device(primary.clone(), "primary".into(), caps(&[]));
    registry.audio_heartbeat(&primary, true);
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: &primary,
        id: String::new(),
    };
    let start = tokio::time::Instant::now();
    let simulator = async {
        let open = wire.outgoing("relayOpen").await;
        wire.id = open["sessionID"].as_str().unwrap().to_owned();
        wire.outgoing("relayClose").await;
        wire.id.clear();
        wire.target = &backup;
        wire.simulate(Case::Success, sender.clone(), oneshot::channel().0)
            .await;
    };
    let (result, ()) = tokio::join!(grant(0x66).peer.transcribe(segment()), simulator);
    assert!(matches!(result,Ok(Segment::Speech{text,language}) if text=="Olá." && language=="pt"));
    assert!(start.elapsed() < WINDOW_TIMEOUT);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    // Keep the primary granted but offline. Revoking the selected backup
    // while its handshake is pending must terminate this attempt.
    registry.mark_departed(&primary);
    let mut in_flight = Box::pin(grant(0x66).peer.transcribe(segment()));
    assert!(futures_util::poll!(&mut in_flight).is_pending());
    wire.id.clear();
    let open = wire.outgoing("relayOpen").await;
    wire.id = open["sessionID"].as_str().unwrap().to_owned();
    pins::update_member_endpoints(&db, &pin, &backup, "[]", "[]", &key(99)).unwrap();
    let revoked_at = tokio::time::Instant::now();
    assert!(matches!(in_flight.await, Err(HttpFailure::Denied)));
    assert!(revoked_at.elapsed() <= std::time::Duration::from_secs(1));
    wire.finish().await;
    assert!(matches!(
        grant(0x66).peer.transcribe(segment()).await,
        Err(HttpFailure::Unavailable)
    ));
    assert!(wire.out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn audio_pool_capacity_and_departure_are_scoped_to_active_sessions() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = |name, seed| {
        registry.upsert_device(String::from(name), "test".into(), caps(&[]));
        registry.audio_heartbeat(name, true);
        AudioDispatcher::new(
            &registry,
            &scheduler,
            &relay,
            name,
            PublicKey::from(&StaticSecret::from([seed; 32])),
            &identity,
        )
        .unwrap()
    };
    let primary = dispatcher("primary", 22);
    let backup = dispatcher("backup", 33);
    let third = dispatcher("third", 44);
    let (_keep, lifetime) = watch::channel(());
    let window =
        AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0, 0], lifetime).unwrap();
    let end = whole(tokio::time::Instant::now() + WINDOW_TIMEOUT);
    let limits = Limits {
        per_supplier: 1,
        total: 2,
    };
    let active = || true;
    let mut first = Box::pin(primary.attempt(&window, end, limits, &active, None));
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(matches!(
        primary.attempt(&window, end, limits, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    let mut second = Box::pin(backup.attempt(&window, end, limits, &active, None));
    assert!(futures_util::poll!(&mut second).is_pending());
    assert!(matches!(
        third.attempt(&window, end, limits, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    assert_eq!(relay.audio.lock().len(), 2);
    relay.fail_audio(Some("primary"));
    assert!(matches!(first.await, Err(AttemptError::TryNext)));
    assert!(futures_util::poll!(&mut second).is_pending());
    assert_eq!(registry.in_flight("backup"), 1);
    drop(second);
    assert!(relay.audio.lock().is_empty() && relay.ready_waiters.lock().is_empty());
    assert_eq!(
        (registry.in_flight("primary"), registry.in_flight("backup")),
        (0, 0)
    );
    let events: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).collect();
    assert_eq!(events.len(), 4);
}

const PRIMARY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const BACKUP: &str = "2222222222222222222222222222222222222222222222222222222222222222";
/// Grant verifiers of the synthetic PIN below.
const PILOT: [u8; 32] = [0x55; 32];
const ROUTED: [u8; 32] = [0x66; 32];
const ALONE: [u8; 32] = [0x77; 32];

fn exchange_key(seed: u8) -> String {
    hex::encode(PublicKey::from(&StaticSecret::from([seed; 32])).as_bytes())
}

/// A synthetic PIN behind `relay`: the requester with grant `routed` sends
/// to `PRIMARY` (exchange key seed 31), then `BACKUP` (seed 22); another
/// requester (`ALONE`) and the pilot (`PILOT`) to the primary only.
fn synthetic_pin(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    routed: [u8; 32],
) -> (AudioGrants, crate::db::DbPool) {
    synthetic_pin_with_limit(registry, relay, routed, None).unwrap()
}

fn synthetic_pin_with_limit(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    routed: [u8; 32],
    empty_reasks: Option<u8>,
) -> anyhow::Result<(AudioGrants, crate::db::DbPool)> {
    configured_pin(registry, relay, routed, empty_reasks, &[])
}

fn configured_pin(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    routed: [u8; 32],
    empty_reasks: Option<u8>,
    qwen_suppliers: &[(&str, u8)],
) -> anyhow::Result<(AudioGrants, crate::db::DbPool)> {
    pin_with_routes(
        registry,
        relay,
        routed,
        empty_reasks,
        &[(BACKUP, 22)],
        qwen_suppliers,
    )
}

/// `configured_pin` with the routed requester's own Whisper backups.
fn pin_with_routes(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    routed: [u8; 32],
    empty_reasks: Option<u8>,
    backups: &[(&str, u8)],
    qwen_suppliers: &[(&str, u8)],
) -> anyhow::Result<(AudioGrants, crate::db::DbPool)> {
    use crate::pins;
    use serde_json::json;
    let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
    let db = crate::db::open_in_memory().unwrap();
    db.lock().execute("INSERT INTO account_wallets (account_user_id,balance_credits,usdc_cents,created_at,updated_at) VALUES ('owner',0,0,1,1)", []).unwrap();
    let pin = pins::create_pin(&db, "synthetic", "owner").unwrap().pin_id;
    let client = "33".repeat(32);
    let other = "44".repeat(32);
    for (id, seed) in [
        (PRIMARY, Some(31)),
        (BACKUP, Some(22)),
        (client.as_str(), None),
        (other.as_str(), None),
    ] {
        pins::submit_join(&db, &pin, id, id, None).unwrap();
        pins::approve_member(&db, &pin, id, "owner").unwrap();
        if let Some(seed) = seed {
            pins::update_member_endpoints(&db, &pin, id, "[]", "[]", &exchange_key(seed)).unwrap();
        } else {
            pins::update_member(&db, &pin, id, None, Some(false)).unwrap();
        }
    }
    let mut pilot = json!({"supplier_id":PRIMARY,"supplier_public_hex":exchange_key(31),
        "gateway_secret_hex":hex::encode([11;32]),"grant_sha256":hex::encode(PILOT),
        "expires_unix":(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()+300)});
    if let Some(limit) = empty_reasks {
        pilot["empty_reasks"] = json!(limit);
    }
    let pins = |route: &[(&str, u8)]| -> Vec<_> {
        route
            .iter()
            .map(|(id, seed)| json!({"supplier_id":id, "supplier_public_hex":exchange_key(*seed)}))
            .collect()
    };
    let mut private = json!({"pin_id":pin,"requesters":[
        {"device_id":client,"grant_sha256":hex::encode(routed),"fallback_suppliers":pins(backups)},
        {"device_id":other,"grant_sha256":hex::encode(ALONE)}]});
    if !qwen_suppliers.is_empty() {
        private["qwen_mandarin_requesters"] = json!([{"device_id":client, "grant_sha256":hex::encode(qwen_verifier()), "suppliers":pins(qwen_suppliers)}]);
    }
    let grants = configured_grants(
        &serde_json::to_vec(&pilot).unwrap(),
        Some(&serde_json::to_vec(&private).unwrap()),
        registry,
        &scheduler,
        relay,
        Some(&db),
    )?;
    Ok((grants, db))
}

fn advertise(registry: &Registry, id: &str) {
    registry.upsert_device(id.into(), "synthetic".into(), caps(&[]));
    registry.audio_heartbeat(id, true);
}

fn route(grants: &AudioGrants, verifier: [u8; 32]) -> &Arc<dyn AudioPeer> {
    &grants
        .0
        .iter()
        .find(|g| g.verifier == verifier)
        .unwrap()
        .peer
}

fn segment(lifetime: &watch::Receiver<()>) -> AdmittedPcm<'static> {
    AdmittedPcm {
        task: TASK,
        model: "teale/audio-auto",
        max_cost: 0,
        pcm: &[0, 0],
        lifetime: lifetime.clone(),
    }
}

fn speech(result: &Result<Segment, HttpFailure>, expected: &str, in_language: &str) -> bool {
    matches!(result, Ok(Segment::Speech { text, language })
        if text == expected && language == in_language)
}

fn result_json(request_id: &str, text: &str, language: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"audioResult": {
        "requestId": request_id, "text": text, "language": language}}))
    .unwrap()
}

impl<'a> Peer<'a> {
    fn new(
        registry: &'a Arc<Registry>,
        relay: &'a RelayHandle,
        out: mpsc::UnboundedReceiver<Message>,
    ) -> Self {
        Self {
            registry,
            relay,
            out,
            target: PRIMARY,
            id: String::new(),
        }
    }

    async fn answer(&mut self, target: &'a str, seed: u8, text: &str, language: &str) {
        let (mut noise, request) = self.accept(target, seed).await;
        assert_eq!(self.relay.audio.lock().len(), 1);
        assert_eq!(self.registry.in_flight(target), 1);
        self.reply(&mut noise, &result_json(&request, text, language))
            .await;
        self.outgoing("relayClose").await;
    }

    /// The next job for `target`, served up to its audio request: the relay
    /// open, the handshake as the supplier with key seed `seed`, its hello.
    /// Returns the supplier's transport and the request id.
    async fn accept(&mut self, target: &'a str, seed: u8) -> (noise::NoiseSession, String) {
        let (noise, id, _) = self.accept_pcm(target, seed).await;
        (noise, id)
    }

    async fn accept_pcm(
        &mut self,
        target: &'a str,
        seed: u8,
    ) -> (noise::NoiseSession, String, Vec<u8>) {
        let mut noise = self.offer(target, seed).await;
        let request = noise.decrypt(&self.packet().await).unwrap();
        let Ok(Frame::AudioRequest {
            request_id, pcm, ..
        }) = Frame::decode(&request, MAX_REQUEST)
        else {
            panic!("expected audio request")
        };
        (noise, request_id, STANDARD.decode(pcm).unwrap())
    }

    /// Deliver the hello, leaving the dispatcher unpolled at the PCM boundary.
    async fn offer(&mut self, target: &'a str, seed: u8) -> noise::NoiseSession {
        self.offer_hello(target, seed, FIXTURES).await
    }

    async fn offer_hello(
        &mut self,
        target: &'a str,
        seed: u8,
        fixtures: &str,
    ) -> noise::NoiseSession {
        self.target = target;
        self.id.clear();
        let open = self.outgoing("relayOpen").await;
        self.id = open["sessionID"].as_str().unwrap().into();
        self.inbound(IncomingRelayMessage::RelayReady(self.address()))
            .await;
        let msg1 = self.packet().await;
        let (msg2, keys, _) = noise::responder_complete(
            &StaticSecret::from([seed; 32]),
            &msg1[1..],
            StaticSecret::from([33; 32]),
            &[0; 12],
        )
        .unwrap();
        let mut handshake = vec![2];
        handshake.extend_from_slice(&msg2);
        self.data(&handshake, self.address()).await;
        let mut noise = noise::NoiseSession::new(keys);
        let hello = noise.encrypt(fixtures.lines().next().unwrap().as_bytes());
        self.data(&hello, self.address()).await;
        noise
    }

    /// The supplier's reply `json`, sealed in counter order, on this session.
    async fn reply(&self, noise: &mut noise::NoiseSession, json: &[u8]) {
        self.data(&noise.encrypt(json), self.address()).await;
    }

    /// The gateway gives up on `request_id`: its audioCancel, then the close.
    async fn cancelled(&mut self, noise: &mut noise::NoiseSession, request_id: &str) {
        let cancel = noise.decrypt(&self.packet().await).unwrap();
        assert!(matches!(
            Frame::decode(&cancel, MAX_REPLY),
            Ok(Frame::AudioCancel { request_id: id }) if id == request_id
        ));
        self.outgoing("relayClose").await;
    }
}

const REASK: &str = "audio empty window: asking again";
const RECOVERED: &str = "audio empty window: recovered text";
const RESENDING: &str = "audio request lost in flight: resending";
const NOT_RESENT: &str = "audio request lost in flight: not resent";
/// The wait for a reply while a resend remains.
const IN_FLIGHT: std::time::Duration = std::time::Duration::from_secs(20);

#[tokio::test(start_paused = true)]
async fn a_request_lost_in_flight_is_resent_once_to_the_backup() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    let supplier = async {
        // The relay closes the primary's session after the audio reached it.
        let (mut noise, request, original) = wire.accept_pcm(PRIMARY, 31).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;
        wire.cancelled(&mut noise, &request).await;
        let (mut noise, request, resent) = wire.accept_pcm(BACKUP, 22).await;
        assert_eq!(original, [42, 12, 7, 1]);
        assert_eq!(resent, original);
        wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(AdmittedPcm {
            pcm: &[42, 12, 7, 1],
            ..segment(&lifetime)
        }),
        supplier
    );
    assert!(speech(&result, "Olá.", "pt"));
    assert!(wire.out.try_recv().is_err());
    assert_eq!(warnings.take(), [RESENDING]);
    assert!(relay.audio.lock().is_empty() && relay.ready_waiters.lock().is_empty());
    assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(BACKUP) == 0);
    // The backup never opens its session: the primary, waiting behind it,
    // gets the resend after the backup's five seconds of setup.
    let start = tokio::time::Instant::now();
    let supplier = async {
        let (mut noise, request) = wire.accept(PRIMARY, 31).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;
        wire.cancelled(&mut noise, &request).await;
        wire.target = BACKUP;
        wire.id.clear();
        let open = wire.outgoing("relayOpen").await;
        wire.id = open["sessionID"].as_str().unwrap().into();
        wire.outgoing("relayClose").await;
        let (mut noise, request) = wire.accept(PRIMARY, 31).await;
        wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(speech(&result, "Olá.", "pt"));
    let elapsed = start.elapsed();
    let setup = std::time::Duration::from_secs(5);
    assert!(elapsed >= setup && elapsed < setup * 2, "{elapsed:?}");
    assert_eq!(warnings.take(), [RESENDING]);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_window_lost_on_both_attempts_is_unavailable_within_its_budget() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    // Both sessions closed by the relay once the audio is out: two losses,
    // one resend, then 503 at once.
    let start = tokio::time::Instant::now();
    let supplier = async {
        for (target, seed) in [(PRIMARY, 31), (BACKUP, 22)] {
            let (mut noise, request) = wire.accept(target, seed).await;
            wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                .await;
            wire.cancelled(&mut noise, &request).await;
        }
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(matches!(result, Err(HttpFailure::Unavailable)));
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(warnings.take(), [RESENDING, NOT_RESENT]);
    // Both silent: the primary's request is lost at 20 s, and the resend
    // has the rest of the window's 60 s, not 60 s of its own.
    let start = tokio::time::Instant::now();
    let supplier = async {
        let mut lost = Vec::new();
        for (target, seed) in [(PRIMARY, 31), (BACKUP, 22)] {
            let (mut noise, request) = wire.accept(target, seed).await;
            wire.cancelled(&mut noise, &request).await;
            lost.push(start.elapsed());
        }
        lost
    };
    let (result, lost) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(matches!(result, Err(HttpFailure::Unavailable)));
    let second = std::time::Duration::from_secs(1);
    assert!(
        lost[0] >= IN_FLIGHT && lost[0] < IN_FLIGHT + second,
        "{lost:?}"
    );
    assert!(
        lost[1] >= WINDOW_TIMEOUT && lost[1] < WINDOW_TIMEOUT + second,
        "{lost:?}"
    );
    assert!(start.elapsed() < WINDOW_TIMEOUT + second);
    // The second ended with the window, not as a loss.
    assert_eq!(warnings.take(), [RESENDING]);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_primary_leaves_time_for_the_backup() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    let start = tokio::time::Instant::now();
    let supplier = async {
        // The primary takes the audio and never answers (the outage's
        // 59.9 s stall). Heartbeats keep coming and do not extend its time.
        let (mut noise, request) = wire.accept(PRIMARY, 31).await;
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_secs(9)).await;
            wire.reply(&mut noise, &mac_heartbeat_json(true)).await;
        }
        wire.cancelled(&mut noise, &request).await;
        let lost = start.elapsed();
        let (mut noise, request) = wire.accept(BACKUP, 22).await;
        wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
        lost
    };
    let (result, lost) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    let second = std::time::Duration::from_secs(1);
    assert!(speech(&result, "Olá.", "pt"));
    assert!(lost >= IN_FLIGHT && lost < IN_FLIGHT + second, "{lost:?}");
    assert!(start.elapsed() < IN_FLIGHT + second);
    assert_eq!(warnings.take(), [RESENDING]);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn with_one_supplier_the_resend_goes_to_the_same_supplier() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    // The pilot and a PIN requester without backups: the primary alone.
    for verifier in [PILOT, ALONE] {
        let supplier = async {
            // A reply that fails authentication: lost, not refused.
            let (mut noise, first) = wire.accept(PRIMARY, 31).await;
            let mut packet = noise.encrypt(&result_json(&first, "Olá.", "pt"));
            packet.pop();
            wire.data(&packet, wire.address()).await;
            wire.cancelled(&mut noise, &first).await;
            let session = wire.id.clone();
            let (mut noise, second) = wire.accept(PRIMARY, 31).await;
            assert!(wire.id != session && second != first);
            wire.reply(&mut noise, &result_json(&second, "Olá.", "pt"))
                .await;
            wire.outgoing("relayClose").await;
        };
        let (result, ()) = tokio::join!(
            route(&grants, verifier).transcribe(segment(&lifetime)),
            supplier
        );
        assert!(speech(&result, "Olá.", "pt"));
        assert_eq!(warnings.take(), [RESENDING]);
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_replies_are_never_resent() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    // With a backup ready and the resend unused, only an empty result is asked again.
    let replies = ErrorCode::ALL
        .into_iter()
        .filter(|code| *code != ErrorCode::Busy)
        .flat_map(|code| [(Some(code), "", false), (Some(code), "", true)])
        .chain([
            (None, "", false),
            (None, " \n ", false),
            (None, "Olá.", false),
        ]);
    for (code, text, after_empty) in replies {
        let supplier = async {
            if after_empty {
                wire.answer(PRIMARY, 31, "", "pt").await;
            }
            let (mut noise, request) = wire.accept(PRIMARY, 31).await;
            let reply = match code {
                Some(code) => Frame::AudioError {
                    request_id: request,
                    code,
                }
                .encode()
                .unwrap(),
                None => result_json(&request, text, "pt"),
            };
            wire.reply(&mut noise, &reply).await;
            // No audioCancel, and no relayOpen to the backup after the close.
            wire.outgoing("relayClose").await;
            if code.is_none() && text.trim().is_empty() {
                for _ in 0..2 {
                    wire.answer(PRIMARY, 31, text, "pt").await;
                }
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(segment(&lifetime)),
            supplier
        );
        match code.map(ErrorCode::failure) {
            Some(Failure::Invalid) => assert!(matches!(result, Err(HttpFailure::Invalid))),
            Some(_) => assert!(matches!(result, Err(HttpFailure::Unavailable))),
            None if text == "Olá." => assert!(speech(&result, "Olá.", "pt")),
            None => assert!(matches!(result, Ok(Segment::NoSpeech))),
        }
        assert!(wire.out.try_recv().is_err(), "{code:?} {text:?}");
        let lines = warnings.take();
        let reasks = lines.iter().filter(|line| line.as_str() == REASK).count();
        assert_eq!(
            reasks,
            if code.is_none() && text.trim().is_empty() {
                2
            } else {
                usize::from(after_empty)
            }
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("audio request lost")),
            "{code:?}: {lines:?}"
        );
        assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(BACKUP) == 0);
    }
}

#[tokio::test(start_paused = true)]
async fn busy_then_success_leaves_the_resend_unused() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    let busy = |request: String| {
        Frame::AudioError {
            request_id: request,
            code: ErrorCode::Busy,
        }
        .encode()
        .unwrap()
    };
    // Busy, then the backup answers.
    let supplier = async {
        let (mut noise, request) = wire.accept(PRIMARY, 31).await;
        wire.reply(&mut noise, &busy(request)).await;
        wire.outgoing("relayClose").await;
        let (mut noise, request) = wire.accept(BACKUP, 22).await;
        wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(speech(&result, "Olá.", "pt"));
    assert_eq!(warnings.take(), ["audio job refused by supplier code="]);
    // Busy, then the backup loses the request: the resend is still there,
    // and with no one after the backup it goes back to the backup.
    let supplier = async {
        let (mut noise, request) = wire.accept(PRIMARY, 31).await;
        wire.reply(&mut noise, &busy(request)).await;
        wire.outgoing("relayClose").await;
        let (mut noise, request) = wire.accept(BACKUP, 22).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;
        wire.cancelled(&mut noise, &request).await;
        let (mut noise, request) = wire.accept(BACKUP, 22).await;
        wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(speech(&result, "Olá.", "pt"));
    assert_eq!(
        warnings.take(),
        ["audio job refused by supplier code=", RESENDING]
    );
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn late_or_replayed_replies_from_an_abandoned_attempt_are_never_delivered() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    for replayed in [false, true] {
        let supplier = async {
            let (mut noise, request) = wire.accept(PRIMARY, 31).await;
            wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                .await;
            wire.cancelled(&mut noise, &request).await;
            // The primary answers anyway, after the gateway gave up on it.
            let late = noise.encrypt(&result_json(&request, "Tarde.", "pt"));
            let abandoned = wire.address();
            let (mut noise, request) = wire.accept(BACKUP, 22).await;
            wire.data(&late, abandoned.clone()).await;
            if replayed {
                // The same bytes on the live session, as if from the backup:
                // they do not authenticate, and the resend is spent.
                wire.data(&late, wire.address()).await;
                wire.cancelled(&mut noise, &request).await;
            } else {
                wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
                    .await;
                wire.outgoing("relayClose").await;
            }
            // Again once the window is over: nothing is listening.
            wire.data(&late, abandoned).await;
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(segment(&lifetime)),
            supplier
        );
        if replayed {
            assert!(matches!(result, Err(HttpFailure::Unavailable)));
            assert_eq!(warnings.take(), [RESENDING, NOT_RESENT]);
        } else {
            // One result, the backup's, once.
            assert!(speech(&result, "Olá.", "pt"));
            assert_eq!(warnings.take(), [RESENDING]);
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(BACKUP) == 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_supplier_that_leaves_or_withdraws_mid_job_loses_the_request() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    for left in [true, false] {
        advertise(&registry, PRIMARY);
        let supplier = async {
            let (mut noise, request) = wire.accept(PRIMARY, 31).await;
            if left {
                let event = serde_json::json!({"peerLeft": {"nodeID": PRIMARY, "displayName": ""}});
                wire.inbound(IncomingRelayMessage::parse(&event.to_string()).unwrap())
                    .await;
            } else {
                // Its heartbeat on a chat session, without the audio advert.
                let chat = RelaySessionPayload {
                    from_node_id: PRIMARY.into(),
                    to_node_id: wire.relay.node_id().into(),
                    session_id: "0d9c1f4e-7b2a-4c3d-9e8f-1a2b3c4d5e6f".into(),
                };
                wire.data(&mac_heartbeat_json(false), chat).await;
            }
            wire.cancelled(&mut noise, &request).await;
            let (mut noise, request) = wire.accept(BACKUP, 22).await;
            wire.reply(&mut noise, &result_json(&request, "Olá.", "pt"))
                .await;
            wire.outgoing("relayClose").await;
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(segment(&lifetime)),
            supplier
        );
        assert!(speech(&result, "Olá.", "pt"), "left: {left}");
        assert_eq!(warnings.take(), [RESENDING], "left: {left}");
        assert!(registry.audio_transcribe_supply(PRIMARY).is_none());
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test]
async fn detected_language_codes_and_scripts_through_http() {
    use crate::handlers::audio_http::{post_short_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    // No backup: with none to follow, the primary's setup is not cut to
    // 5 seconds, which a stand-in on a starved test thread can outlast.
    let (grants, _db) = pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[]).unwrap();
    let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
    let mut wire = Peer::new(&registry, &relay, out);
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    // The registry's 30-second staleness runs on the wall clock: keep the
    // Mac fresh within each note too, as its discover responses do.
    let fresh = registry.clone();
    tokio::spawn(async move {
        loop {
            fresh.upsert_device(PRIMARY.into(), "synthetic".into(), caps(&[]));
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });

    // Each reply goes through the wire decoder, dispatcher, pool and HTTP text screen.
    for (code, sentence) in [
        ("pt", Some("A mesa é baixa.")),
        ("en", Some("The lamp is green.")),
        ("zh", Some("窗边开着两朵花。")),
        ("es", Some("La caja está vacía.")),
        ("haw", Some("He liʻiliʻi ka pahu.")),
        ("yue", Some("今日落雨喇。")),
        ("ja", Some("この箱にはペンが三本あります。")),
        ("ar", Some("فتحت الب\u{200d}اب.")),
        ("he", Some("א\u{200c}ל תשכחו את התיק.")),
        ("hi", Some("खिड़की खुली है।")),
        ("th", Some("บนโต๊ะมีแก้วสองใบ")),
        ("ko", Some("창가에 꽃이 피었어요.")),
        ("ru", Some("За окном тихо.")),
        ("zz", Some("A new code.")),
        ("", None),
        ("PT", None),
        ("engl", None),
        ("p1", None),
        ("zh-CN", None),
        ("other", None),
        ("a", None),
        ("é", None),
    ] {
        for text in [sentence.unwrap_or("A word."), " \t\n"] {
            advertise(&registry, PRIMARY);
            let ((status, body), ()) =
                tokio::join!(post_short_note(grant), wire.answer(PRIMARY, 31, text, code));
            let (expected_status, expected_body) = if text.trim().is_empty() {
                (
                    StatusCode::OK,
                    json!({"status":"no_speech", "text":"", "language":null, "cost":0}),
                )
            } else if sentence.is_some() {
                (
                    StatusCode::OK,
                    json!({"status":"ok", "text":text, "language":code, "cost":0}),
                )
            } else {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"error":"invalid_audio"}),
                )
            };
            assert_eq!((status, body), (expected_status, expected_body), "{code:?}");
            let lines = warnings.take();
            if expected_status == StatusCode::UNPROCESSABLE_ENTITY {
                assert_eq!(lines, ["audio rejected: language"], "{code:?}");
            } else {
                assert!(lines.is_empty(), "{code:?}: {lines:?}");
            }
        }
    }
}

mod transcript_screen {
    include!("audio_transcript_tests.rs");
}

/// PR 434's note rules, end to end through a pool route: a window without
/// speech is skipped first, in the middle and last; the first speech
/// window's language is the note's; empty text is no speech in any
/// language. One window is lost and resent, one meets `busy`.
#[tokio::test]
async fn pr434_note_cases_pass_through_the_pool() {
    check_pool_note(Some(0)).await;
}

#[tokio::test]
async fn the_default_http_route_skips_empty_windows_when_reask_setup_fails() {
    check_pool_note(None).await;
}

async fn check_pool_note(empty_reasks: Option<u8>) {
    use crate::handlers::audio_http::{admit, inference};
    use axum::{
        body::{to_bytes, Body},
        extract::Request,
        http::StatusCode,
        middleware::{self, Next},
        response::{IntoResponse, Response},
        routing::post,
        Router,
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    const TOKEN: &str = "disposable-offline-pool-fixture";
    async fn auth(mut req: Request, next: Next) -> Response {
        if let Err(failure) = admit(&mut req) {
            return failure.into_response();
        }
        next.run(req).await
    }
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin_with_limit(
        &registry,
        &relay,
        Sha256::digest(TOKEN).into(),
        empty_reasks,
    )
    .unwrap();
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    // The pinned synthetic eight-window note of the HTTP tests.
    let ogg = std::fs::read("tests/fixtures/teale-audio/synthetic-121.ogg").unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&ogg)),
        "d39f0eeadc702e3c929a8fd15004617243c84d297a6bfa76ff85378d86d3f8c4"
    );
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async { StatusCode::IM_A_TEAPOT }).route_layer(middleware::from_fn(inference)),
        )
        .layer(middleware::from_fn(auth));
    let request = Request::builder()
        .uri("/v1/chat/completions")
        .method("POST")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("teale-task", TASK)
        .header("teale-model", "teale/audio-auto")
        .header("teale-max-cost", "0")
        .header("content-type", "audio/ogg")
        .header("content-length", ogg.len())
        .extension(grants.clone())
        .body(Body::from(ogg))
        .unwrap();
    let note = async {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        )
    };
    let mut wire = Peer {
        relay: &relay,
        registry: &registry,
        out,
        target: PRIMARY,
        id: String::new(),
    };
    let supplier = async {
        for window in 0..8 {
            let (mut noise, request) = wire.accept(PRIMARY, 31).await;
            let (text, language) = match window {
                1 => ("segment-1", "yue"),
                2 => ("segment-2", "pt"),
                3 => ("", ""),
                4 => {
                    wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                        .await;
                    wire.cancelled(&mut noise, &request).await;
                    let late = noise.encrypt(&result_json(&request, "segment-4", "pt"));
                    let abandoned = wire.address();
                    let (mut noise, request) = wire.accept(BACKUP, 22).await;
                    wire.data(&late, abandoned).await;
                    wire.reply(&mut noise, &result_json(&request, "segment-4", "pt"))
                        .await;
                    wire.outgoing("relayClose").await;
                    continue;
                }
                5 => {
                    let busy = Frame::AudioError {
                        request_id: request,
                        code: ErrorCode::Busy,
                    };
                    wire.reply(&mut noise, &busy.encode().unwrap()).await;
                    wire.outgoing("relayClose").await;
                    let (mut noise, request) = wire.accept(BACKUP, 22).await;
                    wire.reply(&mut noise, &result_json(&request, "segment-5", "en"))
                        .await;
                    wire.outgoing("relayClose").await;
                    continue;
                }
                6 => (" \n ", "pt"),
                // The first and the last window: no speech.
                _ => ("", "pt"),
            };
            wire.reply(&mut noise, &result_json(&request, text, language))
                .await;
            wire.outgoing("relayClose").await;
            if empty_reasks.is_none() && text.trim().is_empty() {
                wire.offer(PRIMARY, 31).await;
                wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                    .await;
                wire.outgoing("relayClose").await;
            }
        }
    };
    // These synthetic suppliers stay online while the real decoder processes the note.
    // Refresh discovery as an online receiver would, including between windows.
    let refresh = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            advertise(&registry, PRIMARY);
            advertise(&registry, BACKUP);
        }
    };
    let ((status, body), ()) = tokio::select! {
        result = async { tokio::join!(note, supplier) } => result,
        _ = refresh => unreachable!(),
    };
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({"status": "ok", "text": "segment-1 segment-2 segment-4 segment-5",
            "language": "yue", "cost": 0})
    );
    let refused = "audio job refused by supplier code=";
    let unsent = "audio empty window: re-ask session failed before send";
    if empty_reasks.is_none() {
        assert_eq!(
            warnings.take(),
            [unsent, unsent, RESENDING, refused, unsent, unsent]
        );
    } else {
        assert_eq!(warnings.take(), [RESENDING, refused]);
    }
    assert!(wire.out.try_recv().is_err());
}

mod cross_family_ordering {
    use super::*;
    use crate::pins;

    #[derive(Clone, Copy)]
    enum Scenario {
        RefusalThenClose,
        PlainRefusal,
        NonfreeReannouncement,
        BusyAtCapacity,
        WithdrawalThenReply,
        RegistrationWithdraws,
        LateFirstReply,
        TimelyReplyPolledLate,
        ResultThenDeparture,
        ResultThenWithdrawal,
        ResultThenBadFrame,
        QuietWithdrawal,
        BusyThenWithdrawal,
        NonfreeThenClose,
        WrongModelOffer,
        ResultAfterRevocation,
    }

    // Drive a single task explicitly so that two events can arrive in wire order
    // before the dispatcher next runs. All events and clocks are in process.
    async fn check(scenario: Scenario) {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, db) = synthetic_pin(&registry, &relay, ROUTED);
        advertise(&registry, PRIMARY);
        advertise(&registry, BACKUP);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        let mut job = route(&grants, ROUTED).transcribe(segment(&lifetime));
        let (mut transport, request) = tokio::select! {
            _ = &mut job => panic!("job ended before primary got its request"),
            accepted = wire.accept(PRIMARY, 31) => accepted,
        };
        match scenario {
            Scenario::RefusalThenClose | Scenario::PlainRefusal => {
                let reply = Frame::AudioError {
                    request_id: request,
                    code: ErrorCode::InvalidAudio,
                };
                wire.reply(&mut transport, &reply.encode().unwrap()).await;
                if matches!(scenario, Scenario::RefusalThenClose) {
                    wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                        .await;
                }
            }
            Scenario::NonfreeReannouncement
            | Scenario::NonfreeThenClose
            | Scenario::WrongModelOffer => {
                let mut offer: serde_json::Value =
                    serde_json::from_str(FIXTURES.lines().next().unwrap()).unwrap();
                assert_eq!(offer["audioHello"]["maxCost"], 0);
                if matches!(scenario, Scenario::WrongModelOffer) {
                    offer["audioHello"]["model"] = serde_json::json!("other");
                } else {
                    offer["audioHello"]["maxCost"] = serde_json::json!(1);
                }
                wire.reply(&mut transport, &serde_json::to_vec(&offer).unwrap())
                    .await;
            }
            Scenario::BusyAtCapacity | Scenario::BusyThenWithdrawal => {
                let Some(teale_protocol::ClusterMessage::Heartbeat(mut reported)) =
                    teale_protocol::ClusterMessage::parse(&mac_heartbeat_json(true))
                else {
                    panic!("expected heartbeat")
                };
                reported.queue_depth = SchedulerConfig::default().max_queue_depth;
                registry.apply_heartbeat(PRIMARY, &reported);
                let busy = Frame::AudioError {
                    request_id: request,
                    code: ErrorCode::Busy,
                };
                wire.reply(&mut transport, &busy.encode().unwrap()).await;
            }
            Scenario::WithdrawalThenReply => {
                wire.reply(&mut transport, &mac_heartbeat_json(false)).await;
                wire.reply(&mut transport, &result_json(&request, "primary", "en"))
                    .await;
            }
            Scenario::RegistrationWithdraws => {
                // This is the discovery handler's update for an enrolled node.
                registry.audio_registration(PRIMARY, &serde_json::json!({"capabilities": {}}));
                assert!(registry.audio_transcribe_supply(PRIMARY).is_none());
                tokio::task::yield_now().await;
                wire.reply(&mut transport, &result_json(&request, "primary", "en"))
                    .await;
            }
            Scenario::QuietWithdrawal => {
                registry.audio_registration(PRIMARY, &serde_json::json!({"capabilities": {}}));
                advertise(&registry, PRIMARY);
            }
            Scenario::TimelyReplyPolledLate
            | Scenario::ResultThenDeparture
            | Scenario::ResultThenWithdrawal
            | Scenario::ResultThenBadFrame
            | Scenario::ResultAfterRevocation => {
                if matches!(scenario, Scenario::ResultThenDeparture) {
                    wire.reply(&mut transport, &mac_heartbeat_json(true)).await;
                }
                // A revoked pair must be rejected before interpreting the language.
                let language = if matches!(scenario, Scenario::ResultAfterRevocation) {
                    "other"
                } else {
                    "en"
                };
                wire.reply(&mut transport, &result_json(&request, "primary", language))
                    .await;
                match scenario {
                    Scenario::TimelyReplyPolledLate => tokio::time::advance(IN_FLIGHT).await,
                    Scenario::ResultThenDeparture => wire.relay.fail_audio(Some(PRIMARY)),
                    Scenario::ResultThenWithdrawal => registry
                        .audio_registration(PRIMARY, &serde_json::json!({"capabilities": {}})),
                    Scenario::ResultThenBadFrame => wire.reply(&mut transport, b"?").await,
                    Scenario::ResultAfterRevocation => {
                        let pin: String = db
                            .lock()
                            .query_row("SELECT pin_id FROM pins", [], |row| row.get(0))
                            .unwrap();
                        pins::update_member_endpoints(
                            &db,
                            &pin,
                            PRIMARY,
                            "[]",
                            "[]",
                            &exchange_key(99),
                        )
                        .unwrap();
                    }
                    _ => unreachable!(),
                }
            }
            Scenario::LateFirstReply => {
                tokio::time::advance(IN_FLIGHT + std::time::Duration::from_secs(1)).await;
                wire.reply(&mut transport, &result_json(&request, "late", "en"))
                    .await;
            }
        }
        if matches!(scenario, Scenario::NonfreeThenClose) {
            wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                .await;
        }
        if matches!(scenario, Scenario::BusyThenWithdrawal) {
            registry.audio_heartbeat(PRIMARY, false);
        }
        let state = match futures_util::poll!(&mut job) {
            std::task::Poll::Pending => "pending",
            std::task::Poll::Ready(Ok(Segment::Speech { .. })) => "speech",
            std::task::Poll::Ready(Ok(Segment::NoSpeech)) => "no speech",
            std::task::Poll::Ready(Err(HttpFailure::Denied)) => "denied",
            std::task::Poll::Ready(Err(HttpFailure::Invalid)) => "invalid",
            std::task::Poll::Ready(Err(HttpFailure::Unavailable)) => "unavailable",
            std::task::Poll::Ready(Err(_)) => "other error",
        };
        let mut events = Vec::new();
        while let Ok(message) = wire.out.try_recv() {
            let item: serde_json::Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let (kind, data) = item.as_object().unwrap().iter().next().unwrap();
            let label = match kind.as_str() {
                "relayData" => {
                    let bytes = STANDARD.decode(data["data"].as_str().unwrap()).unwrap();
                    let frame = transport.decrypt(&bytes).unwrap();
                    assert!(matches!(
                        Frame::decode(&frame, MAX_REPLY),
                        Ok(Frame::AudioCancel { .. })
                    ));
                    "cancel"
                }
                "relayClose" => "close",
                "relayOpen" if data["toNodeID"] == BACKUP => "open backup",
                _ => "unexpected",
            };
            events.push(label);
        }
        let expected = match scenario {
            Scenario::RefusalThenClose | Scenario::PlainRefusal => ("invalid", vec!["close"]),
            Scenario::ResultAfterRevocation => ("denied", vec!["close"]),
            Scenario::WithdrawalThenReply
            | Scenario::TimelyReplyPolledLate
            | Scenario::ResultThenDeparture
            | Scenario::ResultThenWithdrawal
            | Scenario::ResultThenBadFrame => ("speech", vec!["close"]),
            Scenario::NonfreeReannouncement
            | Scenario::NonfreeThenClose
            | Scenario::WrongModelOffer => ("invalid", vec!["cancel", "close"]),
            Scenario::BusyAtCapacity | Scenario::BusyThenWithdrawal => {
                ("pending", vec!["close", "open backup"])
            }
            _ => ("pending", vec!["cancel", "close", "open backup"]),
        };
        assert_eq!((state, events), expected);
        if matches!(scenario, Scenario::ResultAfterRevocation) {
            assert!(!warnings
                .take()
                .iter()
                .any(|line| line == "audio rejected: language"));
        }
        if matches!(scenario, Scenario::PlainRefusal) {
            let recorded = warnings.take();
            assert_eq!(
                recorded
                    .iter()
                    .filter(|line| line.starts_with("audio rejected: "))
                    .count(),
                1,
                "{recorded:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn revocation_before_pcm_sends_only_a_close() {
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, db) = synthetic_pin(&registry, &relay, ROUTED);
        advertise(&registry, PRIMARY);
        advertise(&registry, BACKUP);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        let mut job = route(&grants, ROUTED).transcribe(segment(&lifetime));
        tokio::select! {
            _ = &mut job => panic!("job ended before hello"),
            _ = wire.offer(PRIMARY, 31) => (),
        }
        let pin: String = db
            .lock()
            .query_row("SELECT pin_id FROM pins", [], |row| row.get(0))
            .unwrap();
        pins::update_member_endpoints(&db, &pin, PRIMARY, "[]", "[]", &exchange_key(99)).unwrap();
        assert!(matches!(
            futures_util::poll!(&mut job),
            std::task::Poll::Ready(Err(HttpFailure::Denied))
        ));
        wire.finish().await;
        assert!(wire.out.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn departure_during_pre_send_membership_check_advances_without_pcm() {
        use crate::handlers::audio_relay::pool::{Pool, Route, Supplier};
        use std::sync::atomic::{AtomicBool, Ordering};
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let depart = Arc::new(AtomicBool::new(false));
        let trigger = depart.clone();
        let signal = relay.clone();
        let route = Route {
            service: teale_protocol::audio::Service::Whisper,
            limits: Limits::SINGLE,
            pool: Arc::new(Pool {
                registry: registry.clone(),
                scheduler: Arc::new(Scheduler::new(SchedulerConfig::default())),
                relay: relay.clone(),
                identity: StaticSecret::from([11; 32]),
                empty_reasks: 2,
                turns: Default::default(),
            }),
            suppliers: [(PRIMARY, 31), (BACKUP, 22)]
                .into_iter()
                .map(|(id, seed)| Supplier {
                    id: id.into(),
                    key: PublicKey::from(&StaticSecret::from([seed; 32])),
                })
                .collect(),
            eligible: Arc::new(move |supplier| {
                assert!(
                    signal.audio.try_lock().is_some(),
                    "membership check holds relay inbox lock"
                );
                if supplier.id == PRIMARY && trigger.swap(false, Ordering::SeqCst) {
                    signal.fail_audio(Some(PRIMARY));
                }
                true
            }),
        };
        advertise(&registry, PRIMARY);
        advertise(&registry, BACKUP);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        let supplier = async {
            wire.offer(PRIMARY, 31).await;
            depart.store(true, Ordering::SeqCst);
            wire.outgoing("relayClose").await;
            let (mut transport, id) = wire.accept(BACKUP, 22).await;
            wire.reply(&mut transport, &result_json(&id, "backup", "en"))
                .await;
            wire.finish().await;
        };
        let (result, ()) = tokio::join!(route.transcribe(segment(&lifetime)), supplier);
        assert!(speech(&result, "backup", "en"));
        assert!(wire.out.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn first_terminal_survives_subsequent_loss() {
        for scenario in [
            Scenario::ResultThenDeparture,
            Scenario::ResultThenWithdrawal,
            Scenario::ResultThenBadFrame,
        ] {
            check(scenario).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn withdrawal_wakes_a_silent_job_even_after_readvertising() {
        check(Scenario::QuietWithdrawal).await;
    }

    #[tokio::test(start_paused = true)]
    async fn busy_advances_at_capacity_even_after_withdrawal() {
        check(Scenario::BusyThenWithdrawal).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reply_cutoff_uses_arrival_time() {
        check(Scenario::TimelyReplyPolledLate).await;
        check(Scenario::LateFirstReply).await;
    }

    #[tokio::test(start_paused = true)]
    async fn policy_refusal_survives_transport_loss() {
        check(Scenario::NonfreeThenClose).await;
        check(Scenario::WrongModelOffer).await;
    }

    #[tokio::test(start_paused = true)]
    async fn selected_pair_revocation_precedes_queued_result() {
        check(Scenario::ResultAfterRevocation).await;
    }

    #[tokio::test(start_paused = true)]
    async fn nonfree_supplier_reannouncement_stops_dispatch() {
        check(Scenario::NonfreeReannouncement).await;
    }

    #[tokio::test(start_paused = true)]
    async fn pilot_only_keeps_final_refusal_when_primary_closes() {
        let registry = Registry::new(ReliabilityConfig::default());
        let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
        let (relay, out) = relay_with_outbox(&Default::default());
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        let pilot = serde_json::to_vec(&serde_json::json!({
            "supplier_id": PRIMARY, "supplier_public_hex": exchange_key(31),
            "gateway_secret_hex": hex::encode([11;32]), "grant_sha256": hex::encode(PILOT),
            "expires_unix": expiry
        }))
        .unwrap();
        let grants = configured_grants(&pilot, None, &registry, &scheduler, &relay, None).unwrap();
        advertise(&registry, PRIMARY);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        let mut job = route(&grants, PILOT).transcribe(segment(&lifetime));
        let (mut first, id) = tokio::select! {
            _ = &mut job => panic!("job ended before primary got its request"),
            accepted = wire.accept(PRIMARY, 31) => accepted,
        };
        let invalid = Frame::AudioError {
            request_id: id.clone(),
            code: ErrorCode::InvalidAudio,
        };
        wire.reply(&mut first, &invalid.encode().unwrap()).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;

        let result = match futures_util::poll!(&mut job) {
            std::task::Poll::Ready(outcome) => outcome,
            std::task::Poll::Pending => {
                let serve_retry = async {
                    wire.cancelled(&mut first, &id).await;
                    let (mut second, retry_id) = wire.accept(PRIMARY, 31).await;
                    assert_ne!(id, retry_id);
                    wire.reply(&mut second, &result_json(&retry_id, "from retry", "en"))
                        .await;
                    wire.finish().await;
                };
                let (outcome, ()) = tokio::join!(&mut job, serve_retry);
                outcome
            }
        };
        match result {
            Err(HttpFailure::Invalid) => (),
            Ok(Segment::Speech { text, .. }) => {
                panic!("expected invalid_audio, got speech: {text}")
            }
            _ => panic!("expected invalid_audio"),
        }
    }

    fn primary_only_grants(
        registry: &Arc<Registry>,
        relay: &RelayHandle,
        empty_reasks: Option<u8>,
    ) -> [(AudioGrants, [u8; 32]); 2] {
        let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
        let (_, db) = synthetic_pin(registry, relay, ROUTED);
        let pin_id: String = db
            .lock()
            .query_row("SELECT pin_id FROM pins", [], |row| row.get(0))
            .unwrap();
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        let mut pilot = serde_json::json!({
            "supplier_id": PRIMARY, "supplier_public_hex": exchange_key(31),
            "gateway_secret_hex": hex::encode([11;32]), "grant_sha256": hex::encode(PILOT),
            "expires_unix": expiry
        });
        if let Some(limit) = empty_reasks {
            pilot["empty_reasks"] = limit.into();
        }
        let pilot = serde_json::to_vec(&pilot).unwrap();
        let pin = serde_json::to_vec(&serde_json::json!({
            "pin_id": pin_id,
            "requesters":[{"device_id": "33".repeat(32), "grant_sha256": hex::encode(ROUTED)}]
        }))
        .unwrap();
        [(None, PILOT), (Some(pin.as_slice()), ROUTED)].map(|(network, credential)| {
            let grants =
                configured_grants(&pilot, network, registry, &scheduler, relay, Some(&db)).unwrap();
            (grants, credential)
        })
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_configs_keep_one_slot_and_retry_the_primary() {
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        advertise(&registry, PRIMARY);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        for (grants, credential) in primary_only_grants(&registry, &relay, None) {
            assert!(grants.0.iter().all(|g| g
                .pilot_slot
                .as_ref()
                .map(|pilot| pilot.available_permits())
                == (g.verifier == PILOT).then_some(1)
                && g.slot.available_permits() == NOTES_IN_PROGRESS
                && Arc::ptr_eq(&grants.0[0].slot, &g.slot)));
            let supplier = async {
                let (mut first, id) = wire.accept(PRIMARY, 31).await;
                wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                    .await;
                wire.cancelled(&mut first, &id).await;
                let (mut second, retry_id) = wire.accept(PRIMARY, 31).await;
                assert_ne!(id, retry_id);
                wire.reply(&mut second, &result_json(&retry_id, "once", "en"))
                    .await;
                wire.finish().await;
            };
            let (result, ()) = tokio::join!(
                route(&grants, credential).transcribe(segment(&lifetime)),
                supplier
            );
            assert!(speech(&result, "once", "en"));
            assert!(relay.audio.lock().is_empty() && relay.ready_waiters.lock().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_reasks_preserve_single_supplier_timeouts_and_empty_results() {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        advertise(&registry, PRIMARY);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        for (grants, credential) in primary_only_grants(&registry, &relay, Some(0)) {
            assert!(grants.0.iter().all(|g| g
                .pilot_slot
                .as_ref()
                .map(|pilot| pilot.available_permits())
                == (g.verifier == PILOT).then_some(1)
                && g.slot.available_permits() == NOTES_IN_PROGRESS
                && Arc::ptr_eq(&grants.0[0].slot, &g.slot)));
            for stall in [false, true] {
                let supplier = async {
                    if stall {
                        let (mut transport, id) = wire.accept(PRIMARY, 31).await;
                        let sent = tokio::time::Instant::now();
                        wire.cancelled(&mut transport, &id).await;
                        assert_eq!(sent.elapsed(), IN_FLIGHT);
                    }
                    wire.answer(PRIMARY, 31, "  ", "pt").await;
                };
                let (result, ()) = tokio::join!(
                    route(&grants, credential).transcribe(segment(&lifetime)),
                    supplier
                );
                assert!(matches!(result, Ok(Segment::NoSpeech)));
                assert_eq!(
                    warnings.take(),
                    if stall { vec![RESENDING] } else { vec![] }
                );
                assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn busy_when_primary_capacity_fills_advances_to_backup() {
        check(Scenario::BusyAtCapacity).await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_invalid_audio_has_the_documented_static_refusal_line() {
        check(Scenario::PlainRefusal).await;
    }

    #[tokio::test(start_paused = true)]
    async fn hello_arriving_after_setup_deadline_cannot_start_primary() {
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
        advertise(&registry, PRIMARY);
        advertise(&registry, BACKUP);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer {
            relay: &relay,
            registry: &registry,
            out,
            target: PRIMARY,
            id: String::new(),
        };
        let mut job = route(&grants, ROUTED).transcribe(segment(&lifetime));
        let prepare = async {
            let open = wire.outgoing("relayOpen").await;
            wire.id = open["sessionID"].as_str().unwrap().into();
            wire.inbound(IncomingRelayMessage::RelayReady(wire.address()))
                .await;
            let msg1 = wire.packet().await;
            let (msg2, keys, _) = noise::responder_complete(
                &StaticSecret::from([31; 32]),
                &msg1[1..],
                StaticSecret::from([33; 32]),
                &[0; 12],
            )
            .unwrap();
            let mut handshake = vec![2];
            handshake.extend_from_slice(&msg2);
            wire.data(&handshake, wire.address()).await;
            noise::NoiseSession::new(keys)
        };
        let mut transport = tokio::select! {
            _ = &mut job => panic!("job finished during setup"),
            transport = prepare => transport,
        };
        assert!(futures_util::poll!(&mut job).is_pending());
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        wire.reply(&mut transport, FIXTURES.lines().next().unwrap().as_bytes())
            .await;
        assert!(futures_util::poll!(&mut job).is_pending());
        let next = wire.out.try_recv().expect("expected primary close");
        let json: serde_json::Value = serde_json::from_str(next.to_text().unwrap()).unwrap();
        assert_eq!(
            json.as_object().unwrap().keys().next().unwrap(),
            "relayClose"
        );
        wire.id.clear();
        wire.target = BACKUP;
        wire.outgoing("relayOpen").await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_refusal_before_close_is_final() {
        check(Scenario::RefusalThenClose).await;
    }

    #[tokio::test(start_paused = true)]
    async fn queued_terminal_wins_when_audio_heartbeat_reveals_withdrawal() {
        check(Scenario::WithdrawalThenReply).await;
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_withdrawal_before_reply_advances_to_backup() {
        check(Scenario::RegistrationWithdraws).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reply_first_available_after_attempt_deadline_is_late() {
        check(Scenario::LateFirstReply).await;
    }
}

#[tokio::test(start_paused = true)]
async fn reasks_preserve_note_order_and_the_first_accepted_language() {
    use crate::handlers::audio_http::submit_windows;
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    let grant = grants.0.iter().find(|g| g.verifier == ROUTED).unwrap();
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let supplier = async {
        for (text, language) in [
            ("", "pt"),
            ("first", "en"),
            (" ", ""),
            ("middle", "pt"),
            ("", "pt"),
            ("", "pt"),
            ("last", "pt"),
        ] {
            wire.answer(PRIMARY, 31, text, language).await;
        }
    };
    let (note, ()) = tokio::join!(submit_windows(grant, &lifetime, &[true; 3]), supplier);
    assert_eq!(
        note.unwrap(),
        ("first middle last".into(), Some("en".into()))
    );
    assert_eq!(
        warnings.take(),
        [REASK, RECOVERED, REASK, RECOVERED, REASK, REASK, RECOVERED]
    );
    assert!(wire.out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn three_empty_answers_skip_one_window_and_silence_is_never_sent() {
    use crate::handlers::audio_http::submit_windows;
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    let grant = grants.0.iter().find(|g| g.verifier == PILOT).unwrap();
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let silent = submit_windows(grant, &lifetime, &[false]).await;
    assert_eq!(silent.unwrap(), (String::new(), None));
    assert!(wire.out.try_recv().is_err());
    let supplier = async {
        for text in ["", " ", "", "next"] {
            wire.answer(PRIMARY, 31, text, "pt").await;
        }
    };
    let (note, ()) = tokio::join!(
        submit_windows(grant, &lifetime, &[true, false, true]),
        supplier
    );
    assert_eq!(note.unwrap(), ("next".into(), Some("pt".into())));
    assert_eq!(warnings.take(), [REASK, REASK]);
    assert!(wire.out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn empty_reask_limit_is_checked_at_load_and_applies_to_the_pilot() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    assert!(synthetic_pin_with_limit(&registry, &relay, ROUTED, Some(3)).is_err());
    advertise(&registry, PRIMARY);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for limit in 0..=2 {
        let (grants, _db) =
            synthetic_pin_with_limit(&registry, &relay, ROUTED, Some(limit)).unwrap();
        let supplier = async {
            for _ in 0..=limit {
                wire.answer(PRIMARY, 31, "", "pt").await;
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, PILOT).transcribe(segment(&lifetime)),
            supplier
        );
        assert!(matches!(result, Ok(Segment::NoSpeech)));
        assert!(wire.out.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn a_reask_shares_the_windows_one_in_flight_resend() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for second_loss in [false, true] {
        let supplier = async {
            wire.answer(PRIMARY, 31, "", "pt").await;
            let (mut noise, request) = wire.accept(PRIMARY, 31).await;
            wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                .await;
            wire.cancelled(&mut noise, &request).await;
            if second_loss {
                wire.answer(BACKUP, 22, "", "pt").await;
                let (mut noise, request) = wire.accept(BACKUP, 22).await;
                wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                    .await;
                wire.cancelled(&mut noise, &request).await;
            } else {
                wire.answer(BACKUP, 22, "once", "en").await;
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(segment(&lifetime)),
            supplier
        );
        if second_loss {
            assert!(matches!(result, Err(HttpFailure::Unavailable)));
            assert_eq!(warnings.take(), [REASK, RESENDING, REASK, NOT_RESENT]);
        } else {
            assert!(speech(&result, "once", "en"));
            assert_eq!(warnings.take(), [REASK, RESENDING, RECOVERED]);
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_or_pair_revocation_between_asks_stops_before_open() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    for revoke_pair in [false, true] {
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, db) = synthetic_pin(&registry, &relay, ROUTED);
        advertise(&registry, PRIMARY);
        advertise(&registry, BACKUP);
        let (live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        let supplier = async {
            wire.answer(PRIMARY, 31, "", "pt").await;
            if revoke_pair {
                db.lock()
                    .execute(
                        "UPDATE pin_members SET status = 'disabled' WHERE device_id = ?1",
                        [PRIMARY],
                    )
                    .unwrap();
            } else {
                live.send(()).unwrap();
            }
        };
        let (result, ()) =
            tokio::join!(biased; route(&grants, ROUTED).transcribe(segment(&lifetime)), supplier);
        assert!(matches!(result, Err(HttpFailure::Denied)));
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert!(warnings.take().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_answering_supplier_passes_the_reask_to_the_next() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let supplier = async {
        wire.answer(PRIMARY, 31, "", "pt").await;
        registry.audio_heartbeat(PRIMARY, false);
        wire.answer(BACKUP, 22, "next supplier", "en").await;
    };
    let (result, ()) =
        tokio::join!(biased; route(&grants, ROUTED).transcribe(segment(&lifetime)), supplier);
    assert!(speech(&result, "next supplier", "en"));
    assert_eq!(warnings.take(), [REASK, RECOVERED]);
    assert!(wire.out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_nearly_spent_window_cannot_start_or_send_a_reask() {
    use std::time::Duration;
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for delay in [59, 57] {
        let start = tokio::time::Instant::now();
        let supplier = async {
            // A pilot has no later candidate and can spend this time in setup.
            tokio::time::advance(Duration::from_secs(delay)).await;
            wire.answer(PRIMARY, 31, "", "pt").await;
            if delay == 57 {
                // Enough time to open, but setup consumes the last usable second.
                wire.id.clear();
                let open = wire.outgoing("relayOpen").await;
                wire.id = open["sessionID"].as_str().unwrap().into();
                wire.outgoing("relayClose").await;
            }
        };
        let (result, ()) =
            tokio::join!(biased; route(&grants, PILOT).transcribe(segment(&lifetime)), supplier);
        assert!(matches!(result, Ok(Segment::NoSpeech)));
        assert!(start.elapsed() < WINDOW_TIMEOUT);
        assert!(warnings.take().is_empty() && wire.out.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn busy_on_a_reask_advances_without_spending_the_resend_or_logging_two_asks() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let supplier = async {
        wire.answer(PRIMARY, 31, "", "pt").await;
        let (mut noise, request_id) = wire.accept(PRIMARY, 31).await;
        let busy = Frame::AudioError {
            request_id,
            code: ErrorCode::Busy,
        };
        wire.reply(&mut noise, &busy.encode().unwrap()).await;
        wire.outgoing("relayClose").await;
        let (mut noise, request) = wire.accept(BACKUP, 22).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;
        wire.cancelled(&mut noise, &request).await;
        wire.answer(BACKUP, 22, "once", "en").await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(speech(&result, "once", "en"));
    assert_eq!(
        warnings.take(),
        [
            REASK,
            "audio job refused by supplier code=",
            RESENDING,
            RECOVERED
        ]
    );
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_reask_spends_twenty_seconds_and_later_asks_get_the_remainder() {
    use std::time::Duration;
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for reply in [true, false] {
        let start = tokio::time::Instant::now();
        let supplier = async {
            wire.answer(PRIMARY, 31, "", "pt").await;
            let (mut transport, id) = wire.accept(PRIMARY, 31).await;
            wire.cancelled(&mut transport, &id).await;
            assert_eq!(start.elapsed(), IN_FLIGHT);
            wire.answer(BACKUP, 22, "", "pt").await;
            let (mut transport, id) = wire.accept(BACKUP, 22).await;
            if reply {
                // The resend was used. A later ask can take more than 20 seconds.
                tokio::time::sleep_until(start + WINDOW_TIMEOUT - Duration::from_secs(1)).await;
                wire.reply(&mut transport, &result_json(&id, "once", "en"))
                    .await;
                wire.finish().await;
            } else {
                wire.cancelled(&mut transport, &id).await;
                assert_eq!(start.elapsed(), WINDOW_TIMEOUT);
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(segment(&lifetime)),
            supplier
        );
        if reply {
            assert!(speech(&result, "once", "en"));
            assert_eq!(warnings.take(), [REASK, RESENDING, REASK, RECOVERED]);
        } else {
            assert!(matches!(result, Err(HttpFailure::Unavailable)));
            assert_eq!(warnings.take(), [REASK, RESENDING, REASK]);
        }
        assert!(wire.out.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn a_timeout_before_an_empty_answer_leaves_no_resend_for_the_reask() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let supplier = async {
        let start = tokio::time::Instant::now();
        let (mut first, id) = wire.accept(PRIMARY, 31).await;
        wire.cancelled(&mut first, &id).await;
        assert_eq!(start.elapsed(), IN_FLIGHT);
        wire.answer(BACKUP, 22, "", "en").await;
        let (mut last, id) = wire.accept(BACKUP, 22).await;
        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
            .await;
        wire.cancelled(&mut last, &id).await;
    };
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).transcribe(segment(&lifetime)),
        supplier
    );
    assert!(matches!(result, Err(HttpFailure::Unavailable)));
    assert_eq!(warnings.take(), [RESENDING, REASK, NOT_RESENT]);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_queued_empty_answer_survives_later_transport_events() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let mut job = route(&grants, ROUTED).transcribe(segment(&lifetime));
    let (mut transport, id) = tokio::select! {
        _ = &mut job => panic!("expected a request"),
        accepted = wire.accept(PRIMARY, 31) => accepted,
    };
    // No dispatcher poll between the blank answer, unreadable tail, and close.
    wire.reply(&mut transport, &result_json(&id, " \t", "en"))
        .await;
    wire.data(&[0], wire.address()).await;
    wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
        .await;
    let supplier = async {
        wire.outgoing("relayClose").await;
        wire.answer(PRIMARY, 31, "recovered", "en").await;
    };
    let (result, ()) = tokio::join!(job, supplier);
    assert!(speech(&result, "recovered", "en"));
    assert_eq!(warnings.take(), [REASK, RECOVERED]);
    assert!(wire.out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_fresh_advert_cannot_take_its_predecessors_reask() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for credential in [PILOT, ROUTED] {
        let supplier = async {
            wire.answer(PRIMARY, 31, "", "pt").await;
            registry.audio_heartbeat(PRIMARY, false);
            registry.audio_heartbeat(PRIMARY, true);
            if credential == ROUTED {
                wire.answer(BACKUP, 22, "backup", "en").await;
            }
        };
        let (result, ()) = tokio::join!(biased; route(&grants, credential).transcribe(segment(&lifetime)), supplier);
        if credential == ROUTED {
            assert!(speech(&result, "backup", "en"));
            assert_eq!(warnings.take(), [REASK, RECOVERED]);
        } else {
            assert!(matches!(result, Ok(Segment::NoSpeech)));
            assert!(warnings.take().is_empty());
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_poll_during_reask_setup_keeps_the_previous_empty_answer() {
    use std::time::Duration;
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for delay in [58, 61] {
        let mut job = route(&grants, PILOT).transcribe(segment(&lifetime));
        let setup = async {
            wire.answer(PRIMARY, 31, "", "en").await;
            wire.offer(PRIMARY, 31).await;
        };
        tokio::select! {
            _ = &mut job => panic!("expected re-ask setup"),
            () = setup => (),
        }
        // The hello is queued, but the guarded send can no longer meet the floor.
        tokio::time::advance(Duration::from_secs(delay)).await;
        assert!(matches!(job.await, Ok(Segment::NoSpeech)));
        wire.finish().await;
        assert!(warnings.take().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn revoking_the_answering_pair_during_backup_setup_denies_the_reask() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, db) = synthetic_pin(&registry, &relay, ROUTED);
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let mut job = route(&grants, ROUTED).transcribe(segment(&lifetime));
    let setup = async {
        wire.answer(PRIMARY, 31, "", "en").await;
        registry.audio_heartbeat(PRIMARY, false);
        wire.offer(BACKUP, 22).await;
    };
    tokio::select! {
        biased;
        _ = &mut job => panic!("expected backup setup"),
        () = setup => (),
    }
    db.lock()
        .execute(
            "UPDATE pin_members SET status = 'disabled' WHERE device_id = ?1",
            [PRIMARY],
        )
        .unwrap();
    assert!(matches!(job.await, Err(HttpFailure::Denied)));
    wire.finish().await;
    assert!(warnings.take().is_empty());
}

// Review counterexample for reask-2.patch (append to gateway/src/audio_dispatch_tests.rs).
//
// The live shape: pilot only, one supplier, no PIN, default setting. The first
// ask comes back empty; the re-ask's session ends in setup, before any PCM is
// sent. On main this window is no speech (the first empty answer is final).
// The ticket's rule: an unsent re-ask leaves the earlier empty answer standing.
#[tokio::test(start_paused = true)]
async fn an_unsent_reask_that_fails_in_setup_keeps_the_empty_answer() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
    let (relay, out) = relay_with_outbox(&Default::default());
    let expiry = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    let pilot = serde_json::to_vec(&serde_json::json!({
        "supplier_id": PRIMARY, "supplier_public_hex": exchange_key(31),
        "gateway_secret_hex": hex::encode([11;32]), "grant_sha256": hex::encode(PILOT),
        "expires_unix": expiry
    }))
    .unwrap();
    let grants = configured_grants(&pilot, None, &registry, &scheduler, &relay, None).unwrap();
    advertise(&registry, PRIMARY);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let mut outcomes = Vec::new();
    for malformed_handshake in [false, true] {
        let supplier = async {
            wire.answer(PRIMARY, 31, "", "pt").await;
            // The re-ask's session: opened and ready, msg1 sent, no PCM yet.
            wire.id.clear();
            let open = wire.outgoing("relayOpen").await;
            wire.id = open["sessionID"].as_str().unwrap().into();
            wire.inbound(IncomingRelayMessage::RelayReady(wire.address()))
                .await;
            let _msg1 = wire.packet().await;
            if malformed_handshake {
                wire.data(&[2, 0], wire.address()).await;
            } else {
                // What a supplier that drops or rejects the session sends.
                wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                    .await;
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, PILOT).transcribe(segment(&lifetime)),
            supplier
        );
        let mut sent_pcm = false;
        while let Ok(message) = wire.out.try_recv() {
            sent_pcm |= message.to_text().unwrap().contains("relayData");
        }
        assert!(
            !sent_pcm,
            "the re-ask must not have sent anything after msg1"
        );
        assert!(relay.audio.lock().is_empty());
        outcomes.push(match result {
            Ok(Segment::NoSpeech) => "no speech".to_string(),
            Ok(Segment::Speech { .. }) => "speech".to_string(),
            Err(failure) => format!("{failure:?}"),
        });
        warnings.take();
    }
    assert_eq!(outcomes, ["no speech", "no speech"]);
}

fn qwen_segment(lifetime: &watch::Receiver<()>) -> AdmittedPcm<'static> {
    AdmittedPcm {
        task: teale_protocol::audio::QWEN_TASK,
        model: teale_protocol::audio::QWEN_MODEL,
        ..segment(lifetime)
    }
}

fn advertise_qwen(registry: &Registry, node: &str) {
    registry.upsert_device(node.into(), "synthetic".into(), caps(&[]));
    let hello: serde_json::Value =
        serde_json::from_str(QWEN_FIXTURES.lines().next().unwrap()).unwrap();
    let mut advert = hello["audioHello"].clone();
    advert.as_object_mut().unwrap().remove("maxCost");
    registry.audio_registration(
        node,
        &serde_json::json!({"capabilities":{"audioCapabilities":[advert]}}),
    );
}

impl<'a> Peer<'a> {
    async fn accept_qwen(&mut self, node: &'a str, seed: u8) -> (noise::NoiseSession, String) {
        let mut noise = self.offer_hello(node, seed, QWEN_FIXTURES).await;
        let bytes = noise.decrypt(&self.packet().await).unwrap();
        let Ok(Frame::AudioRequest {
            request_id,
            model,
            language,
            pcm,
        }) = Frame::decode(&bytes, MAX_REQUEST)
        else {
            panic!("missing explicit request")
        };
        assert_eq!(model, teale_protocol::audio::QWEN_MODEL);
        assert_eq!(language, "zh");
        assert!(teale_protocol::audio::valid_pcm(
            STANDARD.decode(pcm).unwrap().len()
        ));
        (noise, request_id)
    }
}

#[tokio::test(start_paused = true)]
async fn qwen_never_inherits_the_whisper_primary_and_requires_exact_first_hello() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) =
        configured_pin(&registry, &relay, ROUTED, Some(0), &[(BACKUP, 22)]).unwrap();
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    advertise_qwen(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    for grant in [PILOT, ROUTED, ALONE] {
        assert!(matches!(
            route(&grants, grant)
                .transcribe(qwen_segment(&lifetime))
                .await,
            Err(HttpFailure::Denied)
        ));
    }
    assert!(AuthorizedWindow::from_admission(
        teale_protocol::audio::QWEN_TASK,
        teale_protocol::audio::QWEN_MODEL,
        0,
        &[0, 0],
        lifetime.clone()
    )
    .is_err());
    let peer = route(&grants, qwen_verifier());
    assert!(matches!(
        peer.transcribe(segment(&lifetime)).await,
        Err(HttpFailure::Denied)
    ));
    assert!(matches!(
        peer.transcribe(qwen_segment(&lifetime)).await,
        Err(HttpFailure::Unavailable)
    ));
    assert!(wire.out.try_recv().is_err());
    // Positive heartbeat after the authoritative v1-only heartbeat.
    registry.update_audio_adverts(
        BACKUP,
        teale_protocol::audio::Adverts {
            whisper: false,
            qwen: true,
        },
    );
    let (result, ()) = tokio::join!(peer.transcribe(qwen_segment(&lifetime)), async {
        wire.offer(BACKUP, 22).await;
        wire.outgoing("relayClose").await; // no PCM sent after a Whisper hello
    });
    assert!(matches!(result, Err(HttpFailure::Invalid)));
    // Correct Qwen hello on a Whisper request also closes before PCM.
    advertise(&registry, PRIMARY);
    let (result, ()) = tokio::join!(
        route(&grants, PILOT).transcribe(segment(&lifetime)),
        async {
            wire.offer_hello(PRIMARY, 31, QWEN_FIXTURES).await;
            wire.outgoing("relayClose").await;
        }
    );
    assert!(matches!(result, Err(HttpFailure::Invalid)));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn qwen_requires_zh_even_on_empty_results_and_takes_one_matching_reply() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) =
        configured_pin(&registry, &relay, ROUTED, Some(0), &[(BACKUP, 22)]).unwrap();
    advertise_qwen(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for (text, lang) in [("", "en"), ("hello", "en"), ("", "zh"), ("你好。", "zh")] {
        let (result, ()) = tokio::join!(
            route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime)),
            async {
                let (mut chan, id) = wire.accept_qwen(BACKUP, 22).await;
                wire.reply(&mut chan, &result_json(&id, text, lang)).await;
                wire.reply(&mut chan, &result_json(&id, "duplicate", "zh"))
                    .await;
                wire.outgoing("relayClose").await;
            }
        );
        if lang != "zh" {
            assert!(matches!(result, Err(HttpFailure::Invalid)));
        } else if text.is_empty() {
            assert!(matches!(result, Ok(Segment::NoSpeech)));
        } else {
            assert!(speech(&result, text, "zh"));
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn qwen_retry_checks_the_next_pair_and_handles_requester_cancellation() {
    use teale_protocol::audio::Adverts;
    for scenario in ["busy", "timeout", "revoked", "withdrawn", "cancelled"] {
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, db) = configured_pin(
            &registry,
            &relay,
            ROUTED,
            Some(0),
            &[(BACKUP, 22), (PRIMARY, 31)],
        )
        .unwrap();
        advertise_qwen(&registry, BACKUP);
        advertise_qwen(&registry, PRIMARY);
        let (live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        let supplier = async {
            let (mut chan, id) = wire.accept_qwen(BACKUP, 22).await;
            if scenario == "cancelled" {
                live.send(()).unwrap();
                wire.cancelled(&mut chan, &id).await;
                return;
            }
            if scenario == "withdrawn" {
                registry.update_audio_adverts(
                    PRIMARY,
                    Adverts {
                        whisper: true,
                        qwen: false,
                    },
                );
            }
            if scenario == "timeout" {
                wire.cancelled(&mut chan, &id).await;
            } else {
                let busy = serde_json::json!({"audioError":{"requestId":id,"code":"busy"}});
                wire.reply(&mut chan, &serde_json::to_vec(&busy).unwrap())
                    .await;
                wire.outgoing("relayClose").await;
            }
            if scenario == "withdrawn" {
                return;
            }
            if scenario == "revoked" {
                wire.offer_hello(PRIMARY, 31, QWEN_FIXTURES).await;
                db.lock()
                    .execute(
                        "UPDATE pin_members SET status='disabled' WHERE device_id=?1",
                        [PRIMARY],
                    )
                    .unwrap();
                wire.outgoing("relayClose").await;
            } else {
                let (mut next, next_id) = wire.accept_qwen(PRIMARY, 31).await;
                assert_ne!(id, next_id);
                wire.reply(&mut next, &result_json(&next_id, "你好。", "zh"))
                    .await;
                wire.outgoing("relayClose").await;
            }
        };
        let (result, ()) = tokio::join!(biased; route(&grants,qwen_verifier()).transcribe(qwen_segment(&lifetime)), supplier);
        match scenario {
            "withdrawn" => assert!(matches!(result, Err(HttpFailure::Unavailable))),
            "revoked" | "cancelled" => assert!(matches!(result, Err(HttpFailure::Denied))),
            _ => assert!(speech(&result, "你好。", "zh")),
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert_eq!(
            (registry.in_flight(PRIMARY), registry.in_flight(BACKUP)),
            (0, 0)
        );
    }
}

#[tokio::test]
async fn qwen_http_note_returns_free_mandarin_or_discards_partial_text() {
    use crate::handlers::audio_http::post_qwen_note;
    use axum::http::StatusCode;
    use serde_json::json;
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) =
        configured_pin(&registry, &relay, ROUTED, Some(0), &[(BACKUP, 22)]).unwrap();
    advertise_qwen(&registry, BACKUP);
    // The registry's 30-second staleness runs on the wall clock: keep the
    // Mac fresh, as its discover responses do.
    let fresh = registry.clone();
    tokio::spawn(async move {
        loop {
            fresh.upsert_device(BACKUP.into(), "synthetic".into(), caps(&[]));
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    let mut wire = Peer::new(&registry, &relay, out);
    for partial in [false, true] {
        let supplier = async {
            let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
            wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
                .await;
            wire.outgoing("relayClose").await;
            if partial {
                let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
                wire.reply(&mut channel, &result_json(&id, "wrong profile", "en"))
                    .await;
                wire.outgoing("relayClose").await;
            }
        };
        let ((status, body), ()) = tokio::join!(post_qwen_note(&grants, partial), supplier);
        if partial {
            assert_eq!(
                (status, body),
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"error":"invalid_audio"})
                )
            );
        } else {
            assert_eq!(
                (status, body),
                (
                    StatusCode::OK,
                    json!({"status":"ok","text":"你好。","language":"zh","cost":0})
                )
            );
        }
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn qwen_rechecks_the_hello_on_empty_reasks_and_rejects_session_switches() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) =
        configured_pin(&registry, &relay, ROUTED, Some(1), &[(BACKUP, 22)]).unwrap();
    advertise_qwen(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for reask in [true, false] {
        let supplier = async {
            let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
            if reask {
                wire.reply(&mut channel, &result_json(&id, "", "zh")).await;
                wire.outgoing("relayClose").await;
                wire.offer(BACKUP, 22).await;
                wire.outgoing("relayClose").await;
            } else {
                wire.reply(&mut channel, FIXTURES.lines().next().unwrap().as_bytes())
                    .await;
                wire.cancelled(&mut channel, &id).await;
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime)),
            supplier
        );
        assert!(matches!(result, Err(HttpFailure::Invalid)));
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
}

#[tokio::test]
async fn a_whisper_note_runs_while_a_qwen_note_holds_its_slot_and_the_reverse() {
    use crate::handlers::audio_http::{
        post_qwen_note, post_short_note, waiting, AudioGrant, TEST_TOKEN,
    };
    use axum::http::StatusCode;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    // One Whisper requester without backups and one Qwen supplier: one note each.
    let (grants, _db) =
        pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[(BACKUP, 22)]).unwrap();
    let grant = |digest| grants.0.iter().find(|g| g.verifier == digest).unwrap();
    let (whisper, qwen) = (grant(verifier), grant(qwen_verifier()));
    assert!(Arc::ptr_eq(&whisper.slot, &grant(PILOT).slot));
    assert!(!Arc::ptr_eq(&whisper.slot, &qwen.slot));
    advertise(&registry, PRIMARY);
    advertise_qwen(&registry, BACKUP);
    // The registry's 30-second staleness runs on the wall clock: keep both
    // Macs fresh, as their discover responses do.
    let fresh = registry.clone();
    tokio::spawn(async move {
        loop {
            for mac in [PRIMARY, BACKUP] {
                fresh.upsert_device(mac.into(), "synthetic".into(), caps(&[]));
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    let mut wire = Peer::new(&registry, &relay, out);
    // A note in line: it has its place, and a moment later it is neither
    // answered nor refused.
    async fn in_line(
        grant: &Arc<AudioGrant>,
        note: &tokio::task::JoinHandle<(StatusCode, serde_json::Value)>,
    ) {
        let placed = async {
            while waiting(grant) != [1, 1] {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), placed)
            .await
            .expect("the note took no place in line");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!note.is_finished());
        assert_eq!(waiting(grant), [1, 1]);
    }
    // What `handle` holds while the most Qwen notes run.
    let all = NOTES_IN_PROGRESS as u32;
    let running = qwen.slot.clone().try_acquire_many_owned(all).unwrap();
    let (note, ()) = tokio::join!(
        post_short_note(whisper),
        wire.answer(PRIMARY, 31, "Olá.", "pt")
    );
    assert_eq!(
        note,
        (
            StatusCode::OK,
            json!({"status":"ok","text":"Olá.","language":"pt","cost":0})
        )
    );
    // A second Qwen note waits its turn, and is served once the slot is free.
    let second = tokio::spawn({
        let grants = grants.clone();
        async move { post_qwen_note(&grants, false).await }
    });
    in_line(qwen, &second).await;
    drop(running);
    let (note, ()) = tokio::join!(second, async {
        let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
        wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
            .await;
        wire.outgoing("relayClose").await;
    });
    assert_eq!(
        note.unwrap(),
        (
            StatusCode::OK,
            json!({"status":"ok","text":"你好。","language":"zh","cost":0})
        )
    );
    assert_eq!(waiting(qwen), [0, 0]);
    let running = whisper.slot.clone().try_acquire_many_owned(all).unwrap();
    let (note, ()) = tokio::join!(post_qwen_note(&grants, false), async {
        let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
        wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
            .await;
        wire.outgoing("relayClose").await;
    });
    assert_eq!(
        note,
        (
            StatusCode::OK,
            json!({"status":"ok","text":"你好。","language":"zh","cost":0})
        )
    );
    // A second Whisper note waits too; dropped, it gives its place back and
    // takes no slot.
    let second = tokio::spawn({
        let whisper = whisper.clone();
        async move { post_short_note(&whisper).await }
    });
    in_line(whisper, &second).await;
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    assert_eq!(waiting(whisper), [0, 0]);
    drop(running);
    assert_eq!(whisper.slot.available_permits(), NOTES_IN_PROGRESS);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

/// A signal reaches every test of this process, so the test reruns itself,
/// alone, in a child process.
#[cfg(unix)]
#[tokio::test]
async fn sigusr1_ends_a_member_note_waiting_its_turn() {
    use crate::handlers::audio_http::{post_short_note, waiting, Access, TEST_TOKEN};
    use axum::http::StatusCode;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    const CHILD: &str = "TEALE_AUDIO_LINE_SIGNAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::sigusr1_ends_a_member_note_waiting_its_turn");
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return;
    }
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    let (grants, _db) = pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[]).unwrap();
    let whisper = grants
        .0
        .iter()
        .find(|g| g.verifier == verifier)
        .unwrap()
        .clone();
    assert!(matches!(whisper.access, Access::Member(_)));
    advertise(&registry, PRIMARY);
    // What `handle` holds while the most other notes run.
    let all = NOTES_IN_PROGRESS as u32;
    let running = whisper.slot.clone().try_acquire_many_owned(all).unwrap();
    let note = tokio::spawn({
        let whisper = whisper.clone();
        async move { post_short_note(&whisper).await }
    });
    let queued = async {
        while waiting(&whisper) != [1, 1] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), queued)
        .await
        .expect("the note did not take a place");
    let pid = std::process::id().to_string();
    let sent = std::process::Command::new("kill")
        .args(["-s", "USR1", &pid])
        .status()
        .unwrap();
    assert!(sent.success());
    let ended = tokio::time::timeout(Duration::from_secs(10), note)
        .await
        .expect("the waiting note did not end")
        .unwrap();
    assert_eq!(ended, (StatusCode::FORBIDDEN, json!({"error":"denied"})));
    assert_eq!(waiting(&whisper), [0, 0]);
    drop(running);
    assert_eq!(whisper.slot.available_permits(), NOTES_IN_PROGRESS);
    let mut wire = Peer::new(&registry, &relay, out);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn relay_sessions_are_capped_per_service_with_one_supplier_each() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) =
        pin_with_routes(&registry, &relay, ROUTED, Some(0), &[], &[(BACKUP, 22)]).unwrap();
    advertise(&registry, PRIMARY);
    advertise_qwen(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let whisper = || route(&grants, ROUTED).transcribe(segment(&lifetime));
    let qwen = || route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime));
    // Each cap is one session. The Whisper one waits for its reply while a
    // Qwen window opens its own session and completes.
    let (held, other) = tokio::join!(whisper(), async {
        let (mut channel, id) = wire.accept(PRIMARY, 31).await;
        let session = (wire.target, wire.id.clone());
        let (other, ()) = tokio::join!(qwen(), async {
            let (mut next, next_id) = wire.accept_qwen(BACKUP, 22).await;
            assert_eq!(relay.audio.lock().len(), 2);
            wire.reply(&mut next, &result_json(&next_id, "你好。", "zh"))
                .await;
            wire.outgoing("relayClose").await;
        });
        (wire.target, wire.id) = session;
        wire.reply(&mut channel, &result_json(&id, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
        other
    });
    assert!(speech(&held, "Olá.", "pt") && speech(&other, "你好。", "zh"));
    // The reverse.
    let (held, other) = tokio::join!(qwen(), async {
        let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
        let session = (wire.target, wire.id.clone());
        let (other, ()) = tokio::join!(whisper(), async {
            let (mut next, next_id) = wire.accept(PRIMARY, 31).await;
            assert_eq!(relay.audio.lock().len(), 2);
            wire.reply(&mut next, &result_json(&next_id, "Olá.", "pt"))
                .await;
            wire.outgoing("relayClose").await;
        });
        (wire.target, wire.id) = session;
        wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
            .await;
        wire.outgoing("relayClose").await;
        other
    });
    assert!(speech(&held, "你好。", "zh") && speech(&other, "Olá.", "pt"));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn two_qwen_suppliers_let_two_qwen_windows_hold_relay_sessions_at_once() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = pin_with_routes(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[(BACKUP, 22), (PRIMARY, 31)],
    )
    .unwrap();
    advertise_qwen(&registry, BACKUP);
    advertise_qwen(&registry, PRIMARY);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let qwen = || route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime));
    let (held, other) = tokio::join!(qwen(), async {
        let (mut channel, id) = wire.accept_qwen(BACKUP, 22).await;
        let session = (wire.target, wire.id.clone());
        // The busy first supplier sends the second window on to the next.
        let (other, ()) = tokio::join!(qwen(), async {
            let (mut next, next_id) = wire.accept_qwen(PRIMARY, 31).await;
            assert_eq!(relay.audio.lock().len(), 2);
            wire.reply(&mut next, &result_json(&next_id, "再见。", "zh"))
                .await;
            wire.outgoing("relayClose").await;
        });
        (wire.target, wire.id) = session;
        wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
            .await;
        wire.outgoing("relayClose").await;
        other
    });
    assert!(speech(&held, "你好。", "zh") && speech(&other, "再见。", "zh"));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_relay_session_cap_counts_each_service_alone() {
    use teale_protocol::audio::{Adverts, Service};
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, _out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11; 32]);
    let dispatcher = |name, seed, whisper, qwen| {
        registry.upsert_device(String::from(name), "test".into(), caps(&[]));
        registry.update_audio_adverts(name, Adverts { whisper, qwen });
        AudioDispatcher::new(
            &registry,
            &scheduler,
            &relay,
            name,
            PublicKey::from(&StaticSecret::from([seed; 32])),
            &identity,
        )
        .unwrap()
    };
    let whisper_1 = dispatcher("whisper-1", 22, true, true);
    let whisper_2 = dispatcher("whisper-2", 23, true, false);
    let qwen_1 = dispatcher("qwen-1", 33, false, true);
    let qwen_2 = dispatcher("qwen-2", 34, false, true);
    let (_keep, lifetime) = watch::channel(());
    let v1 = AuthorizedWindow::for_service(Service::Whisper, 0, &[0, 0], lifetime.clone()).unwrap();
    let v2 = AuthorizedWindow::for_service(Service::QwenMandarin, 0, &[0, 0], lifetime).unwrap();
    let end = whole(tokio::time::Instant::now() + WINDOW_TIMEOUT);
    let one = Limits {
        per_supplier: 1,
        total: 1,
    };
    let active = || true;
    let mut whisper = Box::pin(whisper_1.attempt(&v1, end, one, &active, None));
    assert!(futures_util::poll!(&mut whisper).is_pending());
    assert!(matches!(
        whisper_2.attempt(&v1, end, one, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    // A supplier still takes one session, whatever the service.
    assert!(matches!(
        whisper_1.attempt(&v2, end, one, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    let mut qwen = Box::pin(qwen_1.attempt(&v2, end, one, &active, None));
    assert!(futures_util::poll!(&mut qwen).is_pending());
    assert!(matches!(
        qwen_2.attempt(&v2, end, one, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    assert_eq!(relay.audio.lock().len(), 2);
    // A Qwen session alone leaves the Whisper cap free.
    drop(whisper);
    let mut whisper = Box::pin(whisper_2.attempt(&v1, end, one, &active, None));
    assert!(futures_util::poll!(&mut whisper).is_pending());
    assert!(matches!(
        whisper_1.attempt(&v1, end, one, &active, None).await,
        Err(AttemptError::TryNext)
    ));
    assert_eq!(relay.audio.lock().len(), 2);
    drop((whisper, qwen));
    assert!(relay.audio.lock().is_empty());
}

/// A signal reaches every test of this process, so the test reruns itself,
/// alone, in a child process.
#[cfg(unix)]
#[tokio::test]
async fn sigusr2_ends_qwen_grants_alone_and_sigusr1_ends_both() {
    use crate::handlers::audio_http::{post_qwen_note, post_short_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    const CHILD: &str = "TEALE_AUDIO_SIGNAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::sigusr2_ends_qwen_grants_alone_and_sigusr1_ends_both");
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return;
    }
    let signal = |name: &str| {
        let pid = std::process::id().to_string();
        let sent = std::process::Command::new("kill")
            .args(["-s", name, &pid])
            .status()
            .unwrap();
        assert!(sent.success());
    };
    async fn revoked(grant: &crate::handlers::audio_http::AudioGrant) {
        let mut lifetime = grant.lifetime.clone();
        let ended = async { while lifetime.changed().await.is_ok() {} };
        tokio::time::timeout(std::time::Duration::from_secs(10), ended)
            .await
            .expect("grant still live");
    }
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    let (grants, _db) =
        pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[(BACKUP, 22)]).unwrap();
    let grant = |digest| grants.0.iter().find(|g| g.verifier == digest).unwrap();
    let (whisper, qwen) = (grant(verifier), grant(qwen_verifier()));
    advertise(&registry, PRIMARY);
    advertise_qwen(&registry, BACKUP);
    // The registry's 30-second staleness runs on the wall clock: keep both
    // Macs fresh, as their discover responses do.
    let fresh = registry.clone();
    tokio::spawn(async move {
        loop {
            for mac in [PRIMARY, BACKUP] {
                fresh.upsert_device(mac.into(), "synthetic".into(), caps(&[]));
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    let mut wire = Peer::new(&registry, &relay, out);
    let denied = (StatusCode::FORBIDDEN, json!({"error":"denied"}));
    let served = (
        StatusCode::OK,
        json!({"status":"ok","text":"Olá.","language":"pt","cost":0}),
    );
    // SIGUSR2 while a Qwen note and a Whisper note both wait for their replies.
    let (stopped, kept) = tokio::join!(post_qwen_note(&grants, false), async {
        let (mut stopped, stopped_id) = wire.accept_qwen(BACKUP, 22).await;
        let qwen_session = (wire.target, wire.id.clone());
        let (kept, ()) = tokio::join!(post_short_note(whisper), async {
            let (mut channel, id) = wire.accept(PRIMARY, 31).await;
            let whisper_session = (wire.target, wire.id.clone());
            signal("USR2");
            (wire.target, wire.id) = qwen_session;
            wire.cancelled(&mut stopped, &stopped_id).await;
            (wire.target, wire.id) = whisper_session;
            wire.reply(&mut channel, &result_json(&id, "Olá.", "pt"))
                .await;
            wire.outgoing("relayClose").await;
        });
        kept
    });
    assert_eq!((stopped, kept), (denied.clone(), served.clone()));
    assert!(qwen.lifetime.has_changed().is_err());
    assert!(matches!(whisper.lifetime.has_changed(), Ok(false)));
    assert_eq!(post_qwen_note(&grants, false).await, denied);
    let (note, ()) = tokio::join!(
        post_short_note(whisper),
        wire.answer(PRIMARY, 31, "Olá.", "pt")
    );
    assert_eq!(note, served);
    // SIGUSR1 ends every grant, live Qwen ones included.
    let (live, _live_db) =
        pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[(BACKUP, 22)]).unwrap();
    signal("USR1");
    for grant in grants.0.iter().chain(live.0.iter()) {
        revoked(grant).await;
    }
    assert_eq!(post_short_note(whisper).await, denied);
    assert_eq!(post_qwen_note(&live, false).await, denied);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}
