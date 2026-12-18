//! Audio admission on the existing inference POST. The gateway installs no
//! grant or peer by default. HTTP inputs cannot construct either extension.
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::body::HttpBody;
use axum::{
    extract::Request,
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::future::poll_fn;
use icu_properties::{
    props::{GeneralCategory as G, GeneralCategoryGroup as Group},
    CodePointMapData,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{watch, Semaphore},
    time::{self, Instant},
};

#[path = "audio_media.rs"]
mod media;

const INFERENCE: &str = "/v1/chat/completions";
const TASK: &str = "audio.transcribe.v1";
const MODEL: &str = "teale/audio-auto";
const MAX_BODY: usize = 64 << 20;
const MAX_TEXT: usize = 1 << 20;
const MAX_NOTE_TIME: Duration = Duration::from_secs(1740);

#[derive(Clone)]
pub(crate) struct AudioGrants(pub Arc<[Arc<AudioGrant>]>);

pub(crate) enum Access {
    Pilot(Instant),
    Member(Arc<dyn Fn(usize) -> bool + Send + Sync>),
}

pub(crate) struct AudioGrant {
    pub verifier: [u8; 32],
    pub scope: String,
    pub task: String,
    pub model: String,
    pub max_cost: u64,
    pub access: Access,
    pub lifetime: watch::Receiver<()>,
    pub slot: Arc<Semaphore>,
    pub peers: Arc<[Arc<dyn AudioPeer>]>,
}

#[derive(Clone)]
struct Permit {
    grant: Arc<AudioGrant>,
    length: usize,
}

/// Optional trusted transport notification for disconnect after upload EOF.
#[derive(Clone)]
pub(crate) struct CallerGone(pub watch::Receiver<()>);

pub(crate) struct AdmittedPcm<'a> {
    pub task: &'a str,
    pub model: &'a str,
    pub max_cost: u64,
    pub pcm: &'a [u8],
    pub lifetime: watch::Receiver<()>,
}

pub(crate) enum Segment {
    Speech { text: String, language: String },
    NoSpeech,
}

#[async_trait]
pub(crate) trait AudioPeer: Send + Sync {
    async fn transcribe(&self, window: AdmittedPcm<'_>) -> Result<Segment, Failure>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Denied,
    Cost,
    Invalid,
    Large,
    Unavailable,
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Denied => (StatusCode::FORBIDDEN, "denied"),
            Self::Cost => (StatusCode::PAYMENT_REQUIRED, "cost_declined"),
            Self::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_audio"),
            Self::Large => (StatusCode::PAYLOAD_TOO_LARGE, "input_too_large"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        };
        (status, Json(json!({"error": code}))).into_response()
    }
}

fn one<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

impl AudioGrants {
    fn lookup(&self, token: &str) -> Option<&Arc<AudioGrant>> {
        if token.is_empty() || token.len() > 512 {
            return None;
        }
        let digest = Sha256::digest(token.as_bytes());
        self.0
            .iter()
            .find(|grant| bool::from(grant.verifier.ct_eq(&digest[..])))
    }
}

impl AudioGrant {
    fn check(&self) -> Result<(), Failure> {
        if self.scope != "audio-transcription"
            || self.task != TASK
            || self.model != MODEL
            || !matches!(self.lifetime.has_changed(), Ok(false))
        {
            return Err(Failure::Denied);
        }
        if self.max_cost != 0 {
            return Err(Failure::Cost);
        }
        match &self.access {
            Access::Pilot(expires) if *expires > Instant::now() => Ok(()),
            Access::Member(active) if (0..self.peers.len()).any(|i| active(i)) => Ok(()),
            _ => Err(Failure::Denied),
        }
    }

    async fn until_denied(&self) {
        match &self.access {
            Access::Pilot(expires) => time::sleep_until(*expires).await,
            Access::Member(active) => loop {
                time::sleep(Duration::from_secs(1)).await;
                if !(0..self.peers.len()).any(|i| active(i)) {
                    return;
                }
            },
        }
    }

