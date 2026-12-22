// Automatic notes that ask a Qwen Mac first: the shared `qwen_suppliers` list.
// Included in `relay_client::tests::audio_dispatch::qwen_auto`.
use crate::handlers::audio_http::Engine;
// The base64 trait the parent imports under the same name.
use base64::Engine as _;

const AUTO_FIXTURES: &str = include_str!("../../protocol/tests/fixtures/audio_relay_v2_auto.jsonl");
const FALLBACK: &str = "audio qwen window: whisper fallback";
/// Qwen Macs of the shared list: exchange key seeds 41 and 42.
const QWEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const QWEN_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The PIN of `pin_with_routes` (requester 0x33 with grant `routed`, its
/// Whisper primary then `backups`; 0x44 with `ALONE`; the pilot), with
/// `explicit` Qwen suppliers for 0x33, the shared list `shared` (None: no
/// field) and the supplier Macs `members` in the PIN.
#[allow(clippy::too_many_arguments)]
fn auto_pin(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    routed: [u8; 32],
    empty_reasks: Option<u8>,
    backups: &[(&str, u8)],
    explicit: &[(&str, u8)],
    shared: Option<&[(&str, u8)]>,
    members: &[(&str, u8)],
) -> anyhow::Result<(AudioGrants, crate::db::DbPool)> {
    use crate::pins;
    use serde_json::json;
    let scheduler = Arc::new(Scheduler::new(SchedulerConfig::default()));
    let db = crate::db::open_in_memory().unwrap();
    db.lock().execute("INSERT INTO account_wallets (account_user_id,balance_credits,usdc_cents,created_at,updated_at) VALUES ('owner',0,0,1,1)", []).unwrap();
    let pin = pins::create_pin(&db, "synthetic", "owner").unwrap().pin_id;
    let client = "33".repeat(32);
    let other = "44".repeat(32);
    let suppliers = members.iter().map(|(id, seed)| (*id, Some(*seed)));
    let requesters = [(client.as_str(), None), (other.as_str(), None)];
    for (id, seed) in suppliers.chain(requesters) {
        pins::submit_join(&db, &pin, id, id, None).unwrap();
        pins::approve_member(&db, &pin, id, "owner").unwrap();
        if let Some(seed) = seed {
            pins::update_member_endpoints(&db, &pin, id, "[]", "[]", &exchange_key(seed)).unwrap();
        } else {
            pins::update_member(&db, &pin, id, None, Some(false)).unwrap();
        }
    }
    let mut pilot = json!({"supplier_id":PRIMARY,"supplier_public_hex":exchange_key(31),
        "gateway_secret_hex":hex::encode([11;32]),"grant_sha256":hex::encode(PILOT),
        "expires_unix":(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()+300)});
    if let Some(limit) = empty_reasks {
        pilot["empty_reasks"] = json!(limit);
    }
    let pins = |route: &[(&str, u8)]| -> Vec<_> {
        route
            .iter()
            .map(|(id, seed)| json!({"supplier_id":id, "supplier_public_hex":exchange_key(*seed)}))
            .collect()
    };
    let mut private = json!({"pin_id":pin,"requesters":[
        {"device_id":client,"grant_sha256":hex::encode(routed),"fallback_suppliers":pins(backups)},
        {"device_id":other,"grant_sha256":hex::encode(ALONE)}]});
    if !explicit.is_empty() {
        private["qwen_mandarin_requesters"] = json!([{"device_id":client, "grant_sha256":hex::encode(qwen_verifier()), "suppliers":pins(explicit)}]);
    }
    if let Some(shared) = shared {
        private["qwen_suppliers"] = json!(pins(shared));
    }
    let grants = configured_grants(
        &serde_json::to_vec(&pilot).unwrap(),
        Some(&serde_json::to_vec(&private).unwrap()),
        registry,
        &scheduler,
        relay,
        Some(&db),
    )?;
    Ok((grants, db))
}

/// The usual test PIN: the Whisper primary and the one shared Qwen Mac.
fn one_qwen(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    empty_reasks: Option<u8>,
) -> (AudioGrants, crate::db::DbPool) {
    let members = [(PRIMARY, 31), (QWEN, 41)];
    let shared = Some(&[(QWEN, 41)][..]);
    auto_pin(
        registry,
        relay,
        ROUTED,
        empty_reasks,
        &[],
        &[],
        shared,
        &members,
    )
    .unwrap()
}

/// The new app's advert, `["auto","zh"]`, as its registration lists it.
fn advertise_auto(registry: &Registry, node: &str) {
    registry.upsert_device(node.into(), "synthetic".into(), caps(&[]));
    let hello: serde_json::Value =
        serde_json::from_str(AUTO_FIXTURES.lines().next().unwrap()).unwrap();
    let mut advert = hello["audioHello"].clone();
    advert.as_object_mut().unwrap().remove("maxCost");
    registry.audio_registration(
        node,
        &serde_json::json!({"capabilities":{"audioCapabilities":[advert]}}),
    );
}

impl<'a> Peer<'a> {
    /// The next automatic job for `node`, served with the new hello up to
    /// its request, which names the Qwen model and `auto`.
    async fn accept_auto(&mut self, node: &'a str, seed: u8) -> (noise::NoiseSession, String) {
        let mut noise = self.offer_hello(node, seed, AUTO_FIXTURES).await;
        let bytes = noise.decrypt(&self.packet().await).unwrap();
        let Ok(Frame::AudioRequest {
            request_id,
            model,
            language,
            pcm,
        }) = Frame::decode(&bytes, MAX_REQUEST)
        else {
            panic!("missing automatic request")
        };
        assert_eq!(model, teale_protocol::audio::QWEN_MODEL);
        assert_eq!(language, "auto");
        assert!(teale_protocol::audio::valid_pcm(
            STANDARD.decode(pcm).unwrap().len()
        ));
        (noise, request_id)
    }
}

fn answered(
    result: &Result<(Segment, Option<Engine>), HttpFailure>,
    text: &str,
    language: &str,
    engine: Engine,
) -> bool {
    matches!(result, Ok((Segment::Speech { text: t, language: l }, Some(e)))
        if t == text && l == language && *e == engine)
}

/// What a live Mac's discover responses do: keeps `macs` fresh until
/// dropped. The registry's 30-second staleness runs on the wall clock, so
/// without it a real-clock note on a slow box sees its Macs go stale.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn heartbeat(registry: &Arc<Registry>, macs: &'static [&'static str]) -> Heartbeat {
    let registry = registry.clone();
    Heartbeat(tokio::spawn(async move {
        loop {
            for mac in macs {
                registry.upsert_device((*mac).into(), "synthetic".into(), caps(&[]));
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }))
}

#[tokio::test(start_paused = true)]
async fn qwen_answers_in_every_listed_language_and_whisper_is_never_asked() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for code in teale_protocol::audio::QWEN_AUTO_LANGUAGES {
        let (result, ()) = tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), async {
            let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
            wire.reply(&mut noise, &result_json(&id, "Bom dia.", code))
                .await;
            wire.outgoing("relayClose").await;
        });
        assert!(answered(&result, "Bom dia.", code, Engine::Qwen), "{code}");
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    }
    assert!(warnings.take().is_empty());
    assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(QWEN) == 0);
}

