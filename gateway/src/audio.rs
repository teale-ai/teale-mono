//! In-process entry point for an admitted, free, audio-only PCM window.
//! No HTTP registration, credential lookup, model fallback or relay listener.
use base64::{engine::general_purpose::STANDARD, Engine};
use std::time::Duration;
use teale_protocol::audio::{self, Failure, Frame, Language, TASK};
use teale_protocol::{ClusterMessage, RelayDataPayload};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{registry::Registry, relay_client::RelayHandle, scheduler::Scheduler};

// Both consumers compile the same deployed WANKit-compatible implementation,
// including its Swift transport vectors. No PIN/UDP packet framing here.
#[allow(dead_code)]
#[path = "../../node/src/pin/noise.rs"]
pub(crate) mod noise;

const NOISE_OVERHEAD: usize = 24;
const MSG2_BYTES: usize = 1 + 32 + 12 + 16; // marker, ephemeral, timestamp, tag
const TIMEOUT: Duration = Duration::from_secs(60);

/// Invalid ends the caller's note with 422, so each one is logged where it
/// starts, in static words: no frame, text, id or size.
fn refused() -> Failure {
    tracing::warn!("audio rejected: supplier reply");
    Failure::Invalid
}

pub struct Transcript {
    pub text: String,
    pub language: Language,
}

/// Construct only in the trusted admission layer, after authentication and
/// PCM decoding. Send a change or drop the sender on EOF, expiry or revocation.
pub struct AuthorizedWindow<'a> {
    pcm: &'a [u8],
    lifetime: watch::Receiver<()>,
}

impl<'a> AuthorizedWindow<'a> {
    pub fn from_admission(
        verified_task: &str,
        verified_model: &str,
        max_cost: u64,
        pcm: &'a [u8],
        lifetime: watch::Receiver<()>,
    ) -> Result<Self, Failure> {
        if verified_task != TASK
            || verified_model != "teale/audio-auto"
            || max_cost != 0
            || !matches!(lifetime.has_changed(), Ok(false))
        {
            return Err(Failure::Unavailable);
        }
        if !audio::valid_pcm(pcm.len()) {
            return Err(Failure::Invalid);
        }
        Ok(Self { pcm, lifetime })
    }
}

/// Trusted node ID and WAN key provisioned together by the operator.
/// Discovery supplies availability; it cannot supply or override this pin.
pub struct AudioDispatcher<'a> {
    registry: &'a Registry,
    scheduler: &'a Scheduler,
    relay: &'a RelayHandle,
    peer: &'a str,
    pin: PublicKey,
    identity: &'a StaticSecret,
}

// One slot across all dispatchers sharing the gateway's relay handle.
pub(crate) struct Inbox {
    id: String,
    peer: String,
    packets: mpsc::Sender<Vec<u8>>,
    failure: Option<oneshot::Sender<()>>,
}

impl Inbox {
    fn fail(&mut self) {
        if let Some(signal) = self.failure.take() {
            let _ = signal.send(());
        }
    }
}

impl RelayHandle {
    pub(crate) fn fail_audio(&self, peer: Option<&str>) {
        if let Some(slot) = self
            .audio
            .lock()
            .as_mut()
            .filter(|s| peer.is_none_or(|p| p == s.peer))
        {
            slot.fail();
        }
    }

    pub(crate) fn audio_address_ok(&self, id: &str, from: &str, to: &str) -> bool {
        let mut inbox = self.audio.lock();
        let Some(slot) = inbox.as_mut().filter(|s| s.id == id) else {
            return true;
        };
        if slot.peer != from || self.node_id() != to {
            slot.fail();
        }
        slot.failure.is_some()
    }

    pub(crate) fn close_audio_incoming(&self, id: &str) -> bool {
        let mut inbox = self.audio.lock();
        let Some(slot) = inbox.as_mut().filter(|s| s.id == id) else {
            return false;
        };
        slot.fail();
        true
    }

