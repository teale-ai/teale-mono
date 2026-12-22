//! One unprefixed JSON object per encrypted relay message. Content-bearing
//! types deliberately do not implement Debug, and parse errors are opaque.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use uuid::{Uuid, Variant, Version};

pub const MODEL: &str = "whisper-large-v3-turbo";
pub const TASK: &str = "audio.transcribe.v1";
pub const MAX_PCM: usize = 960_000;
pub const MAX_REQUEST: usize = 1_281_024;
pub const MAX_REPLY: usize = 16_768;
pub const MAX_HELLO: usize = 1_024;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid audio frame")]
pub struct InvalidFrame;

/// A decoded hello that violates the advertised service policy ends a job.
#[derive(Debug)]
pub enum SupplierFrameError {
    Unreadable,
    HelloPolicy,
}

pub const QWEN_MODEL: &str = "qwen3-asr-1.7b-8bit";
pub const QWEN_TASK: &str = "audio.transcribe.v2";
pub const AUTO_MODEL: &str = "teale/audio-auto";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Whisper,
    QwenMandarin,
    /// A Whisper grant's window asked first at a Qwen Mac, the language left
    /// to the model. Never a grant of its own.
    QwenAuto,
}

/// The codes a Qwen Mac may name for an automatic window with text.
pub const QWEN_AUTO_LANGUAGES: [&str; 30] = [
    "ar", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fil", "fr", "hi", "hu", "id", "it",
    "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sv", "th", "tr", "vi", "yue", "zh",
];

impl Service {
    /// The grant services.
    pub const ALL: [Self; 2] = [Self::Whisper, Self::QwenMandarin];
    /// Every service a supplier advertises and a gateway asks for.
    pub const ASKED: [Self; 3] = [Self::Whisper, Self::QwenMandarin, Self::QwenAuto];

    pub fn from_grant(task: &str, model: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.task() == task && s.grant_model() == model)
    }

    pub fn task(self) -> &'static str {
        match self {
            Self::Whisper => TASK,
            Self::QwenMandarin | Self::QwenAuto => QWEN_TASK,
        }
    }

    pub fn grant_model(self) -> &'static str {
        match self {
            Self::Whisper | Self::QwenAuto => AUTO_MODEL,
            Self::QwenMandarin => QWEN_MODEL,
        }
    }

    /// The grant whose windows this service answers.
    pub fn grant(self) -> Self {
        match self {
            Self::QwenAuto => Self::Whisper,
            service => service,
        }
    }

    /// The Mac audio profile that serves it: one Qwen Mac serves both Qwen
    /// asks, which count as one service for every counter and cap.
    pub fn profile(self) -> Self {
        match self {
            Self::QwenAuto => Self::QwenMandarin,
            service => service,
        }
    }

    pub fn model(self) -> &'static str {
        match self {
            Self::Whisper => MODEL,
            Self::QwenMandarin | Self::QwenAuto => QWEN_MODEL,
        }
    }

    pub fn language(self) -> &'static str {
        match self {
            Self::Whisper | Self::QwenAuto => "auto",
            Self::QwenMandarin => "zh",
        }
    }

    /// The old Qwen app says `["zh"]`, the new one `["auto","zh"]`.
    fn hello_languages(self, languages: &[Language]) -> bool {
        match self {
            Self::Whisper => matches!(
                languages,
                [Language::Pt, Language::En] | [Language::En, Language::Pt]
            ),
            Self::QwenMandarin => {
                matches!(languages, [Language::Zh] | [Language::Auto, Language::Zh])
            }
            Self::QwenAuto => languages == [Language::Auto, Language::Zh],
        }
    }
}

/// True for a code an automatic Qwen window may carry with its text.
pub fn qwen_auto_language(code: &str) -> bool {
    QWEN_AUTO_LANGUAGES.contains(&code)
}

/// True for a language Qwen knows, as Whisper names it: the 30 codes of
/// `QWEN_AUTO_LANGUAGES` and `tl`, Whisper's code for Filipino (`fil` on
/// Qwen's wire). Nothing else.
pub fn qwen_knows_whisper_language(code: &str) -> bool {
    code == "tl" || qwen_auto_language(code)
}

/// Language label in a supplier hello.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Pt,
    En,
    Zh,
    Auto,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Unavailable,
    Invalid,
    Cancelled,
    NoSpeech,
}

#[derive(Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Frame {
    AudioHello {
        capability: String,
        model: String,
        languages: Vec<Language>,
        max_cost: u64,
    },
    AudioRequest {
        request_id: String,
        model: String,
        language: String,
        pcm: String,
    },
    AudioResult {
        request_id: String,
        text: String,
        language: String,
    },
    AudioError {
        request_id: String,
        code: ErrorCode,
    },
    AudioCancel {
        request_id: String,
    },
}