#[tokio::test(start_paused = true)]
async fn without_an_advertising_qwen_mac_whisper_answers_after_one_fallback_line() {
    // No advert, the old app's `["zh"]` advert, the new advert withdrawn.
    for advert in ["none", "old", "withdrawn"] {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = one_qwen(&registry, &relay, Some(0));
        advertise(&registry, PRIMARY);
        match advert {
            "old" => advertise_qwen(&registry, QWEN),
            "withdrawn" => {
                advertise_auto(&registry, QWEN);
                registry.update_audio_adverts(
                    QWEN,
                    teale_protocol::audio::Adverts {
                        whisper: false,
                        qwen: true,
                    },
                );
            }
            _ => (),
        }
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        // `answer` fails unless the first relay open goes to the primary.
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).answer(segment(&lifetime)),
            wire.answer(PRIMARY, 31, "Olá.", "pt")
        );
        assert!(answered(&result, "Olá.", "pt", Engine::Whisper), "{advert}");
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert_eq!(warnings.take(), [FALLBACK], "{advert}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Miss {
    Code(ErrorCode),
    Lost,
    Timeout,
    OldHello,
    Language(&'static str),
}

#[tokio::test(start_paused = true)]
async fn every_qwen_failure_asks_whisper_once() {
    let mut cases: Vec<_> = ErrorCode::ALL.into_iter().map(Miss::Code).collect();
    cases.extend([Miss::Lost, Miss::Timeout, Miss::OldHello]);
    // A code outside the table, a language name, und with text, an empty code.
    cases.extend(["he", "English", "und", ""].map(Miss::Language));
    for case in cases {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = one_qwen(&registry, &relay, Some(0));
        advertise(&registry, PRIMARY);
        advertise_auto(&registry, QWEN);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        let start = tokio::time::Instant::now();
        let supplier = async {
            match case {
                Miss::Code(code) => {
                    let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
                    let error =
                        serde_json::json!({"audioError":{"requestId":id,"code":code.as_str()}});
                    wire.reply(&mut noise, &serde_json::to_vec(&error).unwrap())
                        .await;
                    wire.outgoing("relayClose").await;
                }
                Miss::Lost => {
                    for _ in 0..2 {
                        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
                        wire.inbound(IncomingRelayMessage::RelayClose(wire.address()))
                            .await;
                        wire.cancelled(&mut noise, &id).await;
                    }
                }
                Miss::Timeout => {
                    for _ in 0..2 {
                        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
                        wire.cancelled(&mut noise, &id).await;
                    }
                    assert_eq!(start.elapsed(), std::time::Duration::from_secs(30));
                }
                Miss::OldHello => {
                    wire.offer_hello(QWEN, 41, QWEN_FIXTURES).await;
                    wire.outgoing("relayClose").await;
                }
                Miss::Language(code) => {
                    let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
                    wire.reply(&mut noise, &result_json(&id, "Shalom.", code))
                        .await;
                    wire.outgoing("relayClose").await;
                }
            }
            // The Qwen close comes before the Whisper open, and `answer`
            // finds the Whisper session alone.
            wire.answer(PRIMARY, 31, "Olá.", "pt").await;
        };
        let (result, ()) =
            tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), supplier);
        assert!(answered(&result, "Olá.", "pt", Engine::Whisper), "{case:?}");
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        let lines = warnings.take();
        assert_eq!(lines.last().map(String::as_str), Some(FALLBACK), "{case:?}");
        assert_eq!(lines.iter().filter(|l| *l == FALLBACK).count(), 1);
        if matches!(case, Miss::Lost) {
            assert_eq!(lines, [RESENDING, NOT_RESENT, FALLBACK]);
        }
        assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(QWEN) == 0);
    }
}

