use super::audio_http::{
    Access, AdmittedPcm, AudioGrant, AudioGrants, AudioPeer, Failure, Segment,
};
use crate::audio::{AudioDispatcher, AuthorizedWindow};
use crate::db::DbPool;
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
    #[serde(default)]
    backups: Vec<SupplierSettings>,
    gateway_secret_hex: String,
    grant_sha256: String,
    expires_unix: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SupplierSettings {
    supplier_id: String,
    supplier_public_hex: String,
}

impl Settings {
    fn suppliers(&self) -> anyhow::Result<Vec<SupplierSettings>> {
        // Bound simultaneous uploads and decoders on the gateway.
        anyhow::ensure!(self.backups.len() < 4);
        let mut ids = std::collections::HashSet::new();
        let mut keys = std::collections::HashSet::new();
        let mut suppliers = Vec::new();
        for (id, key) in std::iter::once((&self.supplier_id, &self.supplier_public_hex)).chain(
            self.backups
                .iter()
                .map(|s| (&s.supplier_id, &s.supplier_public_hex)),
        ) {
            anyhow::ensure!(!id.trim().is_empty() && ids.insert(id.to_ascii_lowercase()));
            anyhow::ensure!(keys.insert(decode(key)?));
            suppliers.push(SupplierSettings {
                supplier_id: id.clone(),
                supplier_public_hex: key.clone(),
            });
        }
        Ok(suppliers)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinSettings {
    pin_id: String,
    requesters: Vec<Requester>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Requester {
    device_id: String,
    grant_sha256: String,
}

fn active_pair(pool: &DbPool, network: &str, requester: &str, supplier: &str, key: &str) -> bool {
    pool.lock()
        .query_row(
            "SELECT EXISTS (
          SELECT 1 FROM pins AS network
          JOIN pin_members AS client ON client.pin_id = network.pin_id
          JOIN pin_members AS host ON host.pin_id = network.pin_id
          WHERE network.pin_id = ?1 AND network.deleted_at IS NULL
            AND client.device_id = ?2 AND client.node_pubkey = client.device_id
            AND client.status = 'active' AND client.serves_models = 0 AND client.offers_exit = 0
            AND host.device_id = ?3 AND host.node_pubkey = host.device_id
            AND host.status = 'active' AND host.serves_models = 1 AND host.wg_pubkey = ?4
        )",
            [network, requester, supplier, key],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

impl PinSettings {
    fn parse(raw: &[u8], pilot: [u8; 32], suppliers: &[SupplierSettings]) -> anyhow::Result<Self> {
        let settings: Self = serde_json::from_slice(raw)
            .map_err(|_| anyhow::anyhow!("invalid private audio configuration"))?;
        anyhow::ensure!(uuid::Uuid::parse_str(&settings.pin_id)?.to_string() == settings.pin_id);
        anyhow::ensure!((1..=64).contains(&settings.requesters.len()));
        let mut devices = std::collections::HashSet::new();
        for supplier in suppliers {
            anyhow::ensure!(devices.insert(decode(&supplier.supplier_id)?));
        }
        let mut grants = std::collections::HashSet::from([pilot]);
        for requester in &settings.requesters {
            let device = decode(&requester.device_id)?;
            anyhow::ensure!(hex::encode(device) == requester.device_id && devices.insert(device));
            anyhow::ensure!(grants.insert(decode(&requester.grant_sha256)?));
        }
        Ok(settings)
    }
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
    let network = std::env::var_os("TEALE_AUDIO_PIN");
    match configured_grants(
        raw.as_encoded_bytes(),
        network.as_deref().map(std::ffi::OsStr::as_encoded_bytes),
        state,
    ) {
        Ok(grants) => router.layer(Extension(grants)),
        Err(_) => {
            tracing::warn!("audio pilot disabled: check configuration and expiry");
            router
        }
    }
}

fn configured_grants(
    raw: &[u8],
    network: Option<&[u8]>,
    state: &AppState,
) -> anyhow::Result<AudioGrants> {
    let settings: Settings =
        serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("invalid audio configuration"))?;
    let expires = expiry(settings.expires_unix, SystemTime::now());
    let verifier = decode(&settings.grant_sha256)?;
    let suppliers: Arc<[SupplierSettings]> = settings.suppliers()?.into();
    let mut policies = Vec::new();
    if let Some(raw) = network {
        let config = PinSettings::parse(raw, verifier, &suppliers)?;
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing PIN database"))?;
        for requester in config.requesters {
            let pool = db.clone();
            let network = config.pin_id.clone();
            let candidates = suppliers.clone();
            let digest = decode(&requester.grant_sha256)?;
            let active = move |i: usize| {
                let supplier = &candidates[i];
                active_pair(
                    &pool,
                    &network,
                    &requester.device_id,
                    &supplier.supplier_id,
                    &supplier.supplier_public_hex,
                )
            };
            policies.push((digest, Access::Member(Arc::new(active))));
        }
    }
    let deadline = if policies.is_empty() {
        expires?
    } else {
        expires.unwrap_or_else(|_| Instant::now())
    };
    policies.push((verifier, Access::Pilot(deadline)));
    let mut peers: Vec<Arc<dyn AudioPeer>> = Vec::new();
    for entry in suppliers.iter() {
        let supplier = Supplier {
            state: state.clone(),
            id: entry.supplier_id.clone(),
            pin: PublicKey::from(decode(&entry.supplier_public_hex)?),
            identity: StaticSecret::from(decode(&settings.gateway_secret_hex)?),
        };
        anyhow::ensure!(
            supplier.pin != PublicKey::from(&supplier.identity),
            "invalid supplier pin"
        );
        supplier
            .dispatcher()
            .map_err(|_| anyhow::anyhow!("invalid audio supplier"))?;
        peers.push(Arc::new(supplier));
    }
    let (revoke, lifetime) = watch::channel(());
    let slot = Arc::new(Semaphore::new(peers.len()));
    let peers: Arc<[_]> = peers.into();
    let grants = policies
        .into_iter()
        .map(|(verifier, access)| {
            Arc::new(AudioGrant {
                verifier,
                scope: "audio-transcription".into(),
                task: TASK.into(),
                model: "teale/audio-auto".into(),
                max_cost: 0,
                access,
                lifetime: lifetime.clone(),
                slot: slot.clone(),
                peers: peers.clone(),
            })
        })
        .collect::<Vec<_>>();
    #[cfg(unix)]
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
    tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = revoke.closed() => (),
            _ = stop.recv() => (),
        }
        #[cfg(not(unix))]
        revoke.closed().await;
        drop(revoke);
    });
    Ok(AudioGrants(grants.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_configuration_rejects_shared_identities_and_pilot_reuse() {
        let network = uuid::Uuid::new_v4().to_string();
        let config = |members: &[(&str, &str)]| {
            let requesters = members
                .iter()
                .map(|(device, grant)| {
                    serde_json::json!({
                        "device_id": device.repeat(32), "grant_sha256": grant.repeat(32)
                    })
                })
                .collect::<Vec<_>>();
            serde_json::to_vec(&serde_json::json!({"pin_id": network, "requesters": requesters}))
                .unwrap()
        };
        let valid = |members: &[(&str, &str)]| {
            let suppliers = ["22", "77"].map(|id| SupplierSettings {
                supplier_id: id.repeat(32),
                supplier_public_hex: "88".repeat(32),
            });
            PinSettings::parse(&config(members), [0x11; 32], &suppliers).is_ok()
        };
        assert!(valid(&[("33", "44"), ("55", "66")]));
        assert!(!valid(&[]));
        assert!(!valid(&[("33", "11")]));
        assert!(!valid(&[("22", "44")]));
        assert!(!valid(&[("77", "44")]));
        assert!(!valid(&[("33", "00")]));
        assert!(!valid(&[("33", "44"), ("33", "66")]));
        assert!(!valid(&[("33", "ab"), ("55", "AB")]));
    }

    #[test]
    fn private_audio_requires_both_exact_active_members_in_one_network() {
        use crate::pins;
        let pool = crate::db::open_in_memory().unwrap();
        pool.lock().execute("INSERT INTO account_wallets (account_user_id, balance_credits, usdc_cents, created_at, updated_at) VALUES ('owner', 0, 0, 1, 1)", []).unwrap();
        let network = pins::create_pin(&pool, "test", "owner").unwrap().pin_id;
        let other = pins::create_pin(&pool, "other", "owner").unwrap().pin_id;
        let check = || active_pair(&pool, &network, "user", "supplier", "public");
        pins::submit_join(&pool, &network, "user", "user", None).unwrap();
        pins::update_member(&pool, &network, "user", None, Some(false)).unwrap();
        for pin in [&network, &other] {
            pins::submit_join(&pool, pin, "supplier", "supplier", None).unwrap();
            pins::approve_member(&pool, pin, "supplier", "owner").unwrap();
            pins::update_member_endpoints(&pool, pin, "supplier", "[]", "[]", "public").unwrap();
        }
        assert!(!check());
        pins::approve_member(&pool, &network, "user", "owner").unwrap();
        assert!(check());
        assert!(!active_pair(&pool, &other, "user", "supplier", "public"));
        assert!(!active_pair(&pool, &network, "user", "supplier", "wrong"));
        for device in ["user", "supplier"] {
            pins::set_member_disabled(&pool, &network, device, true).unwrap();
            assert!(!check());
            pins::set_member_disabled(&pool, &network, device, false).unwrap();
            assert!(check());
        }
        pins::set_member_offers_exit(&pool, &network, "user", true).unwrap();
        assert!(!check());
        pins::set_member_offers_exit(&pool, &network, "user", false).unwrap();
        assert!(check());
        pins::remove_member(&pool, &network, "user", "owner").unwrap();
        assert!(!check());
    }

    #[test]
    fn single_supplier_settings_and_distinct_ordered_backups() {
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "supplier_id": "first",
            "supplier_public_hex": "aa".repeat(32),
            "gateway_secret_hex": "bb".repeat(32),
            "grant_sha256": "cc".repeat(32),
            "expires_unix": 1
        }))
        .unwrap();
        assert_eq!(settings.suppliers().unwrap().len(), 1);
        settings.backups.push(SupplierSettings {
            supplier_id: "second".into(),
            supplier_public_hex: "dd".repeat(32),
        });
        let ordered = settings.suppliers().unwrap();
        assert_eq!(ordered[0].supplier_id, "first");
        assert_eq!(ordered[1].supplier_id, "second");
        settings.backups[0].supplier_id = "first".into();
        assert!(settings.suppliers().is_err());
        settings.backups[0].supplier_id = "second".into();
        settings.backups[0].supplier_public_hex = "AA".repeat(32);
        assert!(settings.suppliers().is_err());
    }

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
