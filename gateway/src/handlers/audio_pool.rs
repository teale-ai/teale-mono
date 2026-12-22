//! Ordered audio routes across trusted suppliers: failover, and one resend
//! of a window lost in flight. Nothing here knows where a route's suppliers
//! or eligibility come from; the PIN setting builds them today.
use crate::audio::{
    Answer, AttemptError, AudioDispatcher, AuthorizedWindow, Budget, Limits, Reask,
    QWEN_AUTO_TIMEOUT, WINDOW_TIMEOUT,
};
use crate::handlers::audio_http::{AdmittedPcm, AudioPeer, Engine, Failure, Segment, Verdict};
use crate::{registry::Registry, relay_client::RelayHandle, scheduler::Scheduler};
use async_trait::async_trait;
use std::{collections::HashMap, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use teale_protocol::audio::{
    qwen_auto_language, qwen_knows_whisper_language, Failure as PeerFailure, Service,
};
use tokio::{
    sync::{watch, Notify},
    time::Instant,
};
use x25519_dalek::{PublicKey, SharedSecret, StaticSecret};

/// Relay open and handshake, while a later candidate waits.
const SETUP: Duration = Duration::from_secs(5);
/// The wait for a reply once the audio is sent, while a resend remains.
const IN_FLIGHT: Duration = Duration::from_secs(20);
/// Allow a one-second model reply and another second for relay overhead.
const REASK_FLOOR: Duration = Duration::from_secs(2);
/// The longest wait for a turn at a Mac. The ask then ends as an ask at a
/// busy Mac ended before turns.
pub(crate) const TURN_WAIT: Duration = Duration::from_secs(120);

/// A supplier's node ID and exchange public key from trusted enrollment.
pub(crate) struct Supplier {
    pub id: String,
    pub key: PublicKey,
}

/// Whether a grant may still use a supplier: checked before selection,
/// before sending, while waiting and before taking a result.
pub(crate) type Eligible = Arc<dyn Fn(&Supplier) -> bool + Send + Sync>;

/// What every route of one gateway shares.
pub(crate) struct Pool {
    pub registry: Arc<Registry>,
    pub scheduler: Arc<Scheduler>,
    pub relay: RelayHandle,
    pub identity: StaticSecret,
    pub empty_reasks: u8,
    pub turns: Turns,
}

/// Turns at the Macs, first come, first served: one session per Mac across
/// services (`per_supplier`) and each service's session cap (`total`),
/// counted as `attempt` counts them. A window keeps its turn while it asks
/// the same Mac again and gives it back before it waits for another.
#[derive(Default)]
pub(crate) struct Turns(parking_lot::Mutex<Line>);

#[derive(Default)]
struct Line {
    /// Each turn given: the Mac, and the service as the session cap counts it.
    held: Vec<(String, Service)>,
    /// In arrival order.
    waiting: Vec<Waiter>,
    arrivals: u64,
    /// The notes that have logged their first wait, while they last.
    noted: Vec<watch::Receiver<()>>,
}

struct Waiter {
    arrival: u64,
    service: Service,
    limits: Limits,
    /// In route order.
    macs: Vec<String>,
    given: Option<String>,
    wake: Arc<Notify>,
}

impl Line {
    fn free(&self, mac: &str, service: Service, limits: Limits) -> bool {
        self.held.iter().filter(|(held, _)| held == mac).count() < limits.per_supplier
            && self
                .held
                .iter()
                .filter(|(_, held)| *held == service.profile())
                .count()
                < limits.total.min(Limits::MAX_ACTIVE)
    }

    /// Each free turn goes to the first waiter that can take it, at the
    /// first of its Macs that is free.
    fn give(&mut self) {
        for index in 0..self.waiting.len() {
            let waiter = &self.waiting[index];
            if waiter.given.is_some() {
                continue;
            }
            let Some(mac) = waiter
                .macs
                .iter()
                .find(|mac| self.free(mac, waiter.service, waiter.limits))
                .cloned()
            else {
                continue;
            };
            self.held.push((mac.clone(), waiter.service.profile()));
            let waiter = &mut self.waiting[index];
            waiter.given = Some(mac);
            waiter.wake.notify_one();
        }
    }

    fn release(&mut self, mac: &str, service: Service) {
        if let Some(at) = self
            .held
            .iter()
            .position(|(held, profile)| held == mac && *profile == service)
        {
            self.held.swap_remove(at);
        }
        self.give();
    }
}

/// One window's turn at one Mac, given back when dropped.
pub(crate) struct Turn<'a> {
    turns: &'a Turns,
    mac: String,
    service: Service,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.turns.0.lock().release(&self.mac, self.service);
    }
}