#[tokio::test(start_paused = true)]
async fn qwen_no_speech_after_its_reasks_skips_the_window_without_whisper() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(1));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let (result, ()) = tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), async {
        // Empty is empty whatever the language says.
        for language in ["und", "pt"] {
            let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
            wire.reply(&mut noise, &result_json(&id, " ", language))
                .await;
            wire.outgoing("relayClose").await;
        }
    });
    assert!(matches!(
        result,
        Ok((Segment::NoSpeech, Some(Engine::Qwen)))
    ));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert_eq!(warnings.take(), [REASK]);
}

#[tokio::test(start_paused = true)]
async fn a_caller_gone_during_the_qwen_step_sends_nothing_to_whisper() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let (result, ()) = tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        live.send(()).unwrap();
        wire.cancelled(&mut noise, &id).await;
    });
    assert!(matches!(result, Err(HttpFailure::Denied)));
    tokio::time::sleep(WINDOW_TIMEOUT).await;
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_requester_paired_with_no_qwen_mac_gets_whisper_only() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    // The shared Mac is not in the requesters' PIN.
    let shared = Some(&[(QWEN, 41)][..]);
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[],
        shared,
        &[(PRIMARY, 31)],
    )
    .unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    for verifier in [ROUTED, ALONE] {
        let (result, ()) = tokio::join!(
            route(&grants, verifier).answer(segment(&lifetime)),
            wire.answer(PRIMARY, 31, "Olá.", "pt")
        );
        assert!(answered(&result, "Olá.", "pt", Engine::Whisper));
        assert_eq!(warnings.take(), [FALLBACK]);
    }
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_pilot_never_asks_qwen() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let (result, ()) = tokio::join!(
        route(&grants, PILOT).answer(segment(&lifetime)),
        wire.answer(PRIMARY, 31, "Olá.", "pt")
    );
    assert!(matches!(result, Ok((Segment::Speech { .. }, None))));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn whisper_requests_keep_todays_bytes_with_and_without_the_list() {
    let pcm = [42, 12, 7, 1];
    for shared in [None, Some(&[][..]), Some(&[(QWEN, 41)][..])] {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let members = [(PRIMARY, 31), (QWEN, 41)];
        let (grants, _db) = auto_pin(
            &registry,
            &relay,
            ROUTED,
            Some(0),
            &[],
            &[],
            shared,
            &members,
        )
        .unwrap();
        advertise(&registry, PRIMARY);
        let (_live, lifetime) = watch::channel(());
        let mut wire = Peer::new(&registry, &relay, out);
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).transcribe(AdmittedPcm {
                pcm: &pcm,
                ..segment(&lifetime)
            }),
            async {
                let mut noise = wire.offer(PRIMARY, 31).await;
                let bytes = noise.decrypt(&wire.packet().await).unwrap();
                let Ok(Frame::AudioRequest { request_id, .. }) = Frame::decode(&bytes, MAX_REQUEST)
                else {
                    panic!("missing Whisper request")
                };
                // The v1 fixture's request, this id and PCM.
                let expected = FIXTURES
                    .lines()
                    .nth(1)
                    .unwrap()
                    .replace("00000000-0000-4000-8000-000000000001", &request_id)
                    .replace("AAA=", &STANDARD.encode(pcm));
                assert_eq!(String::from_utf8(bytes).unwrap(), expected);
                wire.reply(&mut noise, &result_json(&request_id, "Olá.", "pt"))
                    .await;
                wire.outgoing("relayClose").await;
            }
        );
        assert!(speech(&result, "Olá.", "pt"));
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        let fallback = shared.is_some_and(|list| !list.is_empty());
        assert_eq!(warnings.take().len(), usize::from(fallback));
    }
}

