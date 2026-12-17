use super::{caps, handle_incoming, relay_with_outbox};
use crate::audio::{noise, AudioDispatcher, AuthorizedWindow};
use crate::{config::{ReliabilityConfig, SchedulerConfig}, registry::Registry,
    relay_client::RelayHandle, scheduler::Scheduler};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::Arc;
use teale_protocol::{audio::{ErrorCode, Failure, Frame, Language, MODEL, TASK, MAX_REPLY, MAX_REQUEST},
    IncomingRelayMessage, RelayDataPayload, RelaySessionPayload};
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
    handle_incoming(message, registry, &relay.sessions, &relay.ready_waiters, 60,
        &Default::default(), &Default::default(), &Default::default(), relay,
        &Default::default()).await;
}

/// A Mac-shaped relay registration: NO chat models in `loadedModels`;
/// Whisper only under `audioCapabilities` (omitted when `audio` is false).
async fn register_mac(registry: &Arc<Registry>, relay: &RelayHandle, audio: bool) {
    let mut capabilities = serde_json::to_value(caps(&[])).unwrap();
    if audio {
        capabilities["audioCapabilities"] = whisper_advert();
    }
    let peers = vec![serde_json::json!({"nodeID": PEER, "displayName": "Mac Studio", "capabilities": capabilities})];
    inbound(registry, relay, IncomingRelayMessage::DiscoverResponse { peers }).await;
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
    inbound(registry, relay, IncomingRelayMessage::RelayData(RelayDataPayload {
        from_node_id: PEER.into(), to_node_id: relay.node_id().into(),
        session_id: "0d9c1f4e-7b2a-4c3d-9e8f-1a2b3c4d5e6f".into(), data: STANDARD.encode(message).into(),
    })).await;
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
        for supply in [registry.eligible_devices(model), registry.eligible_supply(model, true)] {
            assert!(supply.is_empty());
            assert!(scheduler.pick(&supply, model, &[], &registry, None).is_none());
        }
        assert!(registry.loaded_count(model) == 0);
    }
    assert!(registry.supplying_device_count() == 0);
    // Audio dispatch picks it: the job opens a relay session to the Mac.
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    let identity = StaticSecret::from([11;32]);
    let dispatcher = AudioDispatcher::new(&registry, &scheduler, &relay, PEER,
        PublicKey::from(&StaticSecret::from([22;32])), &identity).unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0;2], lifetime).unwrap();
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
    assert!(out.recv().await.unwrap().to_text().unwrap().contains("relayClose"));
    assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_without_audio_capability_withdraws_audio_supply() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11;32]);
    let dispatcher = AudioDispatcher::new(&registry, &scheduler, &relay, PEER,
        PublicKey::from(&StaticSecret::from([22;32])), &identity).unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = || AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0;2], lifetime.clone()).unwrap();
    register_mac(&registry, &relay, true).await;
    heartbeat_mac(&registry, &relay, true).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    // The Mac unloads Whisper: its next heartbeat omits audioCapabilities.
    heartbeat_mac(&registry, &relay, false).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    assert!(matches!(dispatcher.transcribe(window()).await, Err(Failure::Unavailable)));
    assert!(out.try_recv().is_err() && registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
    // Still a live, registered node, and still no chat supply.
    assert!(registry.device_count() == 1 && registry.eligible_devices(MODEL).is_empty());
    // A later heartbeat that advertises it again restores it; a registration
    // without it withdraws it the same way.
    heartbeat_mac(&registry, &relay, true).await;
    assert!(registry.audio_transcribe_supply(PEER).is_some());
    register_mac(&registry, &relay, false).await;
    assert!(registry.audio_transcribe_supply(PEER).is_none());
    assert!(matches!(dispatcher.transcribe(window()).await, Err(Failure::Unavailable)));
    assert!(out.try_recv().is_err());
}