/// A window in the line. Dropped, it leaves the line and never takes a turn.
struct Waiting<'a> {
    turns: &'a Turns,
    arrival: u64,
    wake: Arc<Notify>,
}

impl<'a> Waiting<'a> {
    async fn given(&self) -> Turn<'a> {
        loop {
            {
                let mut line = self.turns.0.lock();
                let at = line
                    .waiting
                    .iter()
                    .position(|w| w.arrival == self.arrival)
                    .expect("a waiter stays in line until it leaves");
                if line.waiting[at].given.is_some() {
                    let waiter = line.waiting.remove(at);
                    return Turn {
                        turns: self.turns,
                        mac: waiter.given.unwrap_or_default(),
                        service: waiter.service.profile(),
                    };
                }
            }
            self.wake.notified().await;
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut line = self.turns.0.lock();
        let Some(at) = line.waiting.iter().position(|w| w.arrival == self.arrival) else {
            return;
        };
        let waiter = line.waiting.remove(at);
        if let Some(mac) = waiter.given {
            line.release(&mac, waiter.service.profile());
        }
    }
}

impl Turns {
    /// This Mac's turn, if it is free now.
    pub(crate) fn take(&self, mac: &str, service: Service, limits: Limits) -> Option<Turn<'_>> {
        let mut line = self.0.lock();
        line.free(mac, service, limits).then(|| {
            line.held.push((mac.into(), service.profile()));
            Turn {
                turns: self,
                mac: mac.into(),
                service: service.profile(),
            }
        })
    }

    fn line_up(&self, macs: Vec<String>, service: Service, limits: Limits) -> Waiting<'_> {
        let mut line = self.0.lock();
        line.arrivals += 1;
        let arrival = line.arrivals;
        let wake = Arc::new(Notify::new());
        line.waiting.push(Waiter {
            arrival,
            service,
            limits,
            macs,
            given: None,
            wake: wake.clone(),
        });
        line.give();
        Waiting {
            turns: self,
            arrival,
            wake,
        }
    }

    /// True once for each note (its lifetime) that waits.
    fn first_wait(&self, note: &watch::Receiver<()>) -> bool {
        let mut line = self.0.lock();
        line.noted.retain(|seen| seen.has_changed().is_ok());
        if line.noted.iter().any(|seen| seen.same_channel(note)) {
            return false;
        }
        line.noted.push(note.clone());
        true
    }
}

pub(crate) struct Route {
    pub service: Service,
    /// Sized from this service's routes alone; another service never changes it.
    pub limits: Limits,
    pub pool: Arc<Pool>,
    /// The primary first, then the backups in order.
    pub suppliers: Vec<Supplier>,
    pub eligible: Eligible,
}

impl Route {
    pub fn any_eligible(&self) -> bool {
        self.suppliers.iter().any(|s| (self.eligible)(s))
    }

    fn dispatcher<'a>(
        &'a self,
        supplier: &'a Supplier,
    ) -> Result<AudioDispatcher<'a>, PeerFailure> {
        AudioDispatcher::new(
            &self.pool.registry,
            &self.pool.scheduler,
            &self.pool.relay,
            &supplier.id,
            supplier.key,
            &self.pool.identity,
        )
    }

    /// Waits for the first of `busy` (in route order when several are free
    /// at once) whose turn is free, and returns it with its turn and the
    /// time waited. Err(None): no turn within `TURN_WAIT`. Err(Some): the
    /// note, or every waited Mac's pair, ended first.
    async fn wait(
        &self,
        note: &watch::Receiver<()>,
        busy: &[usize],
    ) -> Result<(usize, Turn<'_>, Duration), Option<Failure>> {
        let start = Instant::now();
        let turns = &self.pool.turns;
        if turns.first_wait(note) {
            tracing::info!("audio note: waited for a Mac");
        }
        let macs = busy.iter().map(|&i| self.suppliers[i].id.clone()).collect();
        let waiting = turns.line_up(macs, self.service, self.limits);
        let mut ended = note.clone();
        let paired = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !busy.iter().any(|&i| (self.eligible)(&self.suppliers[i])) {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = ended.changed() => Err(Some(Failure::Denied)),
            turn = waiting.given() => {
                let index = busy
                    .iter()
                    .copied()
                    .find(|&i| self.suppliers[i].id == turn.mac)
                    .expect("a turn at a waited Mac");
                Ok((index, turn, start.elapsed()))
            }
            _ = paired => Err(Some(Failure::Denied)),
            _ = tokio::time::sleep_until(start + TURN_WAIT) => {
                tracing::warn!("audio window: no turn");
                Err(None)
            }
        }
    }
}