#[tokio::test(start_paused = true)]
async fn a_whisper_route_whose_primary_advertises_only_qwen_never_sends_it_whisper() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    // The primary also stands in the shared list, with its own key.
    let shared = Some(&[(PRIMARY, 31)][..]);
    let members = [(PRIMARY, 31), (BACKUP, 22)];
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[(BACKUP, 22)],
        &[],
        shared,
        &members,
    )
    .unwrap();
    advertise_auto(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let busy = |id: &str| {
        serde_json::to_vec(&serde_json::json!({"audioError":{"requestId":id,"code":"busy"}}))
            .unwrap()
    };
    // The Qwen step reaches it; the Whisper route moves on to the backup.
    let (result, ()) = tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), async {
        let (mut noise, id) = wire.accept_auto(PRIMARY, 31).await;
        wire.reply(&mut noise, &busy(&id)).await;
        wire.outgoing("relayClose").await;
        wire.answer(BACKUP, 22, "Olá.", "pt").await;
    });
    assert!(answered(&result, "Olá.", "pt", Engine::Whisper));
    // Without a backup the Whisper route ends unavailable.
    let (result, ()) = tokio::join!(route(&grants, ALONE).answer(segment(&lifetime)), async {
        let (mut noise, id) = wire.accept_auto(PRIMARY, 31).await;
        wire.reply(&mut noise, &busy(&id)).await;
        wire.outgoing("relayClose").await;
    });
    assert!(matches!(result, Err(HttpFailure::Unavailable)));
    tokio::time::sleep(WINDOW_TIMEOUT).await;
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn explicit_and_automatic_qwen_sessions_share_one_cap() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    // One entry in each Qwen list: the Qwen cap is one session.
    let members = [(PRIMARY, 31), (QWEN, 41), (QWEN_2, 42)];
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[(QWEN_2, 42)],
        Some(&[(QWEN, 41)]),
        &members,
    )
    .unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    advertise_qwen(&registry, QWEN_2);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let automatic = || route(&grants, ROUTED).answer(segment(&lifetime));
    let explicit = || route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime));
    // An explicit window holds the Qwen session: the automatic one waits for
    // the cap, then takes its own Qwen Mac.
    let (held, other) = tokio::join!(explicit(), async {
        let (mut channel, id) = wire.accept_qwen(QWEN_2, 42).await;
        let mut other = Box::pin(automatic());
        assert!(futures_util::poll!(&mut other).is_pending());
        assert_eq!(relay.audio.lock().len(), 1);
        wire.reply(&mut channel, &result_json(&id, "你好。", "zh"))
            .await;
        wire.outgoing("relayClose").await;
        let (other, ()) = tokio::join!(other, async {
            let (mut next, next_id) = wire.accept_auto(QWEN, 41).await;
            assert_eq!(relay.audio.lock().len(), 1);
            wire.reply(&mut next, &result_json(&next_id, "Olá.", "pt"))
                .await;
            wire.outgoing("relayClose").await;
        });
        other
    });
    assert!(speech(&held, "你好。", "zh"));
    assert!(answered(&other, "Olá.", "pt", Engine::Qwen));
    assert!(warnings.take().is_empty());
    // The reverse: an automatic window holds it, the explicit one waits.
    let (held, other) = tokio::join!(automatic(), async {
        let (mut channel, id) = wire.accept_auto(QWEN, 41).await;
        let mut other = Box::pin(explicit());
        assert!(futures_util::poll!(&mut other).is_pending());
        assert_eq!(relay.audio.lock().len(), 1);
        wire.reply(&mut channel, &result_json(&id, "Bom dia.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
        let (other, ()) = tokio::join!(other, async {
            let (mut next, next_id) = wire.accept_qwen(QWEN_2, 42).await;
            assert_eq!(relay.audio.lock().len(), 1);
            wire.reply(&mut next, &result_json(&next_id, "你好。", "zh"))
                .await;
            wire.outgoing("relayClose").await;
        });
        other
    });
    assert!(answered(&held, "Bom dia.", "pt", Engine::Qwen));
    assert!(speech(&other, "你好。", "zh"));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}

/// A three-window note through HTTP: a Qwen window, a fallback window, a
/// Qwen window, then Qwen hears nothing. Real clock (the decoder runs).
#[tokio::test]
async fn a_mixed_note_keeps_its_order_and_joins_by_script() {
    use crate::handlers::audio_http::{post_long_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use sha2::{Digest, Sha256};
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    let members = [(PRIMARY, 31), (QWEN, 41)];
    let shared = Some(&[(QWEN, 41)][..]);
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        verifier,
        Some(0),
        &[],
        &[],
        shared,
        &members,
    )
    .unwrap();
    let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let _beat = heartbeat(&registry, &[PRIMARY, QWEN]);
    let (mut macs, _split) = judge::split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [wire, whisper] = &mut macs;
    // The pinned long note has eight speech windows.
    let windows = [
        Some(("Bom dia.", "pt")),
        None,
        Some(("你好。", "zh")),
        Some(("再见。", "zh")),
        Some(("ok", "en")),
        Some(("你好", "zh")),
        Some(("", "und")),
        Some(("Até logo.", "pt")),
    ];
    let (note, ()) = tokio::join!(post_long_note(grant), async {
        for (index, window) in windows.into_iter().enumerate() {
            if index == 0 {
                // Also asked at Whisper, whose `pt` lets Qwen answer the note.
                let (text, language) = window.unwrap();
                tokio::join!(
                    wire.qwen_says(text, language),
                    whisper.whisper_says(text, language)
                );
                continue;
            }
            let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
            let Some((text, language)) = window else {
                let busy = serde_json::json!({"audioError":{"requestId":id,"code":"busy"}});
                wire.reply(&mut noise, &serde_json::to_vec(&busy).unwrap())
                    .await;
                wire.outgoing("relayClose").await;
                whisper.answer(PRIMARY, 31, "Tudo bem?", "pt").await;
                continue;
            };
            wire.reply(&mut noise, &result_json(&id, text, language))
                .await;
            wire.outgoing("relayClose").await;
        }
    });
    assert_eq!(note.0, StatusCode::OK);
    let keys: Vec<_> = note.1.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["cost", "language", "status", "text"]);
    assert_eq!(
        note.1,
        serde_json::json!({"status":"ok","text":"Bom dia. Tudo bem?你好。再见。ok你好Até logo.","language":"pt","cost":0})
    );
    judge::quiet(&mut macs, &relay, &registry).await;
    let notes: Vec<_> = lines
        .take()
        .into_iter()
        .filter(|l| l.starts_with("audio note") || l.starts_with("audio qwen"))
        .collect();
    assert_eq!(notes, [FALLBACK, "audio note: mixed"]);
}

