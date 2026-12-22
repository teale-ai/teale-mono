use super::audio_http::{Access, AudioGrant, AudioGrants, AudioPeer};
use crate::audio::{Limits, NOTES_IN_PROGRESS};
#[path = "audio_pool.rs"]
pub(crate) mod pool;
#[path = "audio_pool_config.rs"]
mod pool_config;
use crate::db::DbPool;
use crate::state::AppState;
use crate::{registry::Registry, relay_client::RelayHandle, scheduler::Scheduler};
use axum::{Extension, Router};
use pool::{Eligible, Pool, QwenFirst, Route, Supplier};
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

/// One service's note semaphore and relay session cap, from its own routes
/// alone: explicit Qwen routes never change Whisper's. Automatic notes are
/// pooled over every host they may reach, the shared Qwen list included.
fn limits(config: Option<&PinSettings>, service: Service) -> Limits {
    let pooled = config.is_some_and(|c| match service.profile() {
        Service::Whisper => c.automatic_hosts > 1,
        _ => {
            c.qwen_suppliers.len() > 1
                || c.qwen_mandarin_requesters
                    .iter()
                    .any(|r| r.suppliers.len() > 1)
        }
    });
    Limits {
        per_supplier: config.map_or(1, |c| c.per_supplier_limit),
        total: if pooled { Limits::MAX_ACTIVE } else { 1 },
    }
}

/// Whether voice notes are on, for `/health`: the audio grants were built
/// at start and SIGUSR1 has not ended them all.
#[derive(Clone, Default)]
pub struct AudioStatus(Option<AudioGrants>);

impl AudioStatus {
    pub fn on(&self) -> bool {
        self.0.as_ref().is_some_and(|grants| {
            grants
                .0
                .iter()
                .any(|grant| matches!(grant.lifetime.has_changed(), Ok(false)))
        })
    }
}

pub fn attach(router: Router<AppState>, state: &AppState) -> (Router<AppState>, AudioStatus) {
    let raw = std::env::var_os("TEALE_AUDIO_PILOT");
    let network = std::env::var_os("TEALE_AUDIO_PIN");
    let status = start(
        raw.as_deref().map(std::ffi::OsStr::as_encoded_bytes),
        network.as_deref().map(std::ffi::OsStr::as_encoded_bytes),
        state,
    );
    match &status.0 {
        Some(grants) => (router.layer(Extension(grants.clone())), status),
        None => (router, status),
    }
}