    pub(crate) fn receive_audio(&self, data: &RelayDataPayload) -> bool {
        let mut inbox = self.audio.lock();
        let Some(slot) = inbox.as_mut().filter(|s| s.id == data.session_id) else {
            return false;
        };
        if slot.failure.is_none() {
            return true;
        }
        let cap = audio::MAX_REPLY + NOISE_OVERHEAD;
        let valid = slot.peer == data.from_node_id
            && self.node_id() == data.to_node_id
            && data
                .data
                .as_str()
                .filter(|s| s.len() <= cap.div_ceil(3) * 4)
                .and_then(|s| STANDARD.decode(s).ok())
                .is_some_and(|p| p.len() <= cap && slot.packets.try_send(p).is_ok());
        if !valid {
            slot.fail();
        }
        true
    }
}

struct Session<'a> {
    relay: &'a RelayHandle,
    registry: &'a Registry,
    peer: &'a str,
    id: String,
    cipher: Option<noise::NoiseSession>,
    outstanding: Option<String>,
}

impl Session<'_> {
    fn send(&self, bytes: &[u8]) -> Result<(), Failure> {
        self.relay
            .send_bytes(self.peer, &self.id, bytes)
            .map_err(|_| Failure::Unavailable)
    }
    fn seal(&mut self, frame: Frame) -> Result<Vec<u8>, Failure> {
        let json = frame.encode().map_err(|_| {
            tracing::warn!("audio rejected: request frame");
            Failure::Invalid
        })?;
        Ok(self
            .cipher
            .as_mut()
            .ok_or(Failure::Unavailable)?
            .encrypt(&json))
    }
    /// `packet` decrypted; it must carry `counter`.
    fn unseal(&mut self, packet: &[u8], limit: usize, counter: u64) -> Result<Vec<u8>, Failure> {
        if packet.len() > limit + NOISE_OVERHEAD || !packet.starts_with(&counter.to_le_bytes()) {
            return Err(refused());
        }
        self.cipher
            .as_mut()
            .ok_or(Failure::Unavailable)?
            .decrypt(packet)
            .map_err(|_| refused())
    }
    /// The next packet, which must carry `counter`, decrypted.
    async fn open(
        &mut self,
        packets: &mut mpsc::Receiver<Vec<u8>>,
        limit: usize,
        counter: u64,
    ) -> Result<Vec<u8>, Failure> {
        let packet = packets.recv().await.ok_or(Failure::Unavailable)?;
        self.unseal(&packet, limit, counter)
    }
    async fn read(
        &mut self,
        packets: &mut mpsc::Receiver<Vec<u8>>,
        limit: usize,
        counter: u64,
    ) -> Result<Frame, Failure> {
        let plain = self.open(packets, limit, counter).await?;
        Frame::decode(&plain, limit).map_err(|_| refused())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(request_id) = self.outstanding.take() {
            if let Ok(bytes) = self.seal(Frame::AudioCancel { request_id }) {
                let _ = self.send(&bytes);
            }
        }
        self.relay.close_audio_session(self.peer, &self.id);
        self.registry.dec_in_flight(self.peer, false);
        self.relay.audio.lock().take();
    }
}

impl<'a> AudioDispatcher<'a> {
    pub fn new(
        registry: &'a Registry,
        scheduler: &'a Scheduler,
        relay: &'a RelayHandle,
        peer: &'a str,
        pinned_wg_key: PublicKey,
        local_wg_key: &'a StaticSecret,
    ) -> Result<Self, Failure> {
        if peer.is_empty()
            || !local_wg_key
                .diffie_hellman(&pinned_wg_key)
                .was_contributory()
        {
            return Err(Failure::Invalid);
        }
        Ok(Self {
            registry,
            scheduler,
            relay,
            peer,
            pin: pinned_wg_key,
            identity: local_wg_key,
        })
    }