/// Every log line's message, in order.
#[derive(Clone, Default)]
struct Lines(Arc<std::sync::Mutex<Vec<String>>>);

impl Lines {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn each_answered_note_names_its_engines() {
    use crate::handlers::audio_http::{post_short_note, TEST_TOKEN};
    use sha2::{Digest, Sha256};
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    let members = [(PRIMARY, 31), (QWEN, 41)];
    let shared = Some(&[(QWEN, 41)][..]);
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        verifier,
        Some(0),
        &[],
        &[],
        shared,
        &members,
    )
    .unwrap();
    let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let _beat = heartbeat(&registry, &[PRIMARY, QWEN]);
    let (mut macs, _split) = judge::split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [wire, whisper] = &mut macs;
    let notes = |lines: Vec<String>| -> Vec<String> {
        lines
            .into_iter()
            .filter(|l| l.starts_with("audio note") || l.starts_with("audio qwen"))
            .collect()
    };
    // Each note's one window is also asked at Whisper.
    let (note, ()) = tokio::join!(post_short_note(grant), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        wire.reply(&mut noise, &result_json(&id, "Olá.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
        whisper.whisper_says("Olá.", "pt").await;
    });
    assert_eq!(note.1["text"], "Olá.");
    assert_eq!(notes(lines.take()), ["audio note: qwen"]);
    let (note, ()) = tokio::join!(post_short_note(grant), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        wire.reply(&mut noise, &result_json(&id, "Olá.", "xx"))
            .await;
        wire.outgoing("relayClose").await;
        whisper.whisper_says("Olá.", "pt").await;
    });
    assert_eq!(note.1["text"], "Olá.");
    assert_eq!(notes(lines.take()), [FALLBACK, "audio note: whisper"]);
    // No speech: no note line.
    let (note, ()) = tokio::join!(post_short_note(grant), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        wire.reply(&mut noise, &result_json(&id, "", "und")).await;
        wire.outgoing("relayClose").await;
        whisper.whisper_says("", "pt").await;
    });
    assert_eq!(note.1["status"], "no_speech");
    assert!(notes(lines.take()).is_empty());
    judge::quiet(&mut macs, &relay, &registry).await;
    // Every note slot and supplier slot is given back, the fallback's too.
    let slots = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        grant.slot.acquire_many(2),
    );
    drop(slots.await.expect("a note slot was kept").unwrap());
    assert!(registry.in_flight(PRIMARY) == 0 && registry.in_flight(QWEN) == 0);
}