#[async_trait]
impl AudioPeer for Route {
    /// One window, one 60-second budget (30 for an automatic Qwen window).
    /// Suppliers are tried in order; only
    /// an attempt that sent nothing, or a `busy` reply, moves on. An empty
    /// reply may start another ask at the supplier that answered. A request
    /// lost in flight is sent once more: to the next eligible supplier in
    /// order, else to the same one. One result per window, never two.
    /// A supplier in another window's turn is passed over while a later one
    /// is free; when none is, the window waits for the first turn, and the
    /// wait is not counted in its budget.
    async fn transcribe(&self, pcm: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        if Service::from_grant(pcm.task, pcm.model) != Some(self.service.grant()) {
            return Err(Failure::Denied);
        }
        let mut segment = Instant::now()
            + if self.service == Service::QwenAuto {
                QWEN_AUTO_TIMEOUT
            } else {
                WINDOW_TIMEOUT
            };
        let window = AuthorizedWindow::for_service(
            self.service,
            pcm.max_cost,
            pcm.pcm,
            pcm.lifetime.clone(),
        )
        .map_err(|_| Failure::Denied)?;
        let mut eligible = false;
        let mut order = 0..self.suppliers.len();
        // The supplier that lost the window waits behind the rest.
        let mut again = None;
        let mut resend = true;
        let mut reasks = 0;
        // Set until the first actual send of a re-ask, including across setup failures.
        let mut empty_from: Option<(usize, watch::Receiver<()>)> = None;
        // The turn at the supplier asked last, and the suppliers passed over
        // because another window held their turn.
        let mut turn: Option<Turn> = None;
        let mut busy = Vec::new();
        loop {
            let index = match order.next().or_else(|| again.take()) {
                Some(index) => index,
                None if busy.is_empty() => break,
                None => {
                    // No turn is held while waiting for another.
                    drop(turn.take());
                    match self.wait(&pcm.lifetime, &busy).await {
                        Ok((index, given, waited)) => {
                            segment += waited;
                            busy.retain(|&i| i != index);
                            turn = Some(given);
                            index
                        }
                        Err(None) => break,
                        Err(Some(failure)) => return Err(failure),
                    }
                }
            };
            let supplier = &self.suppliers[index];
            let source = empty_from.as_ref().map(|(previous, _)| *previous);
            let previous_pair_active = || {
                source.is_none_or(|previous| {
                    previous == index || (self.eligible)(&self.suppliers[previous])
                })
            };
            let reask = if let Some((previous, advert)) = &empty_from {
                if !matches!(pcm.lifetime.has_changed(), Ok(false))
                    || !(self.eligible)(&self.suppliers[*previous])
                {
                    return Err(Failure::Denied);
                }
                if Instant::now() >= segment - REASK_FLOOR {
                    return Ok(Segment::NoSpeech);
                }
                Some(Reask {
                    answering_advert: (*previous == index).then_some(advert),
                    previous_pair_active: &previous_pair_active,
                    sent: false.into(),
                })
            } else {
                None
            };
            if source != Some(index) && !(self.eligible)(supplier) {
                continue;
            }
            eligible = true;
            let dispatcher = self.dispatcher(supplier).map_err(|_| Failure::Invalid)?;
            if turn.as_ref().is_none_or(|turn| turn.mac != supplier.id) {
                drop(turn.take());
                turn = self
                    .pool
                    .turns
                    .take(&supplier.id, self.service, self.limits);
                if turn.is_none() {
                    // Waited for later, unless the Mac's own checks skip it now.
                    if dispatcher.available(self.service, false) {
                        busy.push(index);
                    }
                    continue;
                }
            }
            let active = || (self.eligible)(supplier);
            let setup_end = if reask.is_some() {
                segment - REASK_FLOOR
            } else {
                segment
            };
            let budget = Budget {
                segment,
                // Reserve time for a later candidate if setup stalls.
                setup: if order.is_empty() && again.is_none() {
                    setup_end
                } else {
                    setup_end.min(Instant::now() + SETUP)
                },
                // A stalled supplier must leave time for the resend.
                in_flight: resend.then_some(IN_FLIGHT),
            };
            let result = dispatcher
                .attempt(&window, budget, self.limits, &active, reask.as_ref())
                .await;
            if reask.is_some_and(|ask| ask.sent.into_inner()) {
                reasks += 1;
                empty_from = None;
            }
            match result {
                Err(AttemptError::TryNext) => continue,
                Err(AttemptError::Lost) if resend => {
                    tracing::warn!("audio request lost in flight: resending");
                    resend = false;
                    again = Some(index);
                }
                Err(AttemptError::Lost) => {
                    tracing::warn!("audio request lost in flight: not resent");
                    return Err(Failure::Unavailable);
                }
                Err(AttemptError::Denied) => return Err(Failure::Denied),
                // A Whisper grant's window, Whisper or automatic Qwen, preserves an
                // earlier empty answer on setup failure. An explicit request must
                // surface a rejected session policy.
                Err(AttemptError::Stop(_))
                    if empty_from.is_some() && self.service.grant() == Service::Whisper =>
                {
                    tracing::warn!("audio empty window: re-ask session failed before send");
                    return Ok(Segment::NoSpeech);
                }
                Err(AttemptError::Stop(PeerFailure::Invalid)) => return Err(Failure::Invalid),
                Ok(Answer::Empty(advert)) => {
                    if reasks == self.pool.empty_reasks {
                        return Ok(Segment::NoSpeech);
                    }
                    // Let the caller cancel between sessions. Revoking the pair that
                    // just answered must abort even when another supplier is available.
                    empty_from = Some((index, advert));
                    order = index..self.suppliers.len();
                    again = None;
                    busy.clear();
                    tokio::task::yield_now().await;
                }
                Err(AttemptError::Stop(_)) => return Err(Failure::Unavailable),
                Ok(Answer::Speech(result)) => {
                    if reasks > 0 {
                        tracing::warn!("audio empty window: recovered text");
                    }
                    return Ok(Segment::Speech {
                        text: result.text,
                        language: result.language,
                    });
                }
            }
        }
        if empty_from.is_some() {
            // No supplier could take another ask. Keep the authenticated empty result.
            return Ok(Segment::NoSpeech);
        }
        Err(if eligible {
            Failure::Unavailable
        } else {
            Failure::Denied
        })
    }
}

