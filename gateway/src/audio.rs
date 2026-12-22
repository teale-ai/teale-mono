//! In-process entry point for an admitted, free, audio-only PCM window.
//! No HTTP registration, credential lookup, model fallback or relay listener.
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use teale_protocol::audio::{self, Failure, Frame, Service};
use teale_protocol::{ClusterMessage, RelayDataPayload};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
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
pub(crate) const WINDOW_TIMEOUT: Duration = Duration::from_secs(60);
/// The Qwen step of an automatic window: the Mac ends a job at 28 to 30 seconds.
pub(crate) const QWEN_AUTO_TIMEOUT: Duration = Duration::from_secs(30);

/// Invalid ends the caller's note with 422, so each one is logged where it
/// starts, in static words: no frame, text, id or size.
fn refused() -> Failure {
    tracing::warn!("audio rejected: supplier reply");
    Failure::Invalid
}

/// A packet or frame this job cannot use: wrong counter, size or
/// authentication, or not a frame it expects.
struct Unreadable;

pub struct Transcript {
    pub text: String,
    pub language: String,
}

pub(crate) enum Answer {
    Speech(Transcript),
    /// The exact advert on which the matching empty result arrived.
    Empty(watch::Receiver<()>),
}

impl Answer {
    pub(crate) fn transcript(self) -> Result<Transcript, Failure> {
        match self {
            Self::Speech(text) => Ok(text),
            Self::Empty(_) => Err(Failure::NoSpeech),
        }
    }
}

/// Only the first PCM send after an empty answer is a new ask. A busy
/// fallback or transport resend continues that ask.
pub(crate) struct Reask<'a> {
    /// Present only when returning to the supplier that answered.
    pub answering_advert: Option<&'a watch::Receiver<()>>,
    pub previous_pair_active: &'a (dyn Fn() -> bool + Sync),
    /// Shared by the cancellation check and the send, then read by the route.
    pub sent: AtomicBool,
}

/// Construct only in the trusted admission layer, after authentication and
/// PCM decoding. Send a change or drop the sender on EOF, expiry or revocation.
pub struct AuthorizedWindow<'a> {
    service: Service,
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
        // The public single-supplier entry point has no per-attempt PIN policy.
        if Service::from_grant(verified_task, verified_model) != Some(Service::Whisper) {
            return Err(Failure::Unavailable);
        }
        Self::for_service(Service::Whisper, max_cost, pcm, lifetime)
    }

    pub(crate) fn for_service(
        service: Service,
        max_cost: u64,
        pcm: &'a [u8],
        lifetime: watch::Receiver<()>,
    ) -> Result<Self, Failure> {
        if max_cost != 0 || !matches!(lifetime.has_changed(), Ok(false)) {
            return Err(Failure::Unavailable);
        }
        if !audio::valid_pcm(pcm.len()) {
            return Err(Failure::Invalid);
        }
        Ok(Self {
            service,
            pcm,
            lifetime,
        })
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

/// How one attempt ended, for a grant's ordered route. TryNext: nothing was
/// sent, or the supplier answered `busy` before starting work. Lost: the
/// request was sent, then lost before an authenticated terminal reply; only
/// a resend may follow. Denied: the caller, the grant or the selected pair
/// is gone. Stop ends the attempt. An unsent re-ask keeps the previous empty answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptError {
    TryNext,
    Lost,
    Denied,
    Stop(Failure),
}

impl From<Failure> for AttemptError {
    fn from(error: Failure) -> Self {
        Self::Stop(error)
    }
}

