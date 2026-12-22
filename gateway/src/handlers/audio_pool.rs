//! Ordered audio routes across trusted suppliers: failover, and one resend
//! of a window lost in flight. Nothing here knows where a route's suppliers
//! or eligibility come from; the PIN setting builds them today.
use crate::audio::{
    Answer, AttemptError, AudioDispatcher, AuthorizedWindow, Budget, Limits, Reask,
    QWEN_AUTO_TIMEOUT, WINDOW_TIMEOUT,
};
use crate::handlers::audio_http::{AdmittedPcm, AudioPeer, Engine, Failure, Segment};
use crate::{registry::Registry, relay_client::RelayHandle, scheduler::Scheduler};
use async_trait::async_trait;
use std::{collections::HashMap, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use teale_protocol::audio::{qwen_auto_language, Failure as PeerFailure, Service};
use tokio::{sync::watch, time::Instant};
use x25519_dalek::{PublicKey, SharedSecret, StaticSecret};

/// Relay open and handshake, while a later candidate waits.
const SETUP: Duration = Duration::from_secs(5);
/// The wait for a reply once the audio is sent, while a resend remains.
const IN_FLIGHT: Duration = Duration::from_secs(20);
/// Allow a one-second model reply and another second for relay overhead.
const REASK_FLOOR: Duration = Duration::from_secs(2);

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
}

#[async_trait]
impl AudioPeer for Route {
    /// One window, one 60-second budget (30 for an automatic Qwen window).
    /// Suppliers are tried in order; only
    /// an attempt that sent nothing, or a `busy` reply, moves on. An empty
    /// reply may start another ask at the supplier that answered. A request
    /// lost in flight is sent once more: to the next eligible supplier in
    /// order, else to the same one. One result per window, never two.
    async fn transcribe(&self, pcm: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        if Service::from_grant(pcm.task, pcm.model) != Some(self.service.grant()) {
            return Err(Failure::Denied);
        }
        let segment = Instant::now()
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
        while let Some(index) = order.next().or_else(|| again.take()) {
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

/// A Whisper requester's peer when the PIN lists Qwen suppliers. Each window
/// asks the shared automatic Qwen route first and the requester's Whisper
/// route whenever Qwen gives no usable answer. One result per window: a
/// Qwen step that ends without one has closed its session before Whisper.
pub(crate) struct QwenFirst {
    /// `Service::QwenAuto`, the shared list in file order.
    pub qwen: Route,
    pub whisper: Arc<Route>,
    /// Closed by SIGUSR2: from then on no window goes to Qwen.
    pub switch: watch::Receiver<()>,
}

#[async_trait]
impl AudioPeer for QwenFirst {
    async fn transcribe(&self, pcm: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        self.answer(pcm).await.map(|(segment, _)| segment)
    }

    async fn answer(&self, pcm: AdmittedPcm<'_>) -> Result<(Segment, Option<Engine>), Failure> {
        if matches!(self.switch.has_changed(), Ok(false)) {
            let qwen = AdmittedPcm {
                lifetime: pcm.lifetime.clone(),
                ..pcm
            };
            match self.qwen.transcribe(qwen).await {
                Ok(Segment::Speech { text, language })
                    if qwen_auto_language(&language) && text.len() <= 16_768 =>
                {
                    return Ok((Segment::Speech { text, language }, Some(Engine::Qwen)));
                }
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