    /// The pinned peer advertises the audio capability (`audioCapabilities`
    /// on its latest registration or heartbeat, never `loadedModels`), is
    /// healthy, and has load room. `reserved`: this job holds one slot.
    fn available(&self, reserved: bool) -> bool {
        self.registry
            .audio_transcribe_supply(self.peer)
            .is_some_and(|d| self.scheduler.permits_audio(&d, self.registry, reserved))
    }

    pub async fn transcribe(&self, window: AuthorizedWindow<'_>) -> Result<Transcript, Failure> {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        let available = self.available(false);
        if !matches!(window.lifetime.has_changed(), Ok(false)) {
            return Err(Failure::Cancelled);
        }
        if !available {
            return Err(Failure::Unavailable);
        }
        let id = Uuid::new_v4().to_string();
        let (tx, mut packets) = mpsc::channel(2); // msg2 and encrypted hello can arrive together
        let (failure, mut failed) = oneshot::channel();
        {
            let mut slot = self.relay.audio.lock();
            if slot.is_some() || !self.registry.admit(self.peer, false, None) {
                return Err(Failure::Unavailable);
            }
            *slot = Some(Inbox {
                id: id.clone(),
                peer: self.peer.into(),
                packets: tx,
                failure: Some(failure),
            });
        }
        let mut session = Session {
            relay: self.relay,
            registry: self.registry,
            peer: self.peer,
            id,
            cipher: None,
            outstanding: None,
        };
        let mut lifetime = window.lifetime.clone();
        tokio::select! {
            biased;
            _ = lifetime.changed() => Err(Failure::Cancelled),
            _ = &mut failed => Err(Failure::Unavailable),
            _ = tokio::time::sleep_until(deadline) => Err(Failure::Unavailable),
            result = self.exchange(&mut session, &mut packets, &window, deadline) => result,
        }
    }

    fn live(
        &self,
        window: &AuthorizedWindow<'_>,
        deadline: tokio::time::Instant,
    ) -> Result<(), Failure> {
        if !matches!(window.lifetime.has_changed(), Ok(false)) {
            return Err(Failure::Cancelled);
        }
        if tokio::time::Instant::now() >= deadline || !self.available(true) {
            return Err(Failure::Unavailable);
        }
        Ok(())
    }

    /// One authenticated packet (decrypted, in counter order) while job
    /// `id` waits. Only a control message the Mac sends unprompted on this
    /// session is skipped (None); only this request's audioResult or
    /// audioError is the reply (Some). Skipped, at fd80aa93:
    /// - `heartbeat`: the Mac's loop writes one to every connected peer,
    ///   this relay session included (mac-app/Sources/WANKit/WANManager.swift:1285-1297);
    ///   its advert is applied at once.
    /// - `audioHello`: re-announced on every authenticated relay session when
    ///   a Whisper receiver is installed (WANManager.swift:327-336).
    ///
    /// Anything else fails the job at once (Invalid): a reply with another
    /// request id, any other message type (a heartbeatAck too: this gateway
    /// sends no heartbeat here, WANManager.swift:894-907) or a frame that
    /// does not decode.
    fn reply_for(&self, plain: &[u8], id: &str) -> Result<Option<Frame>, Failure> {
        if let (Some(ClusterMessage::Heartbeat(_)), Some(advertised)) =
            (ClusterMessage::parse(plain), audio::heartbeat(plain))
        {
            self.registry.audio_heartbeat(self.peer, advertised);
            return Ok(None);
        }
        let frame = Frame::decode(plain, audio::MAX_REPLY).map_err(|_| refused())?;
        match &frame {
            Frame::AudioHello { .. } => Ok(None),
            Frame::AudioResult { request_id, .. } | Frame::AudioError { request_id, .. }
                if request_id == id =>
            {
                Ok(Some(frame))
            }
            _ => Err(refused()),
        }
    }