impl AttemptError {
    pub(crate) fn failure(self) -> Failure {
        match self {
            Self::TryNext | Self::Lost => Failure::Unavailable,
            Self::Denied => Failure::Cancelled,
            Self::Stop(failure) => failure,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub per_supplier: usize,
    pub total: usize,
}

impl Limits {
    pub const SINGLE: Self = Self {
        per_supplier: 1,
        total: 1,
    };
    pub const MAX_ACTIVE: usize = 2;
}

/// Voice notes in progress at once, per counter: the ordinary notes', and
/// each explicit Qwen route's. The pilot keeps its one note.
pub(crate) const NOTES_IN_PROGRESS: usize = 32;

/// One attempt's time. `segment` ends every attempt for the window; `setup`
/// ends the relay open and handshake; `in_flight` caps the wait for the
/// reply once the request is sent (None: until `segment`).
#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub segment: Instant,
    pub setup: Instant,
    pub in_flight: Option<Duration>,
}

struct Packet {
    received: Instant,
    bytes: Vec<u8>,
}

// The relay serializes packet admission and transport loss for a session.
// Dropping the registry's current advert also closes admission to that session.
pub(crate) struct Inbox {
    peer: String,
    service: Service,
    packets: mpsc::Sender<Packet>,
    failure: watch::Sender<Option<AttemptError>>,
    advert: watch::Receiver<()>,
}

impl Inbox {
    fn status(&self) -> Result<(), AttemptError> {
        if let Some(error) = *self.failure.borrow() {
            return Err(error);
        }
        self.advert
            .has_changed()
            .map(|_| ())
            .map_err(|_| AttemptError::TryNext)
    }

    fn fail(&self, error: AttemptError) {
        self.failure.send_if_modified(|previous| {
            if previous.is_some() {
                return false;
            }
            *previous = Some(error);
            true
        });
    }
}

struct Incoming {
    packets: mpsc::Receiver<Packet>,
    failure: watch::Receiver<Option<AttemptError>>,
    advert: watch::Receiver<()>,
}

impl Incoming {
    async fn failed(
        failure: &mut watch::Receiver<Option<AttemptError>>,
        advert: &mut watch::Receiver<()>,
    ) -> AttemptError {
        tokio::select! {
            biased;
            result = failure.wait_for(Option::is_some) =>
                result.ok().and_then(|value| *value).unwrap_or(AttemptError::Stop(Failure::Unavailable)),
            _ = advert.changed() => AttemptError::TryNext,
        }
    }

    async fn next_reply(&mut self, deadline: Instant) -> Result<Packet, AttemptError> {
        let packet = tokio::select! {
            biased;
            packet = self.packets.recv() => packet,
            _ = Self::failed(&mut self.failure, &mut self.advert) => self.packets.try_recv().ok(),
            _ = tokio::time::sleep_until(deadline) => self.packets.try_recv().ok(),
        };
        packet
            .filter(|p| p.received < deadline)
            .ok_or(AttemptError::Lost)
    }
}

impl RelayHandle {
    pub(crate) fn fail_audio(&self, peer: Option<&str>) {
        for slot in self
            .audio
            .lock()
            .values()
            .filter(|s| peer.is_none_or(|p| p == s.peer))
        {
            slot.fail(AttemptError::TryNext);
        }
    }

    pub(crate) fn audio_address_ok(&self, id: &str, from: &str, to: &str) -> bool {
        let inbox = self.audio.lock();
        let Some(slot) = inbox.get(id) else {
            return true;
        };
        if slot.peer != from || self.node_id() != to {
            slot.fail(AttemptError::Stop(Failure::Unavailable));
        }
        slot.status().is_ok()
    }

    pub(crate) fn close_audio_incoming(&self, id: &str) -> bool {
        let inbox = self.audio.lock();
        let Some(slot) = inbox.get(id) else {
            return false;
        };
        // An explicit close can also mean the peer rejected authentication.
        slot.fail(AttemptError::Stop(Failure::Unavailable));
        true
    }

