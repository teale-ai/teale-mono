//! Audio admission on the existing inference POST. The gateway installs no
//! grant or peer by default. HTTP inputs cannot construct either extension.
use std::{
    collections::{btree_map::Entry, BTreeMap},
    sync::Arc,
    time::Duration,
};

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
    props::{GeneralCategory as G, Script},
    CodePointMapData,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use teale_protocol::audio::{valid_language_code, Service};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::{self, Instant},
};

#[path = "audio_media.rs"]
mod media;

const INFERENCE: &str = "/v1/chat/completions";
#[cfg(test)]
use teale_protocol::audio::{AUTO_MODEL as MODEL, TASK};
const MAX_BODY: usize = 64 << 20;
const MAX_TEXT: usize = 1 << 20;
const MAX_NOTE_TIME: Duration = Duration::from_secs(1740);
/// A member's note up to this size that finds no free slot reads its upload
/// and waits its turn, at most `MAX_WAIT` from its arrival.
const LINE_BODY: usize = 4 << 20;
/// At most this many notes wait for one counter, and this many of one grant.
const MAX_WAITING: usize = 8;
const MAX_WAITING_PER_GRANT: usize = 2;
const MAX_WAIT: Duration = Duration::from_secs(30);
/// At most this many notes over `LINE_BODY` are in progress for one counter:
/// each holds its whole upload, up to `MAX_BODY`.
const LARGE_NOTES: usize = 2;

#[derive(Clone)]
pub(crate) struct AudioGrants(pub Arc<[Arc<AudioGrant>]>);

pub(crate) enum Access {
    Pilot(Instant),
    Member(Arc<dyn Fn() -> bool + Send + Sync>),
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
    pub pilot_slot: Option<Arc<Semaphore>>,
    pub peer: Arc<dyn AudioPeer>,
}

// Decoder cleanup retains these permits until the subprocess is reaped.
struct NoteSlots {
    _aggregate: OwnedSemaphorePermit,
    _pilot: Option<OwnedSemaphorePermit>,
    _large: Option<Large>,
}

/// Notes waiting for a slot, counted for each counter and for each grant by
/// the address of its `Arc`. A waiting note holds its grant, and through it
/// the counter, so an address cannot be reused while it is counted; a count
/// that returns to 0 is removed.
static LINE: std::sync::Mutex<BTreeMap<usize, usize>> = std::sync::Mutex::new(BTreeMap::new());

/// A note's place in the line, given back when it is dropped.
struct Place {
    grant: Arc<AudioGrant>,
    until: Instant,
}

impl Place {
    /// A place for a member's note that found no free slot, or today's 503.
    fn take(grant: &Arc<AudioGrant>, length: usize) -> Result<Self, Failure> {
        if !matches!(grant.access, Access::Member(_)) {
            return Err(Failure::Unavailable);
        }
        let [counter, own] = keys(grant);
        let mut line = LINE.lock().unwrap_or_else(|e| e.into_inner());
        let waiting = |key| line.get(&key).copied().unwrap_or(0);
        if length > LINE_BODY
            || waiting(counter) >= MAX_WAITING
            || waiting(own) >= MAX_WAITING_PER_GRANT
        {
            drop(line);
            tracing::warn!("audio note: line full");
            return Err(Failure::Unavailable);
        }
        for key in [counter, own] {
            *line.entry(key).or_default() += 1;
        }
        Ok(Self {
            grant: grant.clone(),
            until: Instant::now() + MAX_WAIT,
        })
    }
}

/// A grant's two keys in the line: its counter's, and its own.
fn keys(grant: &Arc<AudioGrant>) -> [usize; 2] {
    [
        Arc::as_ptr(&grant.slot) as usize,
        Arc::as_ptr(grant) as usize,
    ]
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut line = LINE.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys(&self.grant) {
            if let Entry::Occupied(mut count) = line.entry(key) {
                *count.get_mut() -= 1;
                if *count.get() == 0 {
                    count.remove();
                }
            }
        }
    }
}

/// Notes over `LINE_BODY` in progress, counted for each counter by the
/// address of its `Arc`, which each count holds; a count that returns to 0 is
/// removed.
static LARGE: std::sync::Mutex<BTreeMap<usize, usize>> = std::sync::Mutex::new(BTreeMap::new());

/// A large note's count, given back with its slot.
struct Large(Arc<Semaphore>);

impl Large {
    /// The count of a note over `LINE_BODY`, `None` for a smaller note, or,
    /// with `LARGE_NOTES` in progress, the 503 of a large note with no slot.
    fn take(grant: &AudioGrant, length: usize) -> Result<Option<Self>, Failure> {
        if length <= LINE_BODY {
            return Ok(None);
        }
        let mut large = LARGE.lock().unwrap_or_else(|e| e.into_inner());
        let count = large.entry(Arc::as_ptr(&grant.slot) as usize).or_default();
        if *count >= LARGE_NOTES {
            drop(large);
            tracing::warn!("audio note: line full");
            return Err(Failure::Unavailable);
        }
        *count += 1;
        Ok(Some(Self(grant.slot.clone())))
    }
}