#[test]
fn audio_frames_match_supplier_transport_vectors() {
    let handshake: serde_json::Value = serde_json::from_str(include_str!(
        "../../protocol/tests/fixtures/noise_vectors.json")).unwrap();
    let transport: serde_json::Value = serde_json::from_str(include_str!(
        "../../protocol/tests/fixtures/audio_transport_v1.json")).unwrap();
    let key = |name: &str| -> [u8;32] {
        hex::decode(handshake[name].as_str().unwrap()).unwrap().try_into().unwrap()
    };
    let mut client = noise::NoiseSession::new(noise::TransportKeys {
        send_key: key("initiatorSendKey"), receive_key: key("initiatorReceiveKey"), handshake_hash: key("handshakeHash"),
    });
    let mut supplier = noise::NoiseSession::new(noise::TransportKeys {
        send_key: key("initiatorReceiveKey"), receive_key: key("initiatorSendKey"), handshake_hash: key("handshakeHash"),
    });
    for (kind, json) in ["hello", "request", "result"].into_iter().zip(FIXTURES.lines()) {
        let packet = if kind == "request" { client.encrypt(json.as_bytes()) } else { supplier.encrypt(json.as_bytes()) };
        assert!(hex::encode(packet) == transport[kind].as_str().unwrap());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    Success, Refused(ErrorCode), WrongReady, WrongSender, WrongDestination, WrongSession,
    WrongPin, ShortHandshake, PlainHello, Billed, WrongId, Revoke, DropCaller,
    Timeout, Close, RelayLoss, Truncated, Oversized, Replay, DuplicateField, Flood,
    // The Mac's 15 s heartbeat loop writes on every connected peer, the
    // gateway's audio session included: one lands mid-job, with or without
    // the audio advert.
    HeartbeatMidJob, WithdrawMidJob,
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
        if !self.id.is_empty() { assert!(p["sessionID"] == self.id); }
        p.clone()
    }
    fn address(&self) -> RelaySessionPayload {
        RelaySessionPayload { from_node_id: PEER.into(), to_node_id: self.relay.node_id().into(), session_id: self.id.clone() }
    }
    async fn inbound(&self, message: IncomingRelayMessage) {
        handle_incoming(message, self.registry, &self.relay.sessions, &self.relay.ready_waiters, 60,
            &Default::default(), &Default::default(), &Default::default(), self.relay,
            &Default::default()).await;
    }
    async fn data(&self, bytes: &[u8], address: RelaySessionPayload) {
        self.inbound(IncomingRelayMessage::RelayData(RelayDataPayload {
            from_node_id: address.from_node_id, to_node_id: address.to_node_id,
            session_id: address.session_id, data: STANDARD.encode(bytes).into(),
        })).await;
    }
    async fn packet(&mut self) -> Vec<u8> {
        let data = self.outgoing("relayData").await;
        STANDARD.decode(data["data"].as_str().unwrap()).unwrap()
    }
    async fn finish(&mut self) {
        self.outgoing("relayClose").await;
        assert!(self.out.try_recv().is_err());
    }
    async fn simulate(&mut self, case: Case, revoke: watch::Sender<()>, caller: oneshot::Sender<()>) {
        let open = self.outgoing("relayOpen").await;
        self.id = open["sessionID"].as_str().unwrap().into();
        let mut addr = self.address();
        if case == Case::WrongReady { addr.from_node_id = "wrong-id".into(); }
        self.inbound(IncomingRelayMessage::RelayReady(addr)).await;
        if case == Case::WrongReady { self.finish().await; return; }
        let msg1 = self.packet().await;
        assert!(msg1.len() == 109 && msg1[0] == 1);
        let secret = StaticSecret::from(if case == Case::WrongPin { [99;32] } else { [22;32] });
        let reply = noise::responder_complete(&secret, &msg1[1..], StaticSecret::from([33;32]), &[0;12]);
        if case == Case::WrongPin {
            assert!(reply.is_err());
            self.inbound(IncomingRelayMessage::RelayClose(self.address())).await;
            self.finish().await;
            return;
        }
        let (msg2, keys, initiator) = reply.unwrap();
        assert!(initiator == PublicKey::from(&StaticSecret::from([11;32])));
        let mut handshake = vec![2];
        handshake.extend_from_slice(&msg2);
        if case == Case::ShortHandshake { handshake.truncate(33); }
        self.data(&handshake, self.address()).await;
        if case == Case::ShortHandshake { self.finish().await; return; }
        let mut noise = noise::NoiseSession::new(keys);
        let mut hello = FIXTURES.lines().next().unwrap().to_owned();
        if case == Case::Billed { hello = hello.replace("\"maxCost\":0", "\"maxCost\":1"); }
        let hello = if case == Case::PlainHello { hello.into_bytes() } else { noise.encrypt(hello.as_bytes()) };
        self.data(&hello, self.address()).await;
        if matches!(case, Case::Billed | Case::PlainHello) { self.finish().await; return; }
        let packet = self.packet().await;
        assert!(!packet.starts_with(b"{"));
        let plain = noise.decrypt(&packet).unwrap();
        let Frame::AudioRequest { request_id, pcm, .. } = Frame::decode(&plain, MAX_REQUEST).unwrap()
            else { panic!("expected audio request") };
        assert!(STANDARD.decode(pcm).unwrap() == [0;2]);
        let mut address = self.address();
        let mut id = request_id.clone();
        if case == Case::WrongId {
            let suffix = if id.ends_with('0') { "1" } else { "0" };
            id.replace_range(35.., suffix);
        }
        let result = if let Case::Refused(code) = case {
            Frame::AudioError { request_id: id, code }
        } else {
            Frame::AudioResult { request_id: id, text: "Olá.".into(), language: Language::Pt }
        };
        let mut json = result.encode().unwrap();
        if case == Case::Refused(ErrorCode::Unknown) {
            // A code this gateway has never heard of, not the word "unknown".
            json = String::from_utf8(json).unwrap().replace("\"unknown\"", "\"gpu_on_fire\"").into_bytes();
        }
        if case == Case::DuplicateField {
            json = String::from_utf8(json).unwrap().replace("\"language\":", "\"language\":\"pt\",\"language\":").into_bytes();
        }
        // Sealed in send order: the counters must run 1, 2, 3, ...
        let before: Vec<Vec<u8>> = match case {
            Case::HeartbeatMidJob => {
                let other = Frame::AudioResult { request_id: "3f8e2a71-5c4d-4b6e-9a1f-7d2c8b0e4a95".into(),
                    text: "Outro.".into(), language: Language::Pt }.encode().unwrap();
                vec![noise.encrypt(&mac_heartbeat_json(true)), noise.encrypt(&other),
                    noise.encrypt(br#"{"modelQuery":{"_0":{"requestID":"x"}}}"#)]
            }
            Case::WithdrawMidJob => vec![noise.encrypt(&mac_heartbeat_json(false))],
            _ => vec![],
        };
        let mut data = noise.encrypt(&json);
        let behind = (case == Case::HeartbeatMidJob).then(|| noise.encrypt(&mac_heartbeat_json(true)));
        match case {
            Case::Revoke => { revoke.send(()).unwrap(); }
            Case::DropCaller => { caller.send(()).unwrap(); }
            Case::Timeout => { tokio::time::advance(std::time::Duration::from_secs(61)).await; }
            Case::Close => self.inbound(IncomingRelayMessage::RelayClose(address)).await,
            Case::RelayLoss => self.relay.fail_audio(None),
            _ => {
                match case {
                    Case::WrongSender => address.from_node_id = "other".into(),
                    Case::WrongDestination => address.to_node_id = "other".into(),
                    Case::WrongSession => address.session_id = "other".into(),
                    Case::Replay => data = hello,
                    Case::Truncated => { data.pop(); }
                    Case::Oversized => data.resize(MAX_REPLY + 25, 0),
                    _ => {}
                }
                for packet in &before {
                    // Arrive spread in time, as they would from the Mac (the
                    // inbox holds 2 unread packets; a burst of 3 fails the job).
                    self.data(packet, self.address()).await;
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                self.data(&data, address).await;
                if let Some(behind) = &behind {
                    // Already queued when the gateway takes the reply.
                    self.data(behind, self.address()).await;
                }
                if case == Case::WrongSession { self.inbound(IncomingRelayMessage::RelayClose(self.address())).await; }
                if case == Case::Flood {
                    self.data(&data, self.address()).await;
                    self.data(&data, self.address()).await;
                }
            }
        }
        if !matches!(case, Case::Success | Case::Refused(_) | Case::HeartbeatMidJob) {
            let cancel = self.packet().await;
            let json = noise.decrypt(&cancel).unwrap();
            assert!(matches!(Frame::decode(&json, MAX_REPLY), Ok(Frame::AudioCancel { request_id: id }) if id == request_id));
        }
        self.finish().await;
    }
}

#[tokio::test(start_paused = true)]
async fn exchange_and_cleanup_over_existing_relay_events() {
    // One Refused case per receiver code (the 12 of PR 419 plus a code this
    // gateway does not know).
    let cases = [Case::Success, Case::DuplicateField, Case::WrongReady, Case::WrongSender, Case::WrongDestination,
        Case::WrongSession, Case::WrongPin, Case::ShortHandshake, Case::PlainHello, Case::Billed,
        Case::WrongId, Case::Revoke, Case::DropCaller, Case::Timeout, Case::Close, Case::RelayLoss,
        Case::Truncated, Case::Oversized, Case::Replay, Case::Flood,
        Case::HeartbeatMidJob, Case::WithdrawMidJob].into_iter()
        .chain(ErrorCode::ALL.map(Case::Refused));
    for case in cases {
        let registry = Registry::new(ReliabilityConfig::default());
        let scheduler = Scheduler::new(SchedulerConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        register_mac(&registry, &relay, true).await;
        let identity = StaticSecret::from([11;32]);
        let dispatcher = AudioDispatcher::new(&registry, &scheduler, &relay, PEER,
            PublicKey::from(&StaticSecret::from([22;32])), &identity).unwrap();
        let (sender, lifetime) = watch::channel(());
        let window = AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &[0;2], lifetime).unwrap();
        let (abort, aborted) = oneshot::channel();
        let job = async {
            tokio::select! {
                biased;
                Ok(()) = aborted => Err(Failure::Cancelled),
                result = dispatcher.transcribe(window) => result,
            }
        };
        let mut peer = Peer { relay: &relay, registry: &registry, out, id: String::new() };
        let (result, ()) = tokio::join!(job, peer.simulate(case, sender, abort));
        if matches!(case, Case::Success | Case::HeartbeatMidJob) {
            assert!(matches!(result, Ok(t) if t.text == "Olá." && t.language == Language::Pt));
        } else if case == Case::WithdrawMidJob {
            // The heartbeat withdrew Whisper: the job's result is not used.
            assert!(matches!(result, Err(Failure::Unavailable)));
            assert!(registry.audio_transcribe_supply(PEER).is_none());
        } else if let Case::Refused(code) = case {
            assert!(matches!(result, Err(failure) if failure == code.failure()), "{}", code.as_str());
            // No code removes the node: it stays in the pool for a later job.
            assert!(registry.audio_transcribe_supply(PEER).is_some(), "{}", code.as_str());
        } else {
            assert!(result.is_err());
        }
        assert!(registry.in_flight(PEER) == 0 && relay.audio.lock().is_none());
        assert!(relay.ready_waiters.lock().is_empty() && relay.sessions.is_empty());
    }
}

#[tokio::test]
async fn admission_and_identity_gates_precede_relay_open() {
    let (tx, live) = watch::channel(());
    for (scope, model, cost) in [("chat","teale/audio-auto",0), (TASK,"other",0), (TASK,"teale/audio-auto",1)] {
        assert!(AuthorizedWindow::from_admission(scope,model,cost,&[0;2],live.clone()).is_err());
    }
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let identity = StaticSecret::from([11;32]);
    let supplier = PublicKey::from(&StaticSecret::from([22;32]));
    let dispatcher = AudioDispatcher::new(&registry, &scheduler, &relay, PEER, supplier, &identity).unwrap();
    let window = || AuthorizedWindow::from_admission(TASK,"teale/audio-auto",0,&[0;2],live.clone()).unwrap();
    // Audio supply, but not the pinned node id.
    registry.upsert_device("other-id".into(), PEER.into(), caps(&[]));
    registry.set_audio_transcribe("other-id", true);
    assert!(dispatcher.transcribe(window()).await.is_err());
    // The pinned node with a chat model only, or with Whisper only in
    // loadedModels: neither advertises the audio capability.
    registry.upsert_device(PEER.into(), "test".into(), caps(&["chat"]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[MODEL]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    // Advertised, but probation, or departed.
    registry.upsert_device_with_tier(PEER.into(), "test".into(), caps(&[]), false, true);
    registry.set_audio_transcribe(PEER, true);
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[]));
    registry.mark_departed(PEER);
    assert!(dispatcher.transcribe(window()).await.is_err());
    drop(tx);
    assert!(AuthorizedWindow::from_admission(TASK,"teale/audio-auto",0,&[0;2],live).is_err());
    assert!(out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn dropped_open_releases_waiter_and_single_flight_slot() {
    let registry = Registry::new(ReliabilityConfig::default());
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    register_mac(&registry, &relay, true).await;
    let identity = StaticSecret::from([11;32]);
    let dispatcher = AudioDispatcher::new(&registry, &scheduler, &relay, PEER,
        PublicKey::from(&StaticSecret::from([22;32])), &identity).unwrap();
    let (_sender, lifetime) = watch::channel(());
    let window = || AuthorizedWindow::from_admission(TASK,"teale/audio-auto",0,&[0;2],lifetime.clone()).unwrap();
    let mut first = Box::pin(dispatcher.transcribe(window()));
    tokio::select! {
        _ = &mut first => panic!("expected pending open"),
        event = out.recv() => assert!(event.unwrap().to_text().unwrap().contains("relayOpen")),
    }
    assert!(matches!(dispatcher.transcribe(window()).await, Err(Failure::Unavailable)));
    assert!(out.try_recv().is_err() && registry.in_flight(PEER) == 1);
    drop(first);
    assert!(out.recv().await.unwrap().to_text().unwrap().contains("relayClose"));
    assert!(relay.audio.lock().is_none() && relay.ready_waiters.lock().is_empty());
    assert!(registry.in_flight(PEER) == 0);
}