    // A new dispatch owns its own relay session. Retry only the unfinished
    // window, sequentially, under the original note deadline and cancellation.
    async fn dispatch(
        &self,
        preferred: &mut usize,
        pcm: &[u8],
        lifetime: &watch::Receiver<()>,
    ) -> Result<Segment, Failure> {
        for offset in 0..self.peers.len() {
            let i = (*preferred + offset) % self.peers.len();
            self.check()?;
            let authorized = || match &self.access {
                Access::Pilot(expires) => *expires > Instant::now(),
                Access::Member(active) => active(i),
            };
            if !authorized() {
                continue;
            }
            let work = self.peers[i].transcribe(AdmittedPcm {
                task: &self.task,
                model: &self.model,
                max_cost: self.max_cost,
                pcm,
                lifetime: lifetime.clone(),
            });
            // A different active supplier must never mask revocation of
            // this pair while audio is in flight.
            let revoked = async {
                loop {
                    time::sleep(Duration::from_secs(1)).await;
                    if !authorized() {
                        return;
                    }
                }
            };
            let result = tokio::select! {
                biased;
                _ = revoked => return Err(Failure::Denied),
                result = work => result,
            };
            if !authorized() {
                return Err(Failure::Denied);
            }
            if !matches!(result, Err(Failure::Unavailable)) {
                *preferred = i;
                return result;
            }
        }
        Err(Failure::Unavailable)
    }
}

pub(crate) fn admit(req: &mut Request) -> Result<bool, Failure> {
    let headers = req.headers();
    let configured = req.extensions().get::<AudioGrants>();
    // Recognize the identity even in ambiguous headers or the legacy
    // x-api-key spelling. Only one canonical Bearer is accepted below.
    let recognized = configured.and_then(|grants| {
        headers
            .get_all("authorization")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|v| v.strip_prefix("Bearer "))
            .chain(
                headers
                    .get_all("x-api-key")
                    .iter()
                    .filter_map(|value| value.to_str().ok()),
            )
            .find_map(|token| grants.lookup(token.trim()))
    });
    let audio = headers.contains_key("teale-task")
        || headers.contains_key("teale-model")
        || headers
            .get_all("content-type")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("audio/")));
    if !audio && recognized.is_none() {
        return Ok(false);
    }
    let grant = recognized.ok_or(Failure::Denied)?;
    let token = one(headers, "authorization").and_then(|v| v.strip_prefix("Bearer "));
    if !token.is_some_and(|value| {
        bool::from(grant.verifier.ct_eq(&Sha256::digest(value.as_bytes())[..]))
    }) || headers.contains_key("x-api-key")
        || req.method() != Method::POST
        || req.uri().path_and_query().map(|p| p.as_str()) != Some(INFERENCE)
        || one(headers, "teale-task") != Some(TASK)
        || one(headers, "teale-model") != Some(MODEL)
    {
        return Err(Failure::Denied);
    }
    grant.check()?;
    if one(headers, "teale-max-cost") != Some("0") {
        return Err(Failure::Cost);
    }
    if one(headers, "content-type") != Some("audio/ogg")
        || headers.contains_key("transfer-encoding")
        || headers.contains_key("content-encoding")
        || headers.contains_key("trailer")
    {
        return Err(Failure::Invalid);
    }
    let value = one(headers, "content-length").ok_or(Failure::Invalid)?;
    if value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Failure::Invalid);
    }
    let length: usize = value.parse().map_err(|_| Failure::Large)?;
    if length > MAX_BODY {
        return Err(Failure::Large);
    }
    let permit = Permit {
        grant: Arc::clone(grant),
        length,
    };
    req.extensions_mut().insert(permit);
    Ok(true)
}

pub async fn inference(mut req: Request, next: Next) -> Response {
    let Some(permit) = req.extensions_mut().remove::<Permit>() else {
        return next.run(req).await;
    };
    match handle(req, permit).await {
        Ok(reply) => reply,
        Err(error) => error.into_response(),
    }
}

