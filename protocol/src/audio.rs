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

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Pt,
    En,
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
#[serde(deny_unknown_fields, rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Frame {
    AudioHello {
        capability: String,
        model: String,
        languages: [Language; 2],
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
        language: Language,
    },
    AudioError { request_id: String, code: Failure },
    AudioCancel { request_id: String },
}

pub fn valid_pcm(len: usize) -> bool {
    (2..=MAX_PCM).contains(&len) && len % 2 == 0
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
        let request_id = id.to_string();
        if !valid_pcm(samples.len()) || !valid_id(&request_id) {
            return Err(InvalidFrame);
        }
        Ok(Self::AudioRequest {
            request_id,
            model: MODEL.into(),
            language: "auto".into(),
            pcm: STANDARD.encode(samples),
        })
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
            Self::AudioHello { capability, model, languages, max_cost } =>
                capability == TASK && model == MODEL && *max_cost == 0 && languages[0] != languages[1],
            Self::AudioRequest { request_id, model, language, pcm } => valid_id(request_id)
                && model == MODEL && language == "auto" && pcm.len() <= MAX_PCM.div_ceil(3) * 4
                && STANDARD.decode(pcm).is_ok_and(|v| valid_pcm(v.len())),
            Self::AudioResult { request_id, text, .. } =>
                valid_id(request_id) && !text.trim().is_empty() && text.len() <= MAX_REPLY,
            Self::AudioCancel { request_id } | Self::AudioError { request_id, .. } => valid_id(request_id),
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
        if data.len() > phase_limit.min(MAX_REQUEST) {
            return Err(InvalidFrame);
        }
        // Serde also accepts positional arrays for structs. The audio protocol
        // requires a keyed payload; every valid tag has no colon in its name.
        let payload = data.splitn(2, |b| *b == b':').nth(1).ok_or(InvalidFrame)?;
        if payload.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(InvalidFrame);
        }
        let frame: Self = serde_json::from_slice(data).map_err(|_| InvalidFrame)?;
        if data.len() > frame.limit() || !frame.valid() {
            return Err(InvalidFrame);
        }
        Ok(frame)
    }
}