impl Drop for Large {
    fn drop(&mut self) {
        let mut large = LARGE.lock().unwrap_or_else(|e| e.into_inner());
        if let Entry::Occupied(mut count) = large.entry(Arc::as_ptr(&self.0) as usize) {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
    }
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

/// The engine that answered a window of a note that asks Qwen first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Engine {
    Qwen,
    Whisper,
}

/// Whisper's verdict on one HTTP note's language, for a peer that asks Qwen
/// first. It belongs to that note alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Verdict {
    #[default]
    Unjudged,
    QwenAllowed,
    WhisperOnly,
}

#[async_trait]
pub(crate) trait AudioPeer: Send + Sync {
    async fn transcribe(&self, window: AdmittedPcm<'_>) -> Result<Segment, Failure>;

    /// A note's window. `None`: a peer of one engine, whose note is joined
    /// and logged as before the shared Qwen list.
    async fn answer(&self, window: AdmittedPcm<'_>) -> Result<(Segment, Option<Engine>), Failure> {
        Ok((self.transcribe(window).await?, None))
    }

    /// A note's window under the note's `verdict`, which a peer that asks
    /// Qwen first may set. Every other peer answers as `answer`.
    async fn judged(
        &self,
        window: AdmittedPcm<'_>,
        _verdict: &mut Verdict,
    ) -> Result<(Segment, Option<Engine>), Failure> {
        self.answer(window).await
    }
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
            || Service::from_grant(&self.task, &self.model).is_none()
            || !matches!(self.lifetime.has_changed(), Ok(false))
        {
            return Err(Failure::Denied);
        }
        if self.max_cost != 0 {
            return Err(Failure::Cost);
        }
        match &self.access {
            Access::Pilot(expires) if *expires > Instant::now() => Ok(()),
            Access::Member(active) if active() => Ok(()),
            _ => Err(Failure::Denied),
        }
    }