/// A signal reaches every test of this process, so the test reruns itself,
/// alone, in a child process.
#[cfg(unix)]
#[tokio::test]
async fn after_sigusr2_automatic_windows_go_to_whisper_only() {
    use crate::handlers::audio_http::{post_long_note, post_qwen_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    const CHILD: &str = "TEALE_AUDIO_AUTO_SIGNAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::after_sigusr2_automatic_windows_go_to_whisper_only");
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
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let members = [(PRIMARY, 31), (BACKUP, 22), (QWEN, 41)];
    let routed = Sha256::digest(TEST_TOKEN).into();
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        routed,
        Some(0),
        &[],
        &[(BACKUP, 22)],
        Some(&[(QWEN, 41)]),
        &members,
    )
    .unwrap();
    let explicit = grants
        .0
        .iter()
        .find(|g| g.verifier == qwen_verifier())
        .unwrap();
    advertise(&registry, PRIMARY);
    advertise_qwen(&registry, BACKUP);
    advertise_auto(&registry, QWEN);
    let _beat = heartbeat(&registry, &[PRIMARY, BACKUP, QWEN]);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    // A window already at the Qwen Mac when SIGUSR2 arrives may finish.
    let (result, ()) = tokio::join!(route(&grants, routed).answer(segment(&lifetime)), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        let pid = std::process::id().to_string();
        let sent = std::process::Command::new("kill")
            .args(["-s", "USR2", &pid])
            .status()
            .unwrap();
        assert!(sent.success());
        let mut ended = explicit.lifetime.clone();
        let ended = async { while ended.changed().await.is_ok() {} };
        tokio::time::timeout(std::time::Duration::from_secs(10), ended)
            .await
            .expect("Qwen grants still live");
        wire.reply(&mut noise, &result_json(&id, "Bom dia.", "pt"))
            .await;
        wire.outgoing("relayClose").await;
    });
    assert!(answered(&result, "Bom dia.", "pt", Engine::Qwen));
    // From then on: Whisper only, with no fallback line; the explicit grant is denied.
    let (result, ()) = tokio::join!(
        route(&grants, routed).answer(segment(&lifetime)),
        wire.answer(PRIMARY, 31, "Olá.", "pt")
    );
    assert!(answered(&result, "Olá.", "pt", Engine::Whisper));
    assert_eq!(
        post_qwen_note(&grants, false).await,
        (StatusCode::FORBIDDEN, json!({"error":"denied"}))
    );
    // The list, not the switch, decides the join and the note line.
    let grant = grants.0.iter().find(|g| g.verifier == routed).unwrap();
    lines.take();
    let (note, ()) = tokio::join!(post_long_note(grant), whisper_long_note(&mut wire));
    assert_eq!(note.1["text"], "你好。再见。");
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert_eq!(notes(lines.take()), ["audio note: whisper"]);
}

