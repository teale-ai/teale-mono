use super::audio_http::{Access, AudioGrant, AudioGrants};
use crate::audio::Limits;
#[path = "audio_pool.rs"]
pub(crate) mod pool;
#[path = "audio_pool_config.rs"]
mod pool_config;
use crate::db::DbPool;
use crate::state::AppState;
use crate::{registry::Registry, relay_client::RelayHandle, scheduler::Scheduler};
use axum::{Extension, Router};
use pool::{Eligible, Pool, Route, Supplier};
use pool_config::{decode, PinSettings, SupplierPin};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use teale_protocol::audio::Service;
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
    #[serde(default = "max_empty_reasks")]
    empty_reasks: u8,
}

fn max_empty_reasks() -> u8 {
    2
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

fn supplier(pin: &SupplierPin) -> anyhow::Result<Supplier> {
    Ok(Supplier {
        id: pin.supplier_id.clone(),
        key: PublicKey::from(decode(&pin.supplier_public_hex)?),
    })
}

/// A PIN requester's pairs: active in the PIN with the exact configured key.
fn member(db: &DbPool, network: &str, requester: String, route: &[SupplierPin]) -> Eligible {
    let db = db.clone();
    let network = network.to_owned();
    let keys: HashMap<String, String> = route
        .iter()
        .map(|s| (s.supplier_id.clone(), s.supplier_public_hex.clone()))
        .collect();
    Arc::new(move |supplier: &Supplier| {
        keys.get(&supplier.id)
            .is_some_and(|key| active_pair(&db, &network, &requester, &supplier.id, key))
    })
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
        &state.registry,
        &state.scheduler,
        &state.relay,
        state.db.as_ref(),
    ) {
        Ok(grants) => router.layer(Extension(grants)),
        Err(error) if error.is::<pool_config::UnsupportedSupplierLimit>() => {
            tracing::warn!(
                "audio pilot disabled: {}",
                pool_config::UnsupportedSupplierLimit
            );
            router
        }
        Err(_) => {
            tracing::warn!("audio pilot disabled: check configuration and expiry");
            router
        }
    }
}

pub(crate) fn configured_grants(
    raw: &[u8],
    network: Option<&[u8]>,
    registry: &Arc<Registry>,
    scheduler: &Arc<Scheduler>,
    relay: &RelayHandle,
    db: Option<&DbPool>,
) -> anyhow::Result<AudioGrants> {
    let settings: Settings =
        serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("invalid audio configuration"))?;
    anyhow::ensure!(
        settings.empty_reasks <= max_empty_reasks(),
        "invalid empty re-ask limit"
    );
    let expires = expiry(settings.expires_unix, SystemTime::now());
    let verifier = decode(&settings.grant_sha256)?;
    let primary = SupplierPin {
        supplier_id: settings.supplier_id,
        supplier_public_hex: settings.supplier_public_hex,
    };
    let config = network
        .map(|raw| PinSettings::parse(raw, verifier, &primary))
        .transpose()?;
    let pooled = config.as_ref().is_some_and(|c| {
        c.requesters
            .iter()
            .any(|r| !r.fallback_suppliers.is_empty())
            || c.qwen_mandarin_requesters
                .iter()
                .any(|r| r.suppliers.len() > 1)
    });
    let pool = Arc::new(Pool {
        registry: registry.clone(),
        scheduler: scheduler.clone(),
        relay: relay.clone(),
        identity: StaticSecret::from(decode(&settings.gateway_secret_hex)?),
        empty_reasks: settings.empty_reasks,
        limits: Limits {
            per_supplier: config.as_ref().map_or(1, |c| c.per_supplier_limit),
            total: if pooled { Limits::MAX_ACTIVE } else { 1 },
        },
    });
    let pilot = Route {
        service: Service::Whisper,
        pool: pool.clone(),
        suppliers: vec![supplier(&primary)?],
        eligible: Arc::new(|_: &Supplier| true),
    };
    let pilot_deadline = if config.is_some() {
        expires.unwrap_or_else(|_| Instant::now())
    } else {
        expires?
    };
    let mut policies = vec![(verifier, Access::Pilot(pilot_deadline), Arc::new(pilot))];
    if let Some(config) = config {
        let db = db.ok_or_else(|| anyhow::anyhow!("missing PIN database"))?;
        let whisper = config.requesters.into_iter().map(|r| {
            let pins = std::iter::once(primary.clone())
                .chain(r.fallback_suppliers)
                .collect();
            (Service::Whisper, r.device_id, r.grant_sha256, pins)
        });
        let qwen = config.qwen_mandarin_requesters.into_iter().map(|r| {
            (
                Service::QwenMandarin,
                r.device_id,
                r.grant_sha256,
                r.suppliers,
            )
        });
        for (service, requester, grant_sha256, pins) in whisper.chain(qwen) {
            let digest = decode(&grant_sha256)?;
            let route = Arc::new(Route {
                service,
                pool: pool.clone(),
                suppliers: pins.iter().map(supplier).collect::<anyhow::Result<_>>()?,
                eligible: member(db, &config.pin_id, requester, &pins),
            });
            let check = route.clone();
            let access = Access::Member(Arc::new(move || check.any_eligible()));
            policies.push((digest, access, route));
        }
    }
    // All trust material, at startup, including equivalent key encodings.
    pool::validate(
        &pool.identity,
        policies.iter().flat_map(|(_, _, route)| &route.suppliers),
    )?;
    let (revoke, lifetime) = watch::channel(());
    let slot = Arc::new(Semaphore::new(pool.limits.total));
    let grants = policies
        .into_iter()
        .map(|(verifier, access, peer)| {
            let pilot_slot = (pooled && matches!(&access, Access::Pilot(_)))
                .then(|| Arc::new(Semaphore::new(1)));
            Arc::new(AudioGrant {
                verifier,
                scope: "audio-transcription".into(),
                task: peer.service.task().into(),
                model: peer.service.grant_model().into(),
                max_cost: 0,
                access,
                lifetime: lifetime.clone(),
                slot: slot.clone(),
                pilot_slot,
                peer,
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
            PinSettings::parse(
                &config(members),
                [0x11; 32],
                &SupplierPin {
                    supplier_id: "22".repeat(32),
                    supplier_public_hex: "77".repeat(32),
                },
            )
            .is_ok()
        };
        assert!(valid(&[("33", "44"), ("55", "66")]));
        assert!(!valid(&[]));
        assert!(!valid(&[("33", "11")]));
        assert!(!valid(&[("22", "44")]));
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