    async fn until_denied(&self) {
        match &self.access {
            Access::Pilot(expires) => time::sleep_until(*expires).await,
            Access::Member(active) => loop {
                time::sleep(Duration::from_secs(1)).await;
                if !active() {
                    return;
                }
            },
        }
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
        || headers.contains_key("teale-language")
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
        || one(headers, "teale-task") != Some(grant.task.as_str())
        || one(headers, "teale-model") != Some(grant.model.as_str())
    {
        return Err(Failure::Denied);
    }
    let service = Service::from_grant(&grant.task, &grant.model).ok_or(Failure::Denied)?;
    match service {
        Service::Whisper if headers.contains_key("teale-language") => return Err(Failure::Denied),
        Service::QwenMandarin if one(headers, "teale-language") != Some(service.language()) => {
            return Err(Failure::Denied)
        }
        _ => (),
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
    let pilot = grant
        .pilot_slot
        .as_ref()
        .map(|s| s.clone().try_acquire_owned())
        .transpose()
        .map_err(|_| Failure::Unavailable)?;
    // Counted before the slot, so that a refused large note never holds one.
    let large = Large::take(grant, permit.length)?;
    // A note that finds no free slot may take a place in the line instead.
    let aggregate = match grant.slot.clone().try_acquire_owned() {
        Ok(aggregate) => Ok(aggregate),
        Err(_) => Err(Place::take(grant, permit.length)?),
    };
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
        let body = req.into_body();
        let (ogg, aggregate) = match aggregate {
            Ok(aggregate) => (upload(body, permit.length).await?, aggregate),
            Err(place) => {
                let queued = async {
                    let ogg = upload(body, permit.length).await?;
                    // Tokio's semaphore is first come, first served, and a
                    // permit given back goes to the head of its queue before
                    // a newcomer's `try_acquire_owned` can take it.
                    let aggregate = grant.slot.clone().acquire_owned().await;
                    Ok((ogg, aggregate.map_err(|_| Failure::Unavailable)?))
                };
                let queued = time::timeout_at(place.until, queued).await;
                let taken = queued.map_err(|_| {
                    tracing::warn!("audio note: wait ended");
                    Failure::Unavailable
                })??;
                drop(place);
                tracing::info!("audio note: waited");
                taken
            }
        };
        let slot = Arc::new(NoteSlots {
            _aggregate: aggregate,
            _pilot: pilot,
            _large: large,
        });
        grant.check()?;
        media::check_ogg(&ogg)
            .await
            .inspect_err(|_| tracing::warn!("audio rejected: container"))?;
        let mut note = Note::default();
        media::decode(&ogg, grant, &lifetime, &slot, &mut note).await?;
        grant.check()?;
        let engines = note.language.is_some().then_some(note.engines);
        let response = Json(json!({
            "status": if note.language.is_some() { "ok" } else { "no_speech" },
            "text": note.text, "language": note.language, "cost": 0
        }))
        .into_response();
        grant.check()?;
        match engines {
            Some([true, false]) => tracing::info!("audio note: qwen"),
            Some([false, true]) => tracing::info!("audio note: whisper"),
            Some([true, true]) => tracing::info!("audio note: mixed"),
            _ => (),
        }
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

/// The whole upload, exactly `length` bytes.
async fn upload(mut body: axum::body::Body, length: usize) -> Result<Vec<u8>, Failure> {
    let mut ogg = Vec::new();
    ogg.try_reserve_exact(length)
        .map_err(|_| Failure::Unavailable)?;
    let mut frames = 0usize;
    while let Some(frame) = poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await {
        let chunk = frame
            .map_err(|_| Failure::Invalid)?
            .into_data()
            .map_err(|_| Failure::Invalid)?;
        if chunk.len() > length - ogg.len() {
            return Err(Failure::Invalid);
        }
        ogg.extend_from_slice(&chunk);
        frames += 1;
        if frames.is_multiple_of(32) {
            tokio::task::yield_now().await;
        }
    }
    if ogg.len() != length {
        return Err(Failure::Invalid);
    }
    Ok(ogg)
}

// The first speech window's language is the note's. A window with no speech,
// from the screen or the model, is skipped wherever it falls.
#[derive(Default)]
struct Note {
    text: String,
    language: Option<String>,
    /// Whether Qwen, then Whisper, gave a speech window of a note that asks
    /// Qwen first.
    engines: [bool; 2],
    verdict: Verdict,
}

/// A character of a script written without spaces, or CJK punctuation or a
/// full-width form: two windows meeting at one are joined directly.
fn unspaced(ch: char) -> bool {
    matches!(
        CodePointMapData::<Script>::new().get(ch),
        Script::Han
            | Script::Hiragana
            | Script::Katakana
            | Script::Thai
            | Script::Lao
            | Script::Khmer
            | Script::Myanmar
    ) || matches!(ch, '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}')
}

// Static words only: no text, ids, sizes or names.
fn transcript_rejected() -> Failure {
    tracing::warn!("audio rejected: transcript");
    Failure::Unavailable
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
            tracing::warn!("audio rejected: window");
            return Err(Failure::Invalid);
        }
        if !media::speech(pcm) {
            return Ok(());
        }
        let (segment, engine) = grant
            .peer
            .judged(
                AdmittedPcm {
                    task: &grant.task,
                    model: &grant.model,
                    max_cost: grant.max_cost,
                    pcm,
                    lifetime: lifetime.clone(),
                },
                &mut self.verdict,
            )
            .await?;
        grant.check()?;
        let Segment::Speech { text, language } = segment else {
            return Ok(());
        };
        if !valid_language_code(&language)
            || (grant.task == teale_protocol::audio::QWEN_TASK && language != "zh")
            || text.len() > 16_768
        {
            return Err(transcript_rejected());
        }
        let categories = CodePointMapData::<G>::new();
        let mut cleaned = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        let mut prev_alphanumeric = false;
        let mut removed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => cleaned.push(' '),
                '\u{200c}' | '\u{200d}'
                    if prev_alphanumeric
                        && chars.peek().is_some_and(|next| next.is_alphanumeric()) =>
                {
                    cleaned.push(ch);
                }
                _ if matches!(categories.get(ch), G::Control | G::Format) => removed = true,
                _ => cleaned.push(ch),
            }
            // The CLI tests the immediate input neighbors, even if one is dropped.
            prev_alphanumeric = ch.is_alphanumeric();
        }
        if removed {
            tracing::warn!("audio transcript: invisible characters removed");
        }
        let text = cleaned.trim();
        if text.is_empty() {
            return Ok(());
        }
        // Mandarin is written without spaces: a note pinned to zh joins its windows directly.
        // A note that asks Qwen first joins them directly where either side is such a script.
        let separator = match Service::from_grant(&grant.task, &grant.model) {
            _ if self.text.is_empty() => "",
            Some(service) if service.language() == "zh" => "",
            _ if engine.is_some()
                && (self.text.chars().next_back().is_some_and(unspaced)
                    || text.chars().next().is_some_and(unspaced)) =>
            {
                ""
            }
            _ => " ",
        };
        if self.text.len() + separator.len() + text.len() > MAX_TEXT {
            return Err(transcript_rejected());
        }
        self.text.push_str(separator);
        self.text.push_str(text);
        self.language.get_or_insert(language);
        match engine {
            Some(Engine::Qwen) => self.engines[0] = true,
            Some(Engine::Whisper) => self.engines[1] = true,
            None => (),
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use tests::{
    post_long_note, post_qwen_note, post_short_note, submit_windows, waiting, QWEN_TEST_TOKEN,
    TEST_TOKEN,
};
#[cfg(test)]
#[path = "audio_http_tests.rs"]
mod tests;