/// A Whisper requester's peer when the PIN lists Qwen suppliers. A note's
/// windows are asked at Qwen and at the requester's Whisper route at once
/// until Whisper names the note's language. A language Qwen knows lets each
/// later window ask the shared automatic Qwen route first and the Whisper
/// route whenever Qwen gives no usable answer; any other sends the rest of
/// the note to Whisper alone. One result per window: a Qwen step that ends
/// without one has closed its session before Whisper.
pub(crate) struct QwenFirst {
    /// `Service::QwenAuto`, the shared list in file order.
    pub qwen: Route,
    pub whisper: Arc<Route>,
    /// Closed by SIGUSR2: from then on no window goes to Qwen.
    pub switch: watch::Receiver<()>,
}

/// Text in one of the codes Qwen may name, within the window's size.
fn usable(segment: &Segment) -> bool {
    matches!(segment, Segment::Speech { text, language }
        if qwen_auto_language(language) && text.len() <= 16_768)
}

impl QwenFirst {
    /// An unjudged window: both routes at once. Whisper's answer with text
    /// judges the note; until then Qwen's usable answer stands.
    async fn judge(
        &self,
        pcm: AdmittedPcm<'_>,
        verdict: &mut Verdict,
    ) -> Result<(Segment, Option<Engine>), Failure> {
        let lifetime = pcm.lifetime.clone();
        // Each ask waits for its own Mac's turn and holds no other.
        // The caller or the note is gone: both asks end, nothing more is sent.
        let gone = |result: &Result<Segment, Failure>| {
            matches!(result, Err(Failure::Denied)) && !matches!(lifetime.has_changed(), Ok(false))
        };
        let mut qwen = self.qwen.transcribe(AdmittedPcm {
            lifetime: pcm.lifetime.clone(),
            ..pcm
        });
        let mut whisper = self.whisper.transcribe(pcm);
        let mut early = None;
        let whisper = loop {
            tokio::select! {
                biased;
                result = &mut whisper => break result,
                result = &mut qwen, if early.is_none() => {
                    if gone(&result) {
                        return Err(Failure::Denied);
                    }
                    early = Some(result);
                }
            }
        };
        if gone(&whisper) {
            return Err(Failure::Denied);
        }
        if let Ok(Segment::Speech { language, .. }) = &whisper {
            if !qwen_knows_whisper_language(language) {
                // Its session closes now; a late Qwen answer is never used.
                drop(qwen);
                *verdict = Verdict::WhisperOnly;
                tracing::info!("audio language judge: whisper only");
                return Ok((whisper?, Some(Engine::Whisper)));
            }
        }
        let qwen = match early {
            Some(result) => result,
            None => qwen.await,
        };
        if gone(&qwen) {
            return Err(Failure::Denied);
        }
        let silent = matches!(qwen, Ok(Segment::NoSpeech));
        let qwen = qwen.ok().filter(usable);
        match whisper {
            Ok(segment @ Segment::Speech { .. }) => {
                *verdict = Verdict::QwenAllowed;
                if let Some(answer) = qwen {
                    return Ok((answer, Some(Engine::Qwen)));
                }
                // Whisper's answer is in hand: Whisper is not asked again.
                if !silent {
                    tracing::warn!("audio qwen window: whisper fallback");
                }
                Ok((segment, Some(Engine::Whisper)))
            }
            // Whisper heard nothing: still unjudged, and the window is
            // Qwen's or skipped.
            Ok(Segment::NoSpeech) => Ok(match qwen {
                Some(answer) => (answer, Some(Engine::Qwen)),
                None => (Segment::NoSpeech, Some(Engine::Whisper)),
            }),
            Err(failure) => {
                tracing::warn!("audio language judge: unavailable");
                match qwen {
                    Some(answer) => Ok((answer, Some(Engine::Qwen))),
                    None if silent => Ok((Segment::NoSpeech, Some(Engine::Qwen))),
                    // As a Whisper failure fails a window, asked once.
                    None => Err(failure),
                }
            }
        }
    }
}