    pub(crate) fn receive_audio(&self, data: &RelayDataPayload) -> bool {
        let inbox = self.audio.lock();
        let Some(slot) = inbox.get(&data.session_id) else {
            return false;
        };
        if slot.status().is_err() {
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
                .is_some_and(|p| {
                    p.len() <= cap
                        && slot
                            .packets
                            .try_send(Packet {
                                received: Instant::now(),
                                bytes: p,
                            })
                            .is_ok()
                });
        if !valid {
            slot.fail(AttemptError::Stop(Failure::Unavailable));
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
    fn unseal(&mut self, packet: &[u8], limit: usize, counter: u64) -> Result<Vec<u8>, Unreadable> {
        if packet.len() > limit + NOISE_OVERHEAD || !packet.starts_with(&counter.to_le_bytes()) {
            return Err(Unreadable);
        }
        self.cipher
            .as_mut()
            .ok_or(Unreadable)?
            .decrypt(packet)
            .map_err(|_| Unreadable)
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
        self.relay.audio.lock().remove(&self.id);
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
    pub(crate) fn available(&self, service: Service, reserved: bool) -> bool {
        self.registry
            .audio_service_supply(self.peer, service)
            .is_some_and(|d| self.scheduler.permits_audio(&d, self.registry, reserved))
    }

    /// One attempt on this supplier alone, with the whole 60 seconds.
    pub async fn transcribe(&self, window: AuthorizedWindow<'_>) -> Result<Transcript, Failure> {
        let deadline = Instant::now() + WINDOW_TIMEOUT;
        let budget = Budget {
            segment: deadline,
            setup: deadline,
            in_flight: None,
        };
        self.attempt(&window, budget, Limits::SINGLE, &|| true, None)
            .await
            .map_err(AttemptError::failure)
            .and_then(Answer::transcript)
    }

    pub(crate) async fn attempt(
        &self,
        window: &AuthorizedWindow<'_>,
        budget: Budget,
        limits: Limits,
        active: &(dyn Fn() -> bool + Sync),
        reask: Option<&Reask<'_>>,
    ) -> Result<Answer, AttemptError> {
        let pending = || reask.filter(|ask| !ask.sent.load(Ordering::Relaxed));
        let authorized = || active() && pending().is_none_or(|ask| (ask.previous_pair_active)());
        let check = || {
            if !matches!(window.lifetime.has_changed(), Ok(false)) || !authorized() {
                return Err(AttemptError::Denied);
            }
            if Instant::now() >= budget.segment {
                return Err(if pending().is_some() {
                    AttemptError::TryNext
                } else {
                    AttemptError::Stop(Failure::Unavailable)
                });
            }
            Ok(())
        };
        check()?;
        if !self.available(window.service, false) {
            return Err(AttemptError::TryNext);
        }
        let id = Uuid::new_v4().to_string();
        let advert = self
            .registry
            .audio_advert(self.peer, window.service)
            .ok_or(AttemptError::TryNext)?;
        if reask
            .and_then(|ask| ask.answering_advert)
            .is_some_and(|previous| !previous.same_channel(&advert))
        {
            return Err(AttemptError::TryNext);
        }
        let (tx, packets) = mpsc::channel(2); // msg2 and encrypted hello can arrive together
        let (failure, failed) = watch::channel(None);
        let mut incoming = Incoming {
            packets,
            failure: failed,
            advert: advert.clone(),
        };
        {
            let mut slot = self.relay.audio.lock();
            // `total` caps this window's service alone, both Qwen asks as one;
            // `per_supplier` counts every service.
            let service = slot
                .values()
                .filter(|s| s.service.profile() == window.service.profile());
            if service.count() >= limits.total.min(Limits::MAX_ACTIVE)
                || slot.values().filter(|s| s.peer == self.peer).count() >= limits.per_supplier
                || !self.registry.admit(self.peer, false, None)
            {
                return Err(AttemptError::TryNext);
            }
            slot.insert(
                id.clone(),
                Inbox {
                    peer: self.peer.into(),
                    service: window.service,
                    packets: tx,
                    failure,
                    advert,
                },
            );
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
        let revoked = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !authorized() {
                    return;
                }
            }
        };
        let exchange = async {
            if reask.is_some() && Instant::now() >= budget.setup {
                return Err(AttemptError::TryNext);
            }
            tokio::select! {
                biased;
                error = Incoming::failed(&mut incoming.failure, &mut incoming.advert) => return Err(error),
                _ = tokio::time::sleep_until(budget.setup) => return Err(AttemptError::TryNext),
                result = self.handshake(window.service, &mut session, &mut incoming.packets, budget.setup) => result?,
            }
            self.exchange(&mut session, &mut incoming, window, budget, &check, reask)
                .await
        };
        let result = tokio::select! {
            biased;
            _ = lifetime.changed() => Err(AttemptError::Denied),
            _ = revoked => Err(AttemptError::Denied),
            _ = tokio::time::sleep_until(budget.segment) => Err(Failure::Unavailable.into()),
            result = exchange => result,
        };
        check()?;
        result
    }

    /// One authenticated packet (decrypted, in counter order) while job
    /// `id` waits. Only a control message the Mac sends unprompted on this
    /// session is skipped (None); only this request's audioResult or
    /// audioError is the reply (Some). Skipped, at fd80aa93:
    /// - `heartbeat`: the Mac's loop writes one to every connected peer,
    ///   this relay session included (mac-app/Sources/WANKit/WANManager.swift:1285-1297);
    ///   its advert is applied at once, and a withdrawal ends the job.
    /// - `audioHello`: re-announced on every authenticated relay session when
    ///   a Whisper receiver is installed (WANManager.swift:327-336).
    ///
    /// Anything else is unreadable for this job: a reply with another
    /// request id, any other message type (a heartbeatAck too: this gateway
    /// sends no heartbeat here, WANManager.swift:894-907) or a frame that
    /// does not decode.
    fn reply_for(
        &self,
        service: Service,
        plain: &[u8],
        id: &str,
    ) -> Result<Option<Frame>, AttemptError> {
        if let (Some(ClusterMessage::Heartbeat(_)), Some(advertised)) =
            (ClusterMessage::parse(plain), audio::heartbeat_offer(plain))
        {
            self.registry.update_audio_adverts(self.peer, advertised);
            return Ok(None);
        }
        let frame =
            Frame::decode_supplier(plain, audio::MAX_REPLY).map_err(|error| match error {
                audio::SupplierFrameError::HelloPolicy => AttemptError::Stop(refused()),
                audio::SupplierFrameError::Unreadable => AttemptError::Lost,
            })?;
        match &frame {
            Frame::AudioHello { .. }
                if service == Service::Whisper && frame.matches_hello(service) =>
            {
                Ok(None)
            }
            Frame::AudioHello { .. } => Err(AttemptError::Stop(refused())),
            Frame::AudioResult { request_id, .. } | Frame::AudioError { request_id, .. }
                if request_id == id =>
            {
                Ok(Some(frame))
            }
            _ => Err(AttemptError::Lost),
        }
    }

    async fn handshake(
        &self,
        service: Service,
        session: &mut Session<'_>,
        packets: &mut mpsc::Receiver<Packet>,
        deadline: Instant,
    ) -> Result<(), AttemptError> {
        self.relay
            .begin_open(self.peer, &session.id)
            .map_err(|_| AttemptError::TryNext)?
            .await
            .map_err(|_| AttemptError::TryNext)?
            .map_err(|_| AttemptError::TryNext)?;
        let ephemeral = StaticSecret::from(rand::random::<[u8; 32]>());
        let (msg1, state) = noise::initiator_begin(
            self.identity,
            &self.pin,
            ephemeral,
            &noise::timestamp_payload(),
        );
        let mut handshake = vec![0x01];
        handshake.extend_from_slice(&msg1);
        if Instant::now() >= deadline {
            return Err(AttemptError::TryNext);
        }
        session
            .send(&handshake)
            .map_err(|_| AttemptError::TryNext)?;
        let reply = Self::setup_packet(packets, deadline).await?;
        if reply.len() != MSG2_BYTES || reply[0] != 0x02 {
            return Err(refused().into());
        }
        let keys = noise::initiator_finish(state, &reply[1..]).map_err(|_| refused())?;
        session.cipher = Some(noise::NoiseSession::new(keys));
        let hello = Self::setup_packet(packets, deadline).await?;
        let plain = session
            .unseal(&hello, audio::MAX_HELLO, 0)
            .map_err(|_| refused())?;
        if !matches!(
            Frame::decode(&plain, audio::MAX_HELLO),
            Ok(frame) if frame.matches_hello(service)
        ) {
            return Err(refused().into());
        }
        Ok(())
    }

    async fn setup_packet(
        packets: &mut mpsc::Receiver<Packet>,
        deadline: Instant,
    ) -> Result<Vec<u8>, AttemptError> {
        let packet = packets.recv().await.ok_or(AttemptError::TryNext)?;
        if Instant::now() >= deadline {
            return Err(AttemptError::TryNext);
        }
        Ok(packet.bytes)
    }

    /// Job `id`'s terminal reply. Any packet that cannot be read as one
    /// loses the request.
    async fn reply(
        &self,
        service: Service,
        session: &mut Session<'_>,
        incoming: &mut Incoming,
        id: &str,
        counter: &mut u64,
        deadline: Instant,
    ) -> Result<Frame, AttemptError> {
        loop {
            let packet = incoming.next_reply(deadline).await?;
            let plain = session
                .unseal(&packet.bytes, audio::MAX_REPLY, *counter)
                .map_err(|_| AttemptError::Lost)?;
            *counter += 1;
            if let Some(frame) = self.reply_for(service, &plain, id)? {
                return Ok(frame);
            }
        }
    }

    async fn exchange(
        &self,
        session: &mut Session<'_>,
        incoming: &mut Incoming,
        window: &AuthorizedWindow<'_>,
        budget: Budget,
        check: &(dyn Fn() -> Result<(), AttemptError> + Sync),
        reask: Option<&Reask<'_>>,
    ) -> Result<Answer, AttemptError> {
        let id = Uuid::new_v4();
        let request = Frame::request_for(window.service, id, window.pcm).map_err(|_| {
            tracing::warn!("audio rejected: request frame");
            Failure::Invalid
        })?;
        let bytes = session.seal(request)?;
        check()?;
        let sent = {
            let slot = self.relay.audio.lock();
            slot.get(&session.id)
                .ok_or(AttemptError::TryNext)?
                .status()?;
            if !matches!(window.lifetime.has_changed(), Ok(false)) {
                return Err(AttemptError::Denied);
            }
            if !self.available(window.service, true) {
                return Err(AttemptError::TryNext);
            }
            let sent = Instant::now();
            if sent >= budget.setup {
                return Err(AttemptError::TryNext);
            }
            session.send(&bytes).map_err(|_| AttemptError::TryNext)?;
            sent
        };
        if let Some(ask) = reask {
            ask.sent.store(true, Ordering::Relaxed);
            tracing::warn!("audio empty window: asking again");
        }
        let deadline = budget
            .in_flight
            .map_or(budget.segment, |limit| budget.segment.min(sent + limit));
        let id = id.to_string();
        session.outstanding = Some(id.clone());
        // The Mac counts this session among its connected peers, so its
        // heartbeat loop writes here too, encrypted, in counter order.
        // `reply_for` skips only its expected unprompted control messages;
        // skipped frames never extend the attempt's time, which `attempt`
        // and the in-flight cap below hold over this whole exchange.
        let mut counter = 1;
        // Take the matching terminal reply, including an empty result, before trailing events.
        let response = self
            .reply(
                window.service,
                session,
                incoming,
                &id,
                &mut counter,
                deadline,
            )
            .await?;
        session.outstanding = None;
        check()?;
        // Observe already queued heartbeat adverts. Later packets cannot
        // replace a completed job, and arrivals cannot extend this snapshot.
        for packet_counter in (counter..).take(incoming.packets.len()) {
            let Ok(packet) = incoming.packets.try_recv() else {
                break;
            };
            let Ok(plain) = session.unseal(&packet.bytes, audio::MAX_REPLY, packet_counter) else {
                break;
            };
            if let (Some(ClusterMessage::Heartbeat(_)), Some(advertised)) = (
                ClusterMessage::parse(&plain),
                audio::heartbeat_offer(&plain),
            ) {
                self.registry.update_audio_adverts(self.peer, advertised);
            }
        }
        match response {
            Frame::AudioResult { ref language, .. }
                if window.service == Service::QwenMandarin && language != "zh" =>
            {
                Err(refused().into())
            }
            // Whisper heard nothing (the Mac logs code=ok): no speech, in
            // whatever language it guessed.
            Frame::AudioResult {
                request_id, text, ..
            } if request_id == id && text.trim().is_empty() => {
                Ok(Answer::Empty(incoming.advert.clone()))
            }
            Frame::AudioResult {
                request_id,
                text,
                language,
            } if request_id == id => {
                if !audio::valid_language_code(&language) {
                    tracing::warn!("audio rejected: language");
                    return Err(Failure::Invalid.into());
                }
                Ok(Answer::Speech(Transcript { text, language }))
            }
            Frame::AudioError { request_id, code } if request_id == id => {
                // The code is one fixed word; no audio or transcript is logged.
                tracing::warn!(code = code.as_str(), "audio job refused by supplier");
                if code == audio::ErrorCode::Busy {
                    // Authenticated, matching terminal refusal before the receiver starts work.
                    Err(AttemptError::TryNext)
                } else if code.failure() == Failure::Invalid {
                    Err(refused().into())
                } else {
                    Err(code.failure().into())
                }
            }
            _ => Err(refused().into()),
        }
    }
}