fn start(raw: Option<&[u8]>, network: Option<&[u8]>, state: &AppState) -> AudioStatus {
    let Some(raw) = raw else {
        return AudioStatus(None);
    };
    match configured_grants(
        raw,
        network,
        &state.registry,
        &state.scheduler,
        &state.relay,
        state.db.as_ref(),
    ) {
        Ok(grants) => AudioStatus(Some(grants)),
        Err(error) if error.is::<pool_config::UnsupportedSupplierLimit>() => {
            tracing::warn!(
                "audio pilot disabled: {}",
                pool_config::UnsupportedSupplierLimit
            );
            AudioStatus(None)
        }
        Err(_) => {
            tracing::warn!("audio pilot disabled: check configuration and expiry");
            AudioStatus(None)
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
    let whisper_limits = limits(config.as_ref(), Service::Whisper);
    let qwen_limits = limits(config.as_ref(), Service::QwenMandarin);
    let sized = |service: Service| match service.profile() {
        Service::Whisper => whisper_limits,
        _ => qwen_limits,
    };
    let pool = Arc::new(Pool {
        registry: registry.clone(),
        scheduler: scheduler.clone(),
        relay: relay.clone(),
        identity: StaticSecret::from(decode(&settings.gateway_secret_hex)?),
        empty_reasks: settings.empty_reasks,
        turns: Default::default(),
    });
    let pilot = Route {
        service: Service::Whisper,
        limits: whisper_limits,
        pool: pool.clone(),
        suppliers: vec![supplier(&primary)?],
        eligible: Arc::new(|_: &Supplier| true),
    };
    let pilot_deadline = if config.is_some() {
        expires.unwrap_or_else(|_| Instant::now())
    } else {
        expires?
    };
    let mut policies = vec![(
        verifier,
        Access::Pilot(pilot_deadline),
        Arc::new(pilot),
        None,
    )];
    if let Some(config) = config {
        let db = db.ok_or_else(|| anyhow::anyhow!("missing PIN database"))?;
        let shared = config.qwen_suppliers;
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
            // An automatic note asks the shared Qwen list first.
            let automatic = (service == Service::Whisper && !shared.is_empty())
                .then(|| {
                    anyhow::Ok(Route {
                        service: Service::QwenAuto,
                        limits: qwen_limits,
                        pool: pool.clone(),
                        suppliers: shared.iter().map(supplier).collect::<anyhow::Result<_>>()?,
                        eligible: member(db, &config.pin_id, requester.clone(), &shared),
                    })
                })
                .transpose()?;
            let route = Arc::new(Route {
                service,
                limits: sized(service),
                pool: pool.clone(),
                suppliers: pins.iter().map(supplier).collect::<anyhow::Result<_>>()?,
                eligible: member(db, &config.pin_id, requester, &pins),
            });
            let check = route.clone();
            let access = Access::Member(Arc::new(move || check.any_eligible()));
            policies.push((digest, access, route, automatic));
        }
    }
    // All trust material, at startup, including equivalent key encodings.
    pool::validate(
        &pool.identity,
        policies.iter().flat_map(|(_, _, route, automatic)| {
            route
                .suppliers
                .iter()
                .chain(automatic.iter().flat_map(|qwen| &qwen.suppliers))
        }),
    )?;
    let (revoke, lifetime) = watch::channel(());
    let (revoke_qwen, qwen_lifetime) = watch::channel(());
    let whisper_slot = Arc::new(Semaphore::new(NOTES_IN_PROGRESS));
    let qwen_slot = Arc::new(Semaphore::new(NOTES_IN_PROGRESS));
    let grants = policies
        .into_iter()
        .map(|(verifier, access, route, automatic)| {
            let (slot, lifetime) = match route.service.profile() {
                Service::Whisper => (&whisper_slot, &lifetime),
                _ => (&qwen_slot, &qwen_lifetime),
            };
            let pilot_slot =
                matches!(&access, Access::Pilot(_)).then(|| Arc::new(Semaphore::new(1)));
            let (task, model) = (route.service.task(), route.service.grant_model());
            let peer: Arc<dyn AudioPeer> = match automatic {
                Some(qwen) => Arc::new(QwenFirst {
                    qwen,
                    whisper: route,
                    switch: qwen_lifetime.clone(),
                }),
                None => route,
            };
            Arc::new(AudioGrant {
                verifier,
                scope: "audio-transcription".into(),
                task: task.into(),
                model: model.into(),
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
    #[cfg(unix)]
    let mut stop_qwen =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())?;
    tokio::spawn(async move {
        // SIGUSR1 ends every audio grant, SIGUSR2 the Qwen grants alone.
        #[cfg(unix)]
        {
            let mut revoke_qwen = Some(revoke_qwen);
            loop {
                tokio::select! {
                    _ = revoke.closed() => break,
                    _ = stop.recv() => break,
                    _ = stop_qwen.recv(), if revoke_qwen.is_some() => revoke_qwen = None,
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _qwen = revoke_qwen;
            revoke.closed().await;
        }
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

    fn supplier(seed: u8) -> serde_json::Value {
        let key = PublicKey::from(&StaticSecret::from([seed; 32]));
        serde_json::json!({"supplier_id": hex::encode([seed; 32]),
            "supplier_public_hex": hex::encode(key.as_bytes())})
    }

    /// Whisper requesters 0x33 (with `backups`) and 0x44, and a Qwen route
    /// for 0x33 when `qwen` names suppliers.
    fn private(backups: &[u8], qwen: &[u8]) -> serde_json::Value {
        let mut config = serde_json::json!({"pin_id": "00000000-0000-4000-8000-000000000001",
            "requesters": [
                {"device_id": "33".repeat(32), "grant_sha256": "66".repeat(32),
                 "fallback_suppliers": backups.iter().map(|&s| supplier(s)).collect::<Vec<_>>()},
                {"device_id": "44".repeat(32), "grant_sha256": "77".repeat(32)}]});
        if !qwen.is_empty() {
            config["qwen_mandarin_requesters"] = serde_json::json!([
                {"device_id": "33".repeat(32), "grant_sha256": "dd".repeat(32),
                 "suppliers": qwen.iter().map(|&s| supplier(s)).collect::<Vec<_>>()}]);
        }
        config
    }

    type Grant = (String, usize, Option<usize>);

    /// Each grant's task, note permits and own pilot permits, in order, then
    /// the Whisper and the Qwen relay caps (per supplier, total).
    fn sizes(private: Option<serde_json::Value>) -> (Vec<Grant>, [(usize, usize); 2]) {
        let primary = supplier(0x11);
        let pilot = serde_json::json!({"supplier_id": primary["supplier_id"],
            "supplier_public_hex": primary["supplier_public_hex"],
            "gateway_secret_hex": "0b".repeat(32), "grant_sha256": "55".repeat(32),
            "expires_unix": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 300});
        let raw = private.map(|value| serde_json::to_vec(&value).unwrap());
        let grants = configured_grants(
            &serde_json::to_vec(&pilot).unwrap(),
            raw.as_deref(),
            &Registry::new(Default::default()),
            &Arc::new(Scheduler::new(Default::default())),
            &RelayHandle::test_handle(),
            Some(&crate::db::open_in_memory().unwrap()),
        )
        .unwrap();
        let primary: SupplierPin = serde_json::from_value(primary).unwrap();
        let config = raw.map(|raw| PinSettings::parse(&raw, [0x55; 32], &primary).unwrap());
        let caps = Service::ALL.map(|service| {
            let limits = limits(config.as_ref(), service);
            (limits.per_supplier, limits.total)
        });
        let grants = grants.0.iter().map(|grant| {
            let pilot = grant.pilot_slot.as_ref().map(|s| s.available_permits());
            (grant.task.clone(), grant.slot.available_permits(), pilot)
        });
        (grants.collect(), caps)
    }

    #[tokio::test]
    async fn settings_without_qwen_give_the_base_limits_and_qwen_entries_change_none() {
        use teale_protocol::audio::{QWEN_TASK, TASK};
        let v1 = |permits, pilot| (TASK.to_string(), permits, pilot);
        // Pilot, 0x33, 0x44: the notes in progress, the pilot's one.
        let notes = NOTES_IN_PROGRESS;
        let alone = vec![v1(notes, Some(1)), v1(notes, None), v1(notes, None)];
        let backed = alone.clone();
        assert_eq!(sizes(None), (vec![v1(notes, Some(1))], [(1, 1), (1, 1)]));
        let unchanged = |backups: &[u8], whisper: &Vec<Grant>, total| {
            assert_eq!(
                sizes(Some(private(backups, &[]))),
                (whisper.clone(), [(1, total), (1, 1)])
            );
            for qwen in [&[0x23][..], &[0x23, 0x24]] {
                let mut grants = whisper.clone();
                grants.push((QWEN_TASK.to_string(), notes, None));
                assert_eq!(
                    sizes(Some(private(backups, qwen))),
                    (grants, [(1, total), (1, qwen.len())])
                );
            }
        };
        unchanged(&[], &alone, 1);
        unchanged(&[0x22], &backed, 2);
    }

    #[tokio::test]
    async fn two_qwen_suppliers_give_the_larger_qwen_size_and_leave_whisper_at_one() {
        let (grants, [whisper, qwen]) = sizes(Some(private(&[], &[0x23, 0x24])));
        assert_eq!((whisper, qwen), ((1, 1), (1, Limits::MAX_ACTIVE)));
        let permits: Vec<_> = grants.iter().map(|(_, n, pilot)| (*n, *pilot)).collect();
        let notes = NOTES_IN_PROGRESS;
        assert_eq!(
            permits,
            [
                (notes, Some(1)),
                (notes, None),
                (notes, None),
                (notes, None)
            ]
        );
    }

    #[tokio::test]
    async fn the_shared_qwen_list_pools_automatic_notes_over_every_host_they_reach() {
        use teale_protocol::audio::{QWEN_TASK, TASK};
        let v1 = |permits, pilot| (TASK.to_string(), permits, pilot);
        let shared = |backups: &[u8], explicit: &[u8], list: &[u8]| {
            let mut config = private(backups, explicit);
            config["qwen_suppliers"] =
                serde_json::json!(list.iter().map(|&s| supplier(s)).collect::<Vec<_>>());
            sizes(Some(config))
        };
        let notes = NOTES_IN_PROGRESS;
        let alone = vec![v1(notes, Some(1)), v1(notes, None), v1(notes, None)];
        let pooled = alone.clone();
        // The primary alone in the list: one host, as before.
        assert_eq!(shared(&[], &[], &[0x11]), (alone.clone(), [(1, 1), (1, 1)]));
        assert_eq!(shared(&[], &[], &[]), (alone, [(1, 1), (1, 1)]));
        // Another Mac: automatic notes pool; one Qwen session.
        assert_eq!(
            shared(&[], &[], &[0x23]),
            (pooled.clone(), [(1, 2), (1, 1)])
        );
        assert_eq!(
            shared(&[0x22], &[], &[0x22]),
            (pooled.clone(), [(1, 2), (1, 1)])
        );
        // Two list entries pool the Qwen sessions too.
        assert_eq!(
            shared(&[], &[], &[0x23, 0x11]),
            (pooled.clone(), [(1, 2), (1, 2)])
        );
        // An explicit route's own Mac does not pool automatic notes.
        let mut grants = pooled.clone();
        grants.push((QWEN_TASK.to_string(), notes, None));
        assert_eq!(shared(&[], &[0x24], &[0x11]), (grants, [(1, 1), (1, 1)]));
        let mut grants = pooled;
        grants.push((QWEN_TASK.to_string(), notes, None));
        assert_eq!(shared(&[], &[0x24], &[0x23]), (grants, [(1, 2), (1, 1)]));
    }

    fn health_state() -> AppState {
        use crate::{auth::TokenTable, model_metrics::ModelMetricsTracker, state::ShareKeyIssuers};
        let config = crate::config::Config::defaults();
        AppState {
            tokens: TokenTable::default(),
            registry: Registry::new(config.reliability.clone()),
            scheduler: Arc::new(Scheduler::new(config.scheduler.clone())),
            relay: RelayHandle::test_handle(),
            catalog: Arc::new(vec![]),
            db: Some(crate::db::open_in_memory().unwrap()),
            group_tx: tokio::sync::broadcast::channel(8).0,
            model_metrics: Arc::new(ModelMetricsTracker::new()),
            share_key_issuers: ShareKeyIssuers::default(),
            providers: crate::providers::ProvidersHandle::empty_for_test(),
            identity: None,
            pin_join_limiter: Default::default(),
            challenge_limiter: Default::default(),
            started_at: std::time::Instant::now(),
            config,
        }
    }

    /// The pilot settings, expiring `seconds` from now (0: already expired).
    fn pilot_settings(seconds: u64) -> Vec<u8> {
        let primary = supplier(0x11);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        serde_json::to_vec(&serde_json::json!({"supplier_id": primary["supplier_id"],
            "supplier_public_hex": primary["supplier_public_hex"],
            "gateway_secret_hex": "0b".repeat(32), "grant_sha256": "55".repeat(32),
            "expires_unix": now + seconds}))
        .unwrap()
    }

    /// `/health` as `main` routes it, with the status `start` gave.
    async fn health(
        state: &AppState,
        status: AudioStatus,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use axum::{body::Body, http::Request, routing::get};
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/health",
                get(crate::handlers::health::health).layer(Extension(status)),
            )
            .with_state(state.clone());
        let request = Request::get("/health").body(Body::empty()).unwrap();
        let response = app.oneshot(request).await.unwrap();
        let code = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        (code, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn health_says_whether_the_audio_grants_were_built_at_start() {
        let state = health_state();
        let mut unsupported = private(&[], &[]);
        unsupported["per_supplier_limit"] = serde_json::json!(2);
        let unsupported = serde_json::to_vec(&unsupported).unwrap();
        let valid = pilot_settings(300);
        type Raw<'a> = Option<&'a [u8]>;
        let cases: [(Raw, Raw, &str); 6] = [
            (Some(&valid), None, "on"),
            (None, None, "off"),
            (None, Some(&unsupported), "off"),
            // Refused settings: expired, malformed, an unsupported PIN limit.
            (Some(&pilot_settings(0)), None, "off"),
            (Some(b"{\"supplier_id\":"), None, "off"),
            (Some(&valid), Some(&unsupported), "off"),
        ];
        for (raw, network, audio) in cases {
            let (code, reply) = health(&state, start(raw, network, &state)).await;
            assert_eq!(code, axum::http::StatusCode::OK);
            // Only the new field; the rest is the reply as before.
            let mut reply = reply.as_object().unwrap().clone();
            assert_eq!(reply.remove("audio"), Some(serde_json::json!(audio)));
            assert_eq!(
                serde_json::Value::Object(reply),
                serde_json::json!({"status":"degraded","devices_connected":0,"gateway_node_id":"test-node"})
            );
        }
    }

    /// A signal reaches every test of this process, so the test reruns
    /// itself, alone, in a child process.
    #[cfg(unix)]
    #[tokio::test]
    async fn health_says_off_once_sigusr1_ends_every_grant() {
        const CHILD: &str = "TEALE_AUDIO_HEALTH_SIGNAL_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").unwrap();
            let name = format!("{module}::health_says_off_once_sigusr1_ends_every_grant");
            let child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .await
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        let state = health_state();
        // The pilot, two Whisper requesters and an explicit Qwen grant.
        let network = serde_json::to_vec(&private(&[], &[0x23])).unwrap();
        let status = start(Some(&pilot_settings(300)), Some(&network), &state);
        assert_eq!(health(&state, status.clone()).await.1["audio"], "on");
        let grants = status.0.clone().unwrap();
        let ended = |signal: &str, task: &str| {
            let pid = std::process::id().to_string();
            let sent = std::process::Command::new("kill")
                .args(["-s", signal, &pid])
                .status()
                .unwrap();
            assert!(sent.success());
            let grant = grants.0.iter().find(|g| g.task == task).unwrap();
            let mut lifetime = grant.lifetime.clone();
            async move {
                let ended = async { while lifetime.changed().await.is_ok() {} };
                tokio::time::timeout(Duration::from_secs(10), ended)
                    .await
                    .expect("audio grants still live");
            }
        };
        // SIGUSR2 ends the Qwen grants alone: voice notes are still on.
        ended("USR2", teale_protocol::audio::QWEN_TASK).await;
        assert_eq!(health(&state, status.clone()).await.1["audio"], "on");
        ended("USR1", teale_protocol::audio::TASK).await;
        let (code, reply) = health(&state, status).await;
        assert_eq!(code, axum::http::StatusCode::OK);
        assert_eq!(reply["audio"], "off");
    }
}
