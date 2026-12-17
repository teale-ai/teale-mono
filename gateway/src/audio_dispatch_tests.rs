use super::{caps, handle_incoming, relay_with_outbox};
use crate::audio::{noise, AudioDispatcher, AuthorizedWindow};
use crate::{config::{ReliabilityConfig, SchedulerConfig}, registry::Registry,
    relay_client::RelayHandle, scheduler::Scheduler};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::Arc;
use teale_protocol::{audio::{Failure, Frame, Language, MODEL, TASK, MAX_REPLY, MAX_REQUEST},
    IncomingRelayMessage, RelayDataPayload, RelaySessionPayload};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use x25519_dalek::{PublicKey, StaticSecret};

const FIXTURES: &str = include_str!("../../protocol/tests/fixtures/audio_relay_v1.jsonl");
const PEER: &str = "synthetic-supplier-id";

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Success, NoSpeech, WrongReady, WrongSender, WrongDestination, WrongSession,
    WrongPin, ShortHandshake, PlainHello, Billed, WrongId, Revoke, DropCaller,
    Timeout, Close, RelayLoss, Truncated, Oversized, Replay, DuplicateField, Flood,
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
        let result = if case == Case::NoSpeech {
            Frame::AudioError { request_id: id, code: Failure::NoSpeech }
        } else {
            Frame::AudioResult { request_id: id, text: "Olá.".into(), language: Language::Pt }
        };
        let mut json = result.encode().unwrap();
        if case == Case::DuplicateField {
            json = String::from_utf8(json).unwrap().replace("\"language\":", "\"language\":\"pt\",\"language\":").into_bytes();
        }
        let mut data = noise.encrypt(&json);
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
                self.data(&data, address).await;
                if case == Case::WrongSession { self.inbound(IncomingRelayMessage::RelayClose(self.address())).await; }
                if case == Case::Flood {
                    self.data(&data, self.address()).await;
                    self.data(&data, self.address()).await;
                }
            }
        }
        if !matches!(case, Case::Success | Case::NoSpeech) {
            let cancel = self.packet().await;
            let json = noise.decrypt(&cancel).unwrap();
            assert!(matches!(Frame::decode(&json, MAX_REPLY), Ok(Frame::AudioCancel { request_id: id }) if id == request_id));
        }
        self.finish().await;
    }
}

#[tokio::test(start_paused = true)]
async fn exchange_and_cleanup_over_existing_relay_events() {
    for case in [Case::Success, Case::NoSpeech, Case::DuplicateField, Case::WrongReady, Case::WrongSender, Case::WrongDestination,
        Case::WrongSession, Case::WrongPin, Case::ShortHandshake, Case::PlainHello, Case::Billed,
        Case::WrongId, Case::Revoke, Case::DropCaller, Case::Timeout, Case::Close, Case::RelayLoss,
        Case::Truncated, Case::Oversized, Case::Replay, Case::Flood] {
        let registry = Registry::new(ReliabilityConfig::default());
        registry.upsert_device(PEER.into(), "test".into(), caps(&[MODEL]));
        let scheduler = Scheduler::new(SchedulerConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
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
        if case == Case::Success {
            assert!(matches!(result, Ok(t) if t.text == "Olá." && t.language == Language::Pt));
        } else if case == Case::NoSpeech {
            assert!(matches!(result, Err(Failure::NoSpeech)));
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
    registry.upsert_device("other-id".into(), PEER.into(), caps(&[MODEL]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&["chat"]));
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device_with_tier(PEER.into(), "test".into(), caps(&[MODEL]), false, true);
    assert!(dispatcher.transcribe(window()).await.is_err());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[MODEL]));
    registry.mark_departed(PEER);
    assert!(dispatcher.transcribe(window()).await.is_err());
    drop(tx);
    assert!(AuthorizedWindow::from_admission(TASK,"teale/audio-auto",0,&[0;2],live).is_err());
    assert!(out.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn dropped_open_releases_waiter_and_single_flight_slot() {
    let registry = Registry::new(ReliabilityConfig::default());
    registry.upsert_device(PEER.into(), "test".into(), caps(&[MODEL]));
    let scheduler = Scheduler::new(SchedulerConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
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