/// The receiver's `audioError` codes (the Mac's `AudioErrorCode`). A code
/// outside this list decodes as `Unknown`; its text is never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidAudio,
    TooLarge,
    UnsupportedModel,
    InvalidRequestId,
    UnsupportedLanguage,
    ModelUnavailable,
    Busy,
    Cancelled,
    EncryptionRequired,
    NotAuthorized,
    Timeout,
    Internal,
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 13] = [
        Self::InvalidAudio,
        Self::TooLarge,
        Self::UnsupportedModel,
        Self::InvalidRequestId,
        Self::UnsupportedLanguage,
        Self::ModelUnavailable,
        Self::Busy,
        Self::Cancelled,
        Self::EncryptionRequired,
        Self::NotAuthorized,
        Self::Timeout,
        Self::Internal,
        Self::Unknown,
    ];

    /// The caller's failure. No code quarantines or removes the node.
    /// - `Invalid`, never retried: the request itself (`invalid_audio`,
    ///   `too_large`, `unsupported_model`, `invalid_request_id`,
    ///   `unsupported_language`) or this gateway's session (`encryption_required`,
    ///   `not_authorized`) is refused, and any node would refuse it again.
    /// - `Unavailable`, may be retried later or on another node: the node's
    ///   own state (`busy`, `model_unavailable`, `timeout`, `internal`) or a
    ///   code this gateway does not know.
    /// - `Cancelled`: the job was stopped by an `audioCancel`.
    pub fn failure(self) -> Failure {
        match self {
            Self::InvalidAudio
            | Self::TooLarge
            | Self::UnsupportedModel
            | Self::InvalidRequestId
            | Self::UnsupportedLanguage
            | Self::EncryptionRequired
            | Self::NotAuthorized => Failure::Invalid,
            Self::ModelUnavailable
            | Self::Busy
            | Self::Timeout
            | Self::Internal
            | Self::Unknown => Failure::Unavailable,
            Self::Cancelled => Failure::Cancelled,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidAudio => "invalid_audio",
            Self::TooLarge => "too_large",
            Self::UnsupportedModel => "unsupported_model",
            Self::InvalidRequestId => "invalid_request_id",
            Self::UnsupportedLanguage => "unsupported_language",
            Self::ModelUnavailable => "model_unavailable",
            Self::Busy => "busy",
            Self::Cancelled => "cancelled",
            Self::EncryptionRequired => "encryption_required",
            Self::NotAuthorized => "not_authorized",
            Self::Timeout => "timeout",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }
}

/// True when a registration `capabilities` object or a heartbeat payload
/// lists this capability served by `MODEL` under `audioCapabilities`
/// (the Mac's `AudioCapabilityAdvert`). Absent, null or malformed: false.
/// Whisper is advertised only here, never in `loadedModels`.
pub fn advertised(payload: &serde_json::Value) -> bool {
    Adverts::read(payload).whisper
}

/// The grant services an advert offers. `qwen`: explicit `zh` windows.
#[derive(Clone, Copy, Default)]
pub struct Adverts {
    pub whisper: bool,
    pub qwen: bool,
}

impl Adverts {
    /// Only an `Offer` read from the new advert has the automatic Qwen ask.
    pub fn has(self, service: Service) -> bool {
        match service {
            Service::Whisper => self.whisper,
            Service::QwenMandarin => self.qwen,
            Service::QwenAuto => false,
        }
    }

    pub fn read(payload: &serde_json::Value) -> Self {
        Offer::read(payload).adverts
    }
}

/// Everything an advert offers: the grant services and the automatic Qwen
/// ask, which only `"languages":["auto","zh"]` offers.
#[derive(Clone, Copy, Default)]
pub struct Offer {
    pub adverts: Adverts,
    pub qwen_auto: bool,
}

impl From<Adverts> for Offer {
    fn from(adverts: Adverts) -> Self {
        Self {
            adverts,
            qwen_auto: false,
        }
    }
}

impl Offer {
    pub fn has(self, service: Service) -> bool {
        match service {
            Service::QwenAuto => self.qwen_auto,
            service => self.adverts.has(service),
        }
    }

    pub fn read(payload: &serde_json::Value) -> Self {
        let mut result = Self::default();
        if let Some(adverts) = payload.get("audioCapabilities").and_then(|v| v.as_array()) {
            for advert in adverts {
                match (advert["capability"].as_str(), advert["model"].as_str()) {
                    (Some(TASK), Some(MODEL)) => result.adverts.whisper = true,
                    // The supplier chooses one profile before the gateway sends PCM.
                    (Some(QWEN_TASK), Some(QWEN_MODEL)) if adverts.len() == 1 => {
                        let languages = advert["languages"]
                            .as_array()
                            .map(|langs| langs.iter().map(|l| l.as_str()).collect::<Vec<_>>());
                        match languages.as_deref() {
                            Some([Some("zh")]) => result.adverts.qwen = true,
                            Some([Some("auto"), Some("zh")]) => {
                                result.adverts.qwen = true;
                                result.qwen_auto = true;
                            }
                            _ => (),
                        }
                    }
                    _ => (),
                }
            }
        }
        result
    }
}

