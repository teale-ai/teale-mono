use super::{caps, handle_incoming, relay_with_outbox};
use crate::audio::{noise, AudioDispatcher, AuthorizedWindow};
use crate::{
    config::{ReliabilityConfig, SchedulerConfig},
    registry::Registry,
    relay_client::RelayHandle,
    scheduler::Scheduler,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::Arc;
use teale_protocol::{
    audio::{ErrorCode, Failure, Frame, Language, MAX_REPLY, MAX_REQUEST, MODEL, TASK},
    IncomingRelayMessage, RelayDataPayload, RelaySessionPayload,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use x25519_dalek::{PublicKey, StaticSecret};

const FIXTURES: &str = include_str!("../../protocol/tests/fixtures/audio_relay_v1.jsonl");
const PEER: &str = "synthetic-supplier-id";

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
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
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
        out.try_recv().is_err() && registry.in_flight(PEER) == 0 && relay.audio.lock().is_none()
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
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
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
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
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
    // Speech in a language outside pt/en: refused.
    OtherLanguage,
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

struct Peer<'a> {
    relay: &'a RelayHandle,
    registry: &'a Arc<Registry>,
    out: mpsc::UnboundedReceiver<Message>,
    id: String,
}

impl Peer<'_> {
    async fn outgoing(&mut self, kind: &str) -> serde_json::Value {
        let msg = self.out.recv().await.expect("missing relay event");
        let frame: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        let p = frame.get(kind).expect("wrong event type");
        assert!(p["toNodeID"] == PEER && p["fromNodeID"] == self.relay.node_id());
        if !self.id.is_empty() {
            assert!(p["sessionID"] == self.id);
        }
        p.clone()
    }
    fn address(&self) -> RelaySessionPayload {
        RelaySessionPayload {
            from_node_id: PEER.into(),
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
                Case::OtherLanguage => "Hola.",
                _ => "Olá.",
            };
            Frame::AudioResult {
                request_id: id,
                text: text.into(),
                language: Language::Pt,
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
        let other = match case {
            Case::EmptyOtherLanguage => Some(""),
            Case::OtherLanguage => Some("es"),
            _ => None,
        };
        if let Some(code) = other {
            json = String::from_utf8(json)
                .unwrap()
                .replace("\"language\":\"pt\"", &format!("\"language\":\"{code}\""))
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
                    language: Language::Pt,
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
        let behind =
            (case == Case::HeartbeatMidJob).then(|| noise.encrypt(&mac_heartbeat_json(true)));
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
        // follows it, even when its result is not used (OtherLanguage,
        // WithdrawMidJob).
        if !matches!(
            case,
            Case::Success
                | Case::Refused(_)
                | Case::EmptyText
                | Case::BlankText
                | Case::EmptyOtherLanguage
                | Case::OtherLanguage
                | Case::HeartbeatMidJob
                | Case::HeartbeatBurst
                | Case::WithdrawMidJob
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
        Case::OtherLanguage,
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
            let result = tokio::select! {
                biased;
                Ok(()) = aborted => Err(Failure::Cancelled),
                result = dispatcher.transcribe(window) => result,
            };
            (result, start.elapsed())
        };
        let mut peer = Peer {
            relay: &relay,
            registry: &registry,
            out,
            id: String::new(),
        };
        let ((result, elapsed), ()) = tokio::join!(job, peer.simulate(case, sender, abort));
        let invalid = usize::from(matches!(result, Err(Failure::Invalid)));
        if matches!(
            case,
            Case::Success | Case::HeartbeatMidJob | Case::HeartbeatBurst
        ) {
            assert!(
                matches!(result, Ok(t) if t.text == "Olá." && t.language == Language::Pt),
                "{case:?}"
            );
        } else if matches!(
            case,
            Case::EmptyText | Case::BlankText | Case::EmptyOtherLanguage
        ) {
            // No speech, not a refusal; the node stays in the pool.
            assert!(matches!(result, Err(Failure::NoSpeech)), "{case:?}");
            assert!(registry.audio_transcribe_supply(PEER).is_some());
        } else if case == Case::OtherLanguage {
            // Refused (422 for the caller) as before, now with its own line.
            assert!(matches!(result, Err(Failure::Invalid)));
            assert!(registry.audio_transcribe_supply(PEER).is_some());
        } else if matches!(
            case,
            Case::OtherIdMidJob | Case::UnknownTypeMidJob | Case::AckMidJob | Case::BadFrameMidJob
        ) {
            // At once, not by the timeout (which is Unavailable, at 60 s).
            assert!(matches!(result, Err(Failure::Invalid)), "{case:?}");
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
            // The heartbeat withdrew Whisper: the job's result is not used.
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
                count("audio job refused by supplier") == 1,
                "{case:?}: {lines:?}"
            );
            assert!(count("audio rejected: ") == 0, "{}", code.as_str());
        } else {
            assert!(count("audio rejected: ") == invalid, "{case:?}: {lines:?}");
        }
        if case == Case::OtherLanguage {
            assert!(count("audio rejected: language") == 1, "{lines:?}");
        }
        assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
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
    assert!(relay.audio.lock().is_none() && relay.ready_waiters.lock().is_empty());
    assert!(registry.in_flight(PEER) == 0);
}