#[async_trait]
impl AudioPeer for QwenFirst {
    async fn transcribe(&self, pcm: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        self.answer(pcm).await.map(|(segment, _)| segment)
    }

    /// A window outside a note's judging: a `qwen allowed` note's rule.
    async fn answer(&self, pcm: AdmittedPcm<'_>) -> Result<(Segment, Option<Engine>), Failure> {
        let mut allowed = Verdict::QwenAllowed;
        self.judged(pcm, &mut allowed).await
    }

    async fn judged(
        &self,
        pcm: AdmittedPcm<'_>,
        verdict: &mut Verdict,
    ) -> Result<(Segment, Option<Engine>), Failure> {
        // After SIGUSR2 nothing is judged and nothing goes to Qwen.
        let on = matches!(self.switch.has_changed(), Ok(false));
        if on && *verdict == Verdict::Unjudged {
            return self.judge(pcm, verdict).await;
        }
        if on && *verdict == Verdict::QwenAllowed {
            let qwen = AdmittedPcm {
                lifetime: pcm.lifetime.clone(),
                ..pcm
            };
            match self.qwen.transcribe(qwen).await {
                Ok(segment) if usable(&segment) => return Ok((segment, Some(Engine::Qwen))),
                Ok(Segment::NoSpeech) => return Ok((Segment::NoSpeech, Some(Engine::Qwen))),
                // The caller or the note is gone: nothing more is sent.
                Err(Failure::Denied) if !matches!(pcm.lifetime.has_changed(), Ok(false)) => {
                    return Err(Failure::Denied)
                }
                _ => tracing::warn!("audio qwen window: whisper fallback"),
            }
        }
        let segment = self.whisper.transcribe(pcm).await?;
        Ok((segment, Some(Engine::Whisper)))
    }
}

/// Startup check of every route's trust material: a non-empty ID, and a
/// contributory key that is neither this gateway's own nor, under another
/// encoding, a different supplier's. One ID has one key.
pub(crate) fn validate<'a>(
    identity: &StaticSecret,
    suppliers: impl IntoIterator<Item = &'a Supplier>,
) -> anyhow::Result<()> {
    let local = identity.diffie_hellman(&PublicKey::from(identity));
    let mut known = HashMap::<&str, SharedSecret>::new();
    for supplier in suppliers {
        let shared = identity.diffie_hellman(&supplier.key);
        let same = |other: &SharedSecret| bool::from(shared.as_bytes().ct_eq(other.as_bytes()));
        if let Some(seen) = known.get(supplier.id.as_str()) {
            anyhow::ensure!(same(seen), "invalid supplier pin");
            continue;
        }
        anyhow::ensure!(
            !supplier.id.is_empty()
                && shared.was_contributory()
                && !same(&local)
                && !known.values().any(same),
            "invalid supplier pin"
        );
        known.insert(&supplier.id, shared);
    }
    Ok(())
}