/// Every heartbeat restates the complete set. Omission withdraws a service.
/// Only the heartbeat envelope can change the adverts.
pub fn heartbeat_adverts(raw: &[u8]) -> Option<Adverts> {
    heartbeat_offer(raw).map(|offer| offer.adverts)
}

pub fn heartbeat_offer(raw: &[u8]) -> Option<Offer> {
    let message = serde_json::from_slice::<serde_json::Value>(raw).ok()?;
    let object = message.as_object().filter(|o| o.len() == 1)?;
    let payload = object.get("heartbeat")?;
    let payload = payload.get("_0").unwrap_or(payload);
    payload.is_object().then(|| Offer::read(payload))
}

pub fn heartbeat(raw: &[u8]) -> Option<bool> {
    heartbeat_adverts(raw).map(|a| a.whisper)
}

/// Wire format for a detected language on a result containing speech.
pub fn valid_language_code(code: &str) -> bool {
    (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase())
}

pub fn valid_pcm(len: usize) -> bool {
    (2..=MAX_PCM).contains(&len) && len.is_multiple_of(2)
}

fn valid_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| {
        uuid.get_version() == Some(Version::Random)
            && uuid.get_variant() == Variant::RFC4122
            && uuid.to_string() == id
    })
}

impl Frame {
    pub fn request(id: Uuid, samples: &[u8]) -> Result<Self, InvalidFrame> {
        Self::request_for(Service::Whisper, id, samples)
    }

    pub fn request_for(service: Service, id: Uuid, samples: &[u8]) -> Result<Self, InvalidFrame> {
        let request_id = id.to_string();
        if !valid_pcm(samples.len()) || !valid_id(&request_id) {
            return Err(InvalidFrame);
        }
        Ok(Self::AudioRequest {
            request_id,
            model: service.model().into(),
            language: service.language().into(),
            pcm: STANDARD.encode(samples),
        })
    }

    pub fn matches_hello(&self, service: Service) -> bool {
        matches!(self, Self::AudioHello { capability, model, languages, max_cost: 0 }
            if capability == service.task() && model == service.model() && service.hello_languages(languages))
    }

    fn limit(&self) -> usize {
        match self {
            Self::AudioHello { .. } => MAX_HELLO,
            Self::AudioRequest { .. } => MAX_REQUEST,
            _ => MAX_REPLY,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::AudioHello { .. } => Service::ALL.into_iter().any(|s| self.matches_hello(s)),
            Self::AudioRequest {
                request_id,
                model,
                language,
                pcm,
            } => {
                valid_id(request_id)
                    && Service::ASKED
                        .into_iter()
                        .any(|s| model == s.model() && language == s.language())
                    && pcm.len() <= MAX_PCM.div_ceil(3) * 4
                    && STANDARD.decode(pcm).is_ok_and(|v| valid_pcm(v.len()))
            }
            // Empty or blank text is Whisper hearing nothing: still a reply.
            Self::AudioResult {
                request_id, text, ..
            } => valid_id(request_id) && text.len() <= MAX_REPLY,
            Self::AudioCancel { request_id } | Self::AudioError { request_id, .. } => {
                valid_id(request_id)
            }
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, InvalidFrame> {
        if !self.valid() {
            return Err(InvalidFrame);
        }
        let data = serde_json::to_vec(self).map_err(|_| InvalidFrame)?;
        if data.len() > self.limit() {
            return Err(InvalidFrame);
        }
        Ok(data)
    }

    pub fn decode(data: &[u8], phase_limit: usize) -> Result<Self, InvalidFrame> {
        Self::decode_supplier(data, phase_limit).map_err(|_| InvalidFrame)
    }

    /// Preserve an authenticated but unacceptable hello as a distinct outcome
    /// for an in-flight job. The ordinary decoder rejects both error classes.
    pub fn decode_supplier(data: &[u8], phase_limit: usize) -> Result<Self, SupplierFrameError> {
        use SupplierFrameError::{HelloPolicy, Unreadable};
        if data.len() > phase_limit.min(MAX_REQUEST) {
            return Err(Unreadable);
        }
        // Serde also accepts positional arrays for structs. The audio protocol
        // requires a keyed payload; every valid tag has no colon in its name.
        let payload = data.splitn(2, |b| *b == b':').nth(1).ok_or(Unreadable)?;
        if payload.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(Unreadable);
        }
        let frame: Self = serde_json::from_slice(data).map_err(|_| Unreadable)?;
        if data.len() > frame.limit() {
            return Err(Unreadable);
        }
        if !frame.valid() {
            return Err(if matches!(frame, Self::AudioHello { .. }) {
                HelloPolicy
            } else {
                Unreadable
            });
        }
        Ok(frame)
    }
}