    async fn exchange(
        &self,
        session: &mut Session<'_>,
        packets: &mut mpsc::Receiver<Vec<u8>>,
        window: &AuthorizedWindow<'_>,
        deadline: tokio::time::Instant,
    ) -> Result<Transcript, Failure> {
        self.relay
            .begin_open(self.peer, &session.id)
            .map_err(|_| Failure::Unavailable)?
            .await
            .map_err(|_| Failure::Unavailable)?
            .map_err(|_| Failure::Unavailable)?;
        let ephemeral = StaticSecret::from(rand::random::<[u8; 32]>());
        let (msg1, state) = noise::initiator_begin(
            self.identity,
            &self.pin,
            ephemeral,
            &noise::timestamp_payload(),
        );
        let mut handshake = vec![0x01];
        handshake.extend_from_slice(&msg1);
        session.send(&handshake)?;
        let reply = packets.recv().await.ok_or(Failure::Unavailable)?;
        if reply.len() != MSG2_BYTES || reply[0] != 0x02 {
            return Err(refused());
        }
        let keys = noise::initiator_finish(state, &reply[1..]).map_err(|_| refused())?;
        session.cipher = Some(noise::NoiseSession::new(keys));
        if !matches!(
            session.read(packets, audio::MAX_HELLO, 0).await?,
            Frame::AudioHello { .. }
        ) {
            return Err(refused());
        }
        let id = Uuid::new_v4();
        let request = Frame::request(id, window.pcm).map_err(|_| {
            tracing::warn!("audio rejected: request frame");
            Failure::Invalid
        })?;
        let bytes = session.seal(request)?;
        {
            let slot = self.relay.audio.lock();
            if !slot
                .as_ref()
                .is_some_and(|s| s.id == session.id && s.failure.is_some())
            {
                return Err(Failure::Unavailable);
            }
            self.live(window, deadline)?;
            session.send(&bytes)?;
        }
        let id = id.to_string();
        session.outstanding = Some(id.clone());
        // The Mac counts this session among its connected peers, so its
        // heartbeat loop writes here too, encrypted, in counter order.
        // `reply_for` skips only its expected unprompted control messages;
        // skipped frames never extend the job's original deadline, which
        // `transcribe` holds over this whole exchange.
        let mut counter = 1;
        let response = loop {
            let plain = session.open(packets, audio::MAX_REPLY, counter).await?;
            counter += 1;
            if let Some(frame) = self.reply_for(&plain, &id)? {
                break frame;
            }
        };
        // This job's terminal reply is taken: the supplier is done with it, so
        // no audioCancel follows from here, whatever happens to its result.
        session.outstanding = None;
        let slot = self.relay.audio.lock();
        if !slot
            .as_ref()
            .is_some_and(|s| s.id == session.id && s.failure.is_some())
        {
            return Err(Failure::Unavailable);
        }
        self.live(window, deadline)?;
        // Packets already queued behind the reply follow the same rule; a
        // second reply, or one that fails its counter or decryption, is not.
        while let Ok(packet) = packets.try_recv() {
            let plain = session.unseal(&packet, audio::MAX_REPLY, counter)?;
            counter += 1;
            if self.reply_for(&plain, &id)?.is_some() {
                return Err(refused());
            }
        }
        match response {
            // Whisper heard nothing (the Mac logs code=ok): no speech, in
            // whatever language it guessed.
            Frame::AudioResult {
                request_id, text, ..
            } if request_id == id && text.trim().is_empty() => Err(Failure::NoSpeech),
            Frame::AudioResult {
                request_id,
                language: Language::Other,
                ..
            } if request_id == id => {
                tracing::warn!("audio rejected: language");
                Err(Failure::Invalid)
            }
            Frame::AudioResult {
                request_id,
                text,
                language,
            } if request_id == id => Ok(Transcript { text, language }),
            Frame::AudioError { request_id, code } if request_id == id => {
                // The code is one fixed word; no audio or transcript is logged.
                tracing::warn!(
                    node = self.peer,
                    code = code.as_str(),
                    "audio job refused by supplier"
                );
                Err(code.failure())
            }
            _ => Err(refused()),
        }
    }
}