async fn handle(mut req: Request, permit: Permit) -> Result<Response, Failure> {
    let grant = &permit.grant;
    grant.check()?;
    let slot = Arc::new(
        grant
            .slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| Failure::Unavailable)?,
    );
    let mut revoked = grant.lifetime.clone();
    let caller = req.extensions_mut().remove::<CallerGone>();
    let disconnected = async move {
        if let Some(CallerGone(mut signal)) = caller {
            let _ = signal.changed().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    // Dropping this sender invalidates this note's original receiver on every
    // exit, including caller cancellation and a dropped HTTP handler future.
    let (_note_sender, lifetime) = watch::channel(());
    let deadline = Instant::now() + MAX_NOTE_TIME;
    let work = async {
        let mut body = req.into_body();
        let mut ogg = Vec::new();
        ogg.try_reserve_exact(permit.length)
            .map_err(|_| Failure::Unavailable)?;
        let mut frames = 0usize;
        while let Some(frame) = poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await {
            let chunk = frame
                .map_err(|_| Failure::Invalid)?
                .into_data()
                .map_err(|_| Failure::Invalid)?;
            if chunk.len() > permit.length - ogg.len() {
                return Err(Failure::Invalid);
            }
            ogg.extend_from_slice(&chunk);
            frames += 1;
            if frames.is_multiple_of(32) {
                tokio::task::yield_now().await;
            }
        }
        if ogg.len() != permit.length {
            return Err(Failure::Invalid);
        }
        grant.check()?;
        media::check_ogg(&ogg)
            .await
            .inspect_err(|_| tracing::warn!("audio rejected: container"))?;
        let mut note = Note::default();
        media::decode(&ogg, grant, &lifetime, &slot, &mut note).await?;
        grant.check()?;
        let response = Json(json!({
            "status": if note.language.is_some() { "ok" } else { "no_speech" },
            "text": note.text, "language": note.language, "cost": 0
        }))
        .into_response();
        grant.check()?;
        Ok(response)
    };
    tokio::select! {
        biased;
        _ = revoked.changed() => Err(Failure::Denied),
        _ = disconnected => Err(Failure::Unavailable),
        _ = grant.until_denied() => Err(Failure::Denied),
        _ = time::sleep_until(deadline) => Err(Failure::Unavailable),
        result = work => result,
    }
}

#[derive(Default)]
struct Note {
    preferred: usize,
    text: String,
    language: Option<String>,
    peer_no_speech: bool,
}

impl Note {
    async fn submit(
        &mut self,
        pcm: &[u8],
        grant: &AudioGrant,
        lifetime: &watch::Receiver<()>,
    ) -> Result<(), Failure> {
        grant.check()?;
        if pcm.is_empty() || pcm.len() > 960_000 || !pcm.len().is_multiple_of(2) {
            return Err(Failure::Invalid);
        }
        if !media::speech(pcm).inspect_err(|_| tracing::warn!("audio rejected: speech screen"))? {
            return Ok(());
        }
        let segment = grant.dispatch(&mut self.preferred, pcm, lifetime).await?;
        grant.check()?;
        let Segment::Speech { text, language } = segment else {
            if self.language.is_some() {
                return Err(Failure::Unavailable);
            }
            self.peer_no_speech = true;
            return Ok(());
        };
        if self.peer_no_speech
            || !matches!(language.as_str(), "pt" | "en")
            || text.len() > 16_768
            || self
                .language
                .as_ref()
                .is_some_and(|first| first != &language)
        {
            return Err(Failure::Unavailable);
        }
        let text = text.replace(['\r', '\n', '\t'], " ");
        let categories = CodePointMapData::<G>::new();
        let word = Group::Letter.union(Group::Mark).union(Group::Number);
        let mut chars = text.chars().peekable();
        let mut prev_word = false;
        while let Some(ch) = chars.next() {
            let category = categories.get(ch);
            if matches!(ch, '\u{200c}' | '\u{200d}')
                && prev_word
                && chars
                    .peek()
                    .is_some_and(|&next| word.contains(categories.get(next)))
            {
                prev_word = false;
                continue;
            }
            if matches!(
                category,
                G::Control | G::Format | G::LineSeparator | G::ParagraphSeparator
            ) {
                return Err(Failure::Unavailable);
            }
            prev_word = word.contains(category);
        }
        let text = text.trim();
        if text.is_empty()
            || self.text.len() + usize::from(!self.text.is_empty()) + text.len() > MAX_TEXT
        {
            return Err(Failure::Unavailable);
        }
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(text);
        self.language = Some(language);
        Ok(())
    }
}

#[cfg(test)]
#[path = "audio_http_tests.rs"]
mod tests;
