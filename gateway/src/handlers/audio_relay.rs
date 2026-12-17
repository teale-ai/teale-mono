use super::audio_http::{AdmittedPcm, AudioGrant, AudioPeer, Failure, Segment};
use crate::audio::{AudioDispatcher, AuthorizedWindow};
use crate::state::AppState;
use async_trait::async_trait;
use axum::{Extension, Router};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use teale_protocol::audio::{Failure as PeerFailure, Language, TASK};
use tokio::sync::{watch, Semaphore};
use tokio::time::Instant;
use x25519_dalek::{PublicKey, StaticSecret};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    supplier_id: String,
    supplier_public_hex: String,
    gateway_secret_hex: String,
    grant_sha256: String,
    expires_unix: u64,
}

struct Supplier {
    state: AppState,
    id: String,
    pin: PublicKey,
    identity: StaticSecret,
}

impl Supplier {
    fn dispatcher(&self) -> Result<AudioDispatcher<'_>, PeerFailure> {
        AudioDispatcher::new(
            &self.state.registry,
            &self.state.scheduler,
            &self.state.relay,
            &self.id,
            self.pin,
            &self.identity,
        )
    }
}

#[async_trait]
impl AudioPeer for Supplier {
    async fn transcribe(&self, pcm: AdmittedPcm<'_>) -> Result<Segment, Failure> {
        let window = AuthorizedWindow::from_admission(
            pcm.task,
            pcm.model,
            pcm.max_cost,
            pcm.pcm,
            pcm.lifetime,
        )
        .map_err(|_| Failure::Denied)?;
        let dispatcher = self.dispatcher().map_err(|_| Failure::Unavailable)?;
        match dispatcher.transcribe(window).await {
            Ok(result) => Ok(Segment::Speech {
                text: result.text,
                language: match result.language {
                    Language::Pt => "pt",
                    Language::En => "en",
                }
                .into(),
            }),
            Err(PeerFailure::NoSpeech) => Ok(Segment::NoSpeech),
            Err(PeerFailure::Invalid) => Err(Failure::Invalid),
            Err(_) => Err(Failure::Unavailable),
        }
    }
}

fn decode(value: &str) -> anyhow::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|_| anyhow::anyhow!("invalid audio configuration"))?;
    anyhow::ensure!(bytes != [0; 32], "empty audio configuration field");
    Ok(bytes)
}

fn expiry(unix: u64, now: SystemTime) -> anyhow::Result<Instant> {
    let remaining = UNIX_EPOCH
        .checked_add(Duration::from_secs(unix))
        .and_then(|end| end.duration_since(now).ok())
        .filter(|value| !value.is_zero() && *value <= Duration::from_secs(86_400))
        .ok_or_else(|| anyhow::anyhow!("invalid audio grant lifetime"))?;
    Ok(Instant::now() + remaining)
}

pub fn attach(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    let Some(raw) = std::env::var_os("TEALE_AUDIO_PILOT") else {
        return router;
    };
    match configured_grant(raw.as_encoded_bytes(), state) {
        Ok(grant) => router.layer(Extension(grant)),
        Err(_) => {
            tracing::warn!("audio pilot disabled: check configuration and expiry");
            router
        }
    }
}

fn configured_grant(raw: &[u8], state: &AppState) -> anyhow::Result<Arc<AudioGrant>> {
    let settings: Settings =
        serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("invalid audio configuration"))?;
    let expires = expiry(settings.expires_unix, SystemTime::now())?;
    let verifier = decode(&settings.grant_sha256)?;
    let supplier = Supplier {
        state: state.clone(),
        id: settings.supplier_id,
        pin: PublicKey::from(decode(&settings.supplier_public_hex)?),
        identity: StaticSecret::from(decode(&settings.gateway_secret_hex)?),
    };
    anyhow::ensure!(
        supplier.pin != PublicKey::from(&supplier.identity),
        "invalid supplier pin"
    );
    supplier
        .dispatcher()
        .map_err(|_| anyhow::anyhow!("invalid audio supplier"))?;
    let (revoke, lifetime) = watch::channel(());
    let grant = Arc::new(AudioGrant {
        verifier,
        scope: "audio-transcription".into(),
        task: TASK.into(),
        model: "teale/audio-auto".into(),
        max_cost: 0,
        expires,
        lifetime,
        slot: Arc::new(Semaphore::new(1)),
        peer: Arc::new(supplier),
    });
    #[cfg(unix)]
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
    tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::time::sleep_until(expires) => (),
            _ = stop.recv() => (),
        }
        #[cfg(not(unix))]
        tokio::time::sleep_until(expires).await;
        drop(revoke);
    });
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pilot_rejects_missing_or_malformed_trust_material() {
        assert!(serde_json::from_str::<Settings>("{}").is_err());
        assert!(decode("").is_err());
        assert!(decode(&"00".repeat(32)).is_err());
        assert!(decode(&"zz".repeat(32)).is_err());
        assert!(decode(&"ab".repeat(33)).is_err());
        assert!(decode(&"ab".repeat(32)).is_ok());
    }

    #[test]
    fn expiry_is_absolute_and_cannot_be_extended_on_restart() {
        let now = UNIX_EPOCH + Duration::from_secs(1234);
        assert!(expiry(1233, now).is_err());
        assert!(expiry(1234, now).is_err());
        assert!(expiry(1235, now).is_ok());
        assert!(expiry(1234 + 86_401, now).is_err());
        assert!(expiry(u64::MAX, now).is_err());
    }
}