fn notes(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .filter(|l| l.starts_with("audio note") || l.starts_with("audio qwen"))
        .collect()
}

/// Whisper answers the pinned long note's eight windows: two Chinese
/// windows, then no speech.
async fn whisper_long_note(wire: &mut Peer<'_>) {
    for (index, text) in ["你好。", "再见。"].into_iter().chain([""; 6]).enumerate() {
        let (mut noise, id) = wire.accept(PRIMARY, 31).await;
        let language = if index < 2 { "zh" } else { "pt" };
        wire.reply(&mut noise, &result_json(&id, text, language))
            .await;
        wire.outgoing("relayClose").await;
    }
}

#[tokio::test]
async fn without_a_shared_list_a_chinese_note_keeps_its_space_and_no_note_line() {
    use crate::handlers::audio_http::{post_long_note, TEST_TOKEN};
    use sha2::{Digest, Sha256};
    for shared in [None, Some(&[][..])] {
        let lines = Lines::default();
        let _log = tracing::subscriber::set_default(lines.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let verifier = Sha256::digest(TEST_TOKEN).into();
        let members = [(PRIMARY, 31), (QWEN, 41)];
        let (grants, _db) = auto_pin(
            &registry,
            &relay,
            verifier,
            Some(0),
            &[],
            &[],
            shared,
            &members,
        )
        .unwrap();
        let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
        advertise(&registry, PRIMARY);
        advertise_auto(&registry, QWEN);
        let _beat = heartbeat(&registry, &[PRIMARY, QWEN]);
        let mut wire = Peer::new(&registry, &relay, out);
        let (note, ()) = tokio::join!(post_long_note(grant), whisper_long_note(&mut wire));
        assert_eq!(
            note.1,
            serde_json::json!({"status":"ok","text":"你好。 再见。","language":"zh","cost":0})
        );
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert!(notes(lines.take()).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_qwen_reask_that_fails_before_its_send_keeps_the_empty_answer() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(1));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let (result, ()) = tokio::join!(route(&grants, ROUTED).answer(segment(&lifetime)), async {
        let (mut noise, id) = wire.accept_auto(QWEN, 41).await;
        wire.reply(&mut noise, &result_json(&id, "", "und")).await;
        wire.outgoing("relayClose").await;
        // The re-ask's session refuses the old hello before any audio is sent.
        wire.offer_hello(QWEN, 41, QWEN_FIXTURES).await;
        wire.outgoing("relayClose").await;
    });
    // Qwen's empty answer stands: no speech, and Whisper is not asked.
    assert!(matches!(
        result,
        Ok((Segment::NoSpeech, Some(Engine::Qwen)))
    ));
    tokio::time::sleep(WINDOW_TIMEOUT).await;
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert!(!warnings.take().iter().any(|l| l == FALLBACK));
}

/// The explicit route against a Mac with the new advert and hello: the
/// same request (`zh`) and result as against the old app.
#[tokio::test(start_paused = true)]
async fn the_explicit_route_serves_a_mac_with_the_new_advert() {
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let members = [(PRIMARY, 31), (QWEN, 41)];
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[(QWEN, 41)],
        Some(&[(QWEN, 41)]),
        &members,
    )
    .unwrap();
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let mut wire = Peer::new(&registry, &relay, out);
    let (result, ()) = tokio::join!(
        route(&grants, qwen_verifier()).transcribe(qwen_segment(&lifetime)),
        async {
            let mut noise = wire.offer_hello(QWEN, 41, AUTO_FIXTURES).await;
            let bytes = noise.decrypt(&wire.packet().await).unwrap();
            let Ok(Frame::AudioRequest {
                request_id,
                model,
                language,
                ..
            }) = Frame::decode(&bytes, MAX_REQUEST)
            else {
                panic!("missing explicit request")
            };
            assert_eq!(
                (model.as_str(), language.as_str()),
                (teale_protocol::audio::QWEN_MODEL, "zh")
            );
            wire.reply(&mut noise, &result_json(&request_id, "你好。", "zh"))
                .await;
            wire.outgoing("relayClose").await;
        }
    );
    assert!(speech(&result, "你好。", "zh"));
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
}
