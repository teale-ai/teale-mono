// Turns at the Macs: a window that meets a Mac in another window's session
// waits for its turn, first come, first served. Included in
// `relay_client::tests::audio_dispatch::qwen_auto::judge::turns`.
use crate::handlers::audio_relay::pool::TURN_WAIT;
use futures_util::future::join_all;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

const WAITED: &str = "audio note: waited for a Mac";
const NO_TURN: &str = "audio window: no turn";

impl<'a> Peer<'a> {
    /// This Mac's next job, served up to its request: the request id and the
    /// first byte of its PCM, which names the window.
    async fn take_job(&mut self, auto: bool) -> (noise::NoiseSession, String, u8) {
        let target = self.target;
        let hello = if auto { AUTO_FIXTURES } else { FIXTURES };
        let mut noise = self.offer_hello(target, seed(target), hello).await;
        let bytes = noise.decrypt(&self.packet().await).unwrap();
        let Ok(Frame::AudioRequest {
            request_id, pcm, ..
        }) = Frame::decode(&bytes, MAX_REQUEST)
        else {
            panic!("expected audio request")
        };
        (noise, request_id, STANDARD.decode(pcm).unwrap()[0])
    }

    /// Serves `jobs` jobs one after the other, each answered `taking` after
    /// it arrives with `"note N."` for window N, in `pt`. The Mac asserts
    /// that it never holds two sessions. Returns the windows in the order
    /// they came.
    async fn serve(&mut self, auto: bool, jobs: usize, taking: Duration) -> Vec<u8> {
        let mut order = Vec::new();
        for _ in 0..jobs {
            let (mut noise, id, window) = self.take_job(auto).await;
            assert_eq!(
                self.registry.in_flight(self.target),
                1,
                "two sessions at a Mac"
            );
            tokio::time::sleep(taking).await;
            assert_eq!(
                self.registry.in_flight(self.target),
                1,
                "two sessions at a Mac"
            );
            let text = format!("note {window}.");
            self.reply(&mut noise, &result_json(&id, &text, "pt")).await;
            self.outgoing("relayClose").await;
            order.push(window);
        }
        order
    }
}

/// A window whose PCM starts with byte `n`.
fn window<'a>(pcm: &'a [u8; 2], lifetime: &watch::Receiver<()>) -> AdmittedPcm<'a> {
    AdmittedPcm {
        pcm,
        ..segment(lifetime)
    }
}

fn hand_pool(registry: &Arc<Registry>, relay: &RelayHandle) -> Arc<Pool> {
    Arc::new(Pool {
        registry: registry.clone(),
        scheduler: Arc::new(Scheduler::new(SchedulerConfig::default())),
        relay: relay.clone(),
        identity: StaticSecret::from([11; 32]),
        empty_reasks: 0,
        turns: Default::default(),
    })
}

/// A route of `pool` over `macs` in order, as the settings size it: one
/// session per Mac, `total` sessions of its service. `paired`: whether the
/// requester's pairs with them are active.
fn hand_route(
    pool: &Arc<Pool>,
    service: Service,
    macs: &[&str],
    total: usize,
    paired: &Arc<AtomicBool>,
) -> Route {
    let paired = paired.clone();
    Route {
        service,
        limits: Limits {
            per_supplier: 1,
            total,
        },
        pool: pool.clone(),
        suppliers: macs
            .iter()
            .map(|mac| Supplier {
                id: (*mac).into(),
                key: PublicKey::from(&StaticSecret::from([seed(mac); 32])),
            })
            .collect(),
        eligible: Arc::new(move |_: &Supplier| paired.load(Ordering::SeqCst)),
    }
}

/// 25 notes sent at once, one Mac of each engine, each Mac taking three
/// seconds a job: every note is judged on its window and answered by Qwen,
/// none refused. Each Mac holds one session at a time and takes the notes
/// in the order they came, though the last waits about 72 seconds: more
/// than both windows' limits, which count from the turn.
#[tokio::test(start_paused = true)]
async fn twenty_five_notes_at_once_on_one_mac_of_each_are_all_answered_in_turn() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let pcm: Vec<[u8; 2]> = (0..25).map(|n| [n, 0]).collect();
    let notes: Vec<_> = (0..25).map(|_| watch::channel(())).collect();
    let mut verdicts = [Verdict::default(); 25];
    let start = Instant::now();
    let asks = verdicts
        .iter_mut()
        .zip(&pcm)
        .zip(&notes)
        .map(|((verdict, pcm), (_, lifetime))| peer.judged(window(pcm, lifetime), verdict));
    let taking = Duration::from_secs(3);
    let (results, qwen_order, whisper_order) = tokio::join!(
        join_all(asks),
        qwen.serve(true, 25, taking),
        whisper.serve(false, 25, taking)
    );
    for (n, result) in results.iter().enumerate() {
        assert!(
            answered(result, &format!("note {n}."), "pt", Engine::Qwen),
            "note {n}"
        );
    }
    assert!(verdicts.iter().all(|v| *v == Verdict::QwenAllowed));
    let arrival: Vec<u8> = (0..25).collect();
    assert_eq!((qwen_order, whisper_order), (arrival.clone(), arrival));
    assert_eq!(start.elapsed(), taking * 25);
    quiet(&mut macs, &relay, &registry).await;
    // One line for each note that waited, none for the first; no warning.
    let lines = lines.take();
    assert_eq!(audio_lines(&lines), vec![WAITED; 24]);
}

/// A long note's later windows take their turns behind the short notes
/// that came while its first window was asked: the short ones are not held
/// behind it.
#[tokio::test(start_paused = true)]
async fn a_long_note_does_not_hold_short_ones_behind_it() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    // Window 0 of the long note is byte 100, its later windows 101 and 102.
    let long: Vec<[u8; 2]> = (100..103).map(|n| [n, 0]).collect();
    let short: Vec<[u8; 2]> = (0..24).map(|n| [n, 0]).collect();
    let (_long_note, long_lifetime) = watch::channel(());
    let notes: Vec<_> = (0..24).map(|_| watch::channel(())).collect();
    let mut verdicts = [Verdict::default(); 24];
    let long_note = async {
        let mut verdict = Verdict::default();
        let mut results = Vec::new();
        for pcm in &long {
            results.push(peer.judged(window(pcm, &long_lifetime), &mut verdict).await);
        }
        (results, verdict)
    };
    let short_notes = async {
        // They come while the long note's first window is asked.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let asks = verdicts
            .iter_mut()
            .zip(&short)
            .zip(&notes)
            .map(|((verdict, pcm), (_, lifetime))| peer.judged(window(pcm, lifetime), verdict));
        join_all(asks).await
    };
    let taking = Duration::from_secs(1);
    let ((long_results, long_verdict), short_results, qwen_order, whisper_order) = tokio::join!(
        long_note,
        short_notes,
        qwen.serve(true, 27, taking),
        whisper.serve(false, 25, taking)
    );
    for (n, result) in short_results.iter().enumerate() {
        assert!(
            answered(result, &format!("note {n}."), "pt", Engine::Qwen),
            "note {n}"
        );
    }
    for (n, result) in long_results.iter().enumerate() {
        let text = format!("note {}.", 100 + n);
        assert!(answered(result, &text, "pt", Engine::Qwen), "window {n}");
    }
    assert_eq!(long_verdict, Verdict::QwenAllowed);
    let shorts = (0..24).collect::<Vec<u8>>();
    // Qwen: the long note's first window, the 24 short ones, then its other two.
    let expected: Vec<u8> = [100]
        .into_iter()
        .chain(shorts.clone())
        .chain([101, 102])
        .collect();
    assert_eq!(qwen_order, expected);
    // Whisper judges each note's first window only.
    let expected: Vec<u8> = [100].into_iter().chain(shorts).collect();
    assert_eq!(whisper_order, expected);
    quiet(&mut macs, &relay, &registry).await;
    // Every note waited, the long one too (for its later windows), and each
    // says so once.
    assert_eq!(audio_lines(&lines.take()), vec![WAITED; 25]);
}

/// A window waits 120 seconds for its turn, no longer. Then a Whisper
/// window fails as at a busy Mac, and a judged note's Qwen ask gives way to
/// Whisper, as at a busy Qwen Mac.
#[tokio::test(start_paused = true)]
async fn a_window_waits_at_most_120_seconds_for_its_turn() {
    assert_eq!(TURN_WAIT, Duration::from_secs(120));
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let pool = hand_pool(&registry, &relay);
    let paired = Arc::new(AtomicBool::new(true));
    let whisper_route = hand_route(&pool, Service::Whisper, &[PRIMARY], 1, &paired);
    let (_live, lifetime) = watch::channel(());
    let held = pool
        .turns
        .take(PRIMARY, Service::Whisper, whisper_route.limits);
    let start = Instant::now();
    let mut ask = Box::pin(whisper_route.transcribe(segment(&lifetime)));
    assert!(futures_util::poll!(&mut ask).is_pending());
    tokio::time::sleep(TURN_WAIT - Duration::from_secs(1)).await;
    assert!(futures_util::poll!(&mut ask).is_pending());
    assert!(matches!(ask.await, Err(HttpFailure::Unavailable)));
    assert_eq!(start.elapsed(), TURN_WAIT);
    assert_eq!(audio_lines(&lines.take()), [WAITED, NO_TURN]);
    drop(held);
    quiet(&mut macs, &relay, &registry).await;

    let (_switch, open) = watch::channel(());
    let peer = by_hand(&registry, &relay, open, &[PRIMARY]);
    let held = peer
        .qwen
        .pool
        .turns
        .take(QWEN, Service::QwenAuto, peer.qwen.limits);
    let [_, whisper] = &mut macs;
    let (_live, lifetime) = watch::channel(());
    let start = Instant::now();
    let (result, ()) = tokio::join!(peer.answer(segment(&lifetime)), async {
        tokio::time::sleep(TURN_WAIT - Duration::from_secs(10)).await;
        whisper.whisper_says("Olá.", "pt").await;
    });
    assert!(answered(&result, "Olá.", "pt", Engine::Whisper));
    assert_eq!(start.elapsed(), TURN_WAIT);
    assert_eq!(audio_lines(&lines.take()), [WAITED, NO_TURN, FALLBACK]);
    drop(held);
    quiet(&mut macs, &relay, &registry).await;
}

/// A window in line leaves it for every reason a window ends: its caller
/// gone, its future dropped (the note's deadline, a revoked grant, or a Qwen
/// ask the judge gave up), or its pair with the Mac ended. It sends nothing,
/// and the next turn goes to the window behind it.
#[tokio::test(start_paused = true)]
async fn a_window_that_leaves_the_line_never_takes_a_turn() {
    for leave in ["caller gone", "dropped", "pair ended"] {
        let lines = Lines::default();
        let _log = tracing::subscriber::set_default(lines.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        advertise(&registry, PRIMARY);
        let mut wire = Peer::new(&registry, &relay, out);
        let pool = hand_pool(&registry, &relay);
        let leaving_pair = Arc::new(AtomicBool::new(true));
        let staying_pair = Arc::new(AtomicBool::new(true));
        let leaving_route = hand_route(&pool, Service::Whisper, &[PRIMARY], 1, &leaving_pair);
        let staying_route = hand_route(&pool, Service::Whisper, &[PRIMARY], 1, &staying_pair);
        let held = pool
            .turns
            .take(PRIMARY, Service::Whisper, staying_route.limits);
        let (gone, leaving) = watch::channel(());
        let (_live, staying) = watch::channel(());
        let mut first = Box::pin(leaving_route.transcribe(segment(&leaving)));
        assert!(futures_util::poll!(&mut first).is_pending());
        let mut second = Box::pin(staying_route.transcribe(segment(&staying)));
        assert!(futures_util::poll!(&mut second).is_pending());
        let start = Instant::now();
        match leave {
            "caller gone" => {
                gone.send(()).unwrap();
                assert!(matches!(first.await, Err(HttpFailure::Denied)));
                assert_eq!(start.elapsed(), Duration::ZERO);
            }
            "dropped" => drop(first),
            _ => {
                leaving_pair.store(false, Ordering::SeqCst);
                assert!(matches!(first.await, Err(HttpFailure::Denied)));
                assert!(start.elapsed() <= Duration::from_secs(1));
            }
        }
        assert!(futures_util::poll!(&mut second).is_pending());
        // The turn goes to the window behind, at once.
        drop(held);
        let start = Instant::now();
        let (result, ()) = tokio::join!(second, wire.answer(PRIMARY, 31, "Olá.", "pt"));
        assert!(speech(&result, "Olá.", "pt"), "{leave}");
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
        assert_eq!(registry.in_flight(PRIMARY), 0);
        assert_eq!(audio_lines(&lines.take()), [WAITED, WAITED], "{leave}");
    }
}

/// A Qwen ask in line when Whisper names a language Qwen does not know
/// leaves the line: Qwen never hears of the note.
#[tokio::test(start_paused = true)]
async fn a_qwen_ask_in_line_leaves_it_when_whisper_sends_the_note_to_whisper() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [_, whisper] = &mut macs;
    let (_switch, open) = watch::channel(());
    let peer = by_hand(&registry, &relay, open, &[PRIMARY]);
    let held = peer
        .qwen
        .pool
        .turns
        .take(QWEN, Service::QwenAuto, peer.qwen.limits);
    let (_live, lifetime) = watch::channel(());
    let mut verdict = Verdict::default();
    let (result, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut verdict),
        whisper.whisper_says("שלום.", "he")
    );
    assert!(answered(&result, "שלום.", "he", Engine::Whisper));
    assert_eq!(verdict, Verdict::WhisperOnly);
    drop(held);
    quiet(&mut macs, &relay, &registry).await;
    assert_eq!(audio_lines(&lines.take()), [WAITED, WHISPER_ONLY]);
}

/// With several Macs a window takes the first in route order whose turn is
/// free; when none is, the first that becomes free, whichever it is.
#[tokio::test(start_paused = true)]
async fn a_window_takes_the_first_free_mac_in_route_order_else_the_first_to_be_free() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (mut macs, _split) = split(&registry, &relay, out, [PRIMARY, BACKUP]);
    let pool = hand_pool(&registry, &relay);
    let paired = Arc::new(AtomicBool::new(true));
    let route = hand_route(&pool, Service::Whisper, &[PRIMARY, BACKUP], 2, &paired);
    let (_live, lifetime) = watch::channel(());
    let take = |mac| {
        pool.turns
            .take(mac, Service::Whisper, route.limits)
            .unwrap()
    };
    // The primary in another window's turn: the backup at once.
    let held = take(PRIMARY);
    let [_, backup] = &mut macs;
    let (result, ()) = tokio::join!(
        route.transcribe(segment(&lifetime)),
        backup.whisper_says("Olá.", "pt")
    );
    assert!(speech(&result, "Olá.", "pt"));
    drop(held);
    assert!(audio_lines(&lines.take()).is_empty());
    // Both in turns: the first that is given back.
    for first_free in [BACKUP, PRIMARY] {
        let mut held = [Some(take(PRIMARY)), Some(take(BACKUP))];
        let mut ask = Box::pin(route.transcribe(segment(&lifetime)));
        assert!(futures_util::poll!(&mut ask).is_pending());
        tokio::time::sleep(Duration::from_secs(5)).await;
        let freed = usize::from(first_free == BACKUP);
        held[freed] = None;
        let (result, ()) = tokio::join!(ask, macs[freed].whisper_says("Olá.", "pt"));
        assert!(speech(&result, "Olá.", "pt"), "{first_free}");
        drop(held);
        quiet(&mut macs, &relay, &registry).await;
    }
    assert_eq!(audio_lines(&lines.take()), [WAITED]);
}

/// A window never holds one Mac's turn while it waits for another's: after
/// the backup's `busy` reply it waits for the primary without the backup's
/// turn, which another window takes at once.
#[tokio::test(start_paused = true)]
async fn a_window_gives_its_turn_back_before_it_waits_for_another() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    let (mut macs, _split) = split(&registry, &relay, out, [PRIMARY, BACKUP]);
    let pool = hand_pool(&registry, &relay);
    let paired = Arc::new(AtomicBool::new(true));
    let both = hand_route(&pool, Service::Whisper, &[PRIMARY, BACKUP], 2, &paired);
    let backup_only = hand_route(&pool, Service::Whisper, &[BACKUP], 2, &paired);
    let held = pool.turns.take(PRIMARY, Service::Whisper, both.limits);
    let (_first, first_note) = watch::channel(());
    let (_second, second_note) = watch::channel(());
    let [primary, backup] = &mut macs;
    let mut first = Box::pin(both.transcribe(segment(&first_note)));
    tokio::select! {
        biased;
        _ = &mut first => panic!("the window ended"),
        () = backup.refuses(false, "busy") => {}
    }
    assert!(futures_util::poll!(&mut first).is_pending());
    let start = Instant::now();
    let (second, ()) = tokio::join!(
        backup_only.transcribe(segment(&second_note)),
        backup.whisper_says("Olá.", "pt")
    );
    assert!(speech(&second, "Olá.", "pt"));
    assert_eq!(start.elapsed(), Duration::ZERO);
    drop(held);
    let (first, ()) = tokio::join!(first, primary.whisper_says("Bom dia.", "pt"));
    assert!(speech(&first, "Bom dia.", "pt"));
    quiet(&mut macs, &relay, &registry).await;
    let lines = lines.take();
    assert_eq!(
        audio_lines(&lines),
        ["audio job refused by supplier", WAITED]
    );
}

/// What skips a Mac at once still does while another window holds its
/// turn: no advert, or no load room by the Mac's own check.
#[tokio::test(start_paused = true)]
async fn a_mac_that_its_own_checks_skip_is_not_waited_for() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, mut out) = relay_with_outbox(&Default::default());
    let pool = hand_pool(&registry, &relay);
    let paired = Arc::new(AtomicBool::new(true));
    let route = hand_route(&pool, Service::Whisper, &[PRIMARY], 1, &paired);
    let (_live, lifetime) = watch::channel(());
    let held = pool.turns.take(PRIMARY, Service::Whisper, route.limits);
    for skipped in ["withdrawn", "no load room"] {
        advertise(&registry, PRIMARY);
        let depth = SchedulerConfig::default().max_queue_depth;
        match skipped {
            "withdrawn" => registry.audio_heartbeat(PRIMARY, false),
            _ => (0..depth).for_each(|_| assert!(registry.admit(PRIMARY, false, None))),
        }
        let start = Instant::now();
        let result = route.transcribe(segment(&lifetime)).await;
        assert!(matches!(result, Err(HttpFailure::Unavailable)), "{skipped}");
        assert_eq!(start.elapsed(), Duration::ZERO);
        if skipped == "no load room" {
            for _ in 0..depth {
                registry.dec_in_flight(PRIMARY, false);
            }
        }
    }
    drop(held);
    assert!(out.try_recv().is_err() && relay.audio.lock().is_empty());
    assert!(audio_lines(&lines.take()).is_empty());
}

/// A service's session cap is waited for as a turn is: with a cap of one
/// Qwen session, an automatic window waits while an explicit Qwen session
/// is open at another Mac, then goes to its own free Mac.
#[tokio::test(start_paused = true)]
async fn a_window_waits_for_its_service_s_session_cap_as_for_a_turn() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    advertise_auto(&registry, QWEN_2);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, QWEN_2]);
    let pool = hand_pool(&registry, &relay);
    let paired = Arc::new(AtomicBool::new(true));
    let route = hand_route(&pool, Service::QwenAuto, &[QWEN_2], 1, &paired);
    let held = pool.turns.take(QWEN, Service::QwenMandarin, route.limits);
    let (_live, lifetime) = watch::channel(());
    let mut ask = Box::pin(route.transcribe(segment(&lifetime)));
    assert!(futures_util::poll!(&mut ask).is_pending());
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(futures_util::poll!(&mut ask).is_pending());
    assert!(macs[1].out.try_recv().is_err());
    drop(held);
    let start = Instant::now();
    let (result, ()) = tokio::join!(ask, macs[1].qwen_says("Olá.", "pt"));
    assert!(speech(&result, "Olá.", "pt"));
    assert_eq!(start.elapsed(), Duration::ZERO);
    quiet(&mut macs, &relay, &registry).await;
    assert_eq!(audio_lines(&lines.take()), [WAITED]);
}

/// The same through HTTP, on the real clock (the decoder runs): 25 short
/// notes sent at once are all admitted and answered, none refused, and
/// every note slot is given back.
#[tokio::test]
async fn twenty_five_short_notes_at_once_through_http_are_all_answered() {
    use crate::handlers::audio_http::{post_short_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use sha2::{Digest, Sha256};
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
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let notes = (0..25).map(|_| post_short_note(grant));
    let (replies, _, _) = tokio::join!(
        join_all(notes),
        qwen.serve(true, 25, Duration::ZERO),
        whisper.serve(false, 25, Duration::ZERO)
    );
    for (status, reply) in &replies {
        assert_eq!(*status, StatusCode::OK, "{reply}");
        assert_eq!(
            (&reply["status"], &reply["language"]),
            (&"ok".into(), &"pt".into())
        );
    }
    quiet(&mut macs, &relay, &registry).await;
    let slots = tokio::time::timeout(
        Duration::from_secs(10),
        grant.slot.acquire_many(NOTES_IN_PROGRESS as u32),
    );
    drop(slots.await.expect("a note slot was kept").unwrap());
}

/// A PIN with one Whisper Mac (the primary) and one requester per token,
/// each with its own grant.
fn requesters_pin(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    tokens: &[String],
) -> (AudioGrants, crate::db::DbPool) {
    use crate::pins;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    let db = crate::db::open_in_memory().unwrap();
    db.lock().execute("INSERT INTO account_wallets (account_user_id,balance_credits,usdc_cents,created_at,updated_at) VALUES ('owner',0,0,1,1)", []).unwrap();
    let pin = pins::create_pin(&db, "synthetic", "owner").unwrap().pin_id;
    pins::submit_join(&db, &pin, PRIMARY, PRIMARY, None).unwrap();
    pins::approve_member(&db, &pin, PRIMARY, "owner").unwrap();
    pins::update_member_endpoints(&db, &pin, PRIMARY, "[]", "[]", &exchange_key(31)).unwrap();
    let mut requesters = Vec::new();
    for (n, token) in tokens.iter().enumerate() {
        let device = format!("{:02x}", 0x50 + n).repeat(32);
        pins::submit_join(&db, &pin, &device, &device, None).unwrap();
        pins::approve_member(&db, &pin, &device, "owner").unwrap();
        pins::update_member(&db, &pin, &device, None, Some(false)).unwrap();
        let digest: [u8; 32] = Sha256::digest(token).into();
        requesters.push(json!({"device_id": device, "grant_sha256": hex::encode(digest)}));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let pilot = json!({"supplier_id":PRIMARY,"supplier_public_hex":exchange_key(31),
        "gateway_secret_hex":hex::encode([11;32]),"grant_sha256":hex::encode(PILOT),
        "expires_unix":now + 300, "empty_reasks": 0});
    let private = json!({"pin_id": pin, "requesters": requesters});
    let grants = configured_grants(
        &serde_json::to_vec(&pilot).unwrap(),
        Some(&serde_json::to_vec(&private).unwrap()),
        registry,
        &Arc::new(Scheduler::new(SchedulerConfig::default())),
        relay,
        Some(&db),
    )
    .unwrap();
    (grants, db)
}

/// A short note posted with `token` through the gateway's audio admission.
async fn post_as(token: &str, grants: &AudioGrants) -> (axum::http::StatusCode, serde_json::Value) {
    use crate::handlers::audio_http::{admit, inference};
    use axum::{
        body::Body,
        extract::Request,
        middleware::{self, Next},
        response::{IntoResponse, Response},
        routing::post,
        Router,
    };
    use tower::ServiceExt;
    async fn auth(mut req: Request, next: Next) -> Response {
        if let Err(failure) = admit(&mut req) {
            return failure.into_response();
        }
        next.run(req).await
    }
    let data = std::fs::read("tests/fixtures/teale-audio/pt-br-1.ogg").unwrap();
    let req = Request::builder()
        .uri("/v1/chat/completions")
        .method("POST")
        .header("authorization", format!("Bearer {token}"))
        .header("teale-task", TASK)
        .header("teale-model", "teale/audio-auto")
        .header("teale-max-cost", "0")
        .header("content-type", "audio/ogg")
        .header("content-length", data.len())
        .extension(grants.clone())
        .body(Body::from(data))
        .unwrap();
    let route = post(|| async { "not audio" }).route_layer(middleware::from_fn(inference));
    let app = Router::new()
        .route("/v1/chat/completions", route)
        .layer(middleware::from_fn(auth));
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let check = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), check)
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}

/// The join with the waiting line, through `configured_grants` and HTTP on
/// the real clock: with 32 notes in progress (one at the Mac, 31 waiting for
/// its turn) the next small member notes wait in line, at most 8, and the
/// 41st is refused at once with `line full`. Once the note at the Mac is
/// answered, its slot goes to the first in line and all 40 are answered.
#[tokio::test]
async fn behind_32_notes_in_progress_8_wait_in_line_and_the_41st_is_refused() {
    use crate::handlers::audio_http::waiting;
    use axum::http::StatusCode;
    use sha2::{Digest, Sha256};
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let tokens: Vec<String> = (0..5)
        .map(|n| format!("disposable-offline-requester-{n}"))
        .collect();
    let (grants, _db) = requesters_pin(&registry, &relay, &tokens);
    let digest: [u8; 32] = Sha256::digest(&tokens[0]).into();
    let first = grants.0.iter().find(|g| g.verifier == digest).unwrap();
    advertise(&registry, PRIMARY);
    let _beat = heartbeat(&registry, &[PRIMARY]);
    let mut wire = Peer::new(&registry, &relay, out);
    let note = |n: usize| {
        let (grants, token) = (grants.clone(), tokens[n].clone());
        tokio::spawn(async move { post_as(&token, &grants).await })
    };
    // 32 notes of the first requester: every slot of the counter taken.
    let in_progress: Vec<_> = (0..32).map(|_| note(0)).collect();
    let (mut asked, id) = wire.accept(PRIMARY, 31).await;
    until("32 notes in progress", || {
        first.slot.available_permits() == 0
    })
    .await;
    // Two of each other requester's notes wait in line: the line is full.
    let in_line: Vec<_> = (1..5).flat_map(|n| [note(n), note(n)]).collect();
    until("8 notes in line", || waiting(first)[0] == 8).await;
    let start = Instant::now();
    let refused = post_as(&tokens[0], &grants).await;
    let unavailable = serde_json::json!({"error": "unavailable"});
    assert_eq!(refused, (StatusCode::SERVICE_UNAVAILABLE, unavailable));
    assert!(start.elapsed() < Duration::from_secs(5));
    // The note at the Mac is answered; then every other note, one at a time.
    wire.reply(&mut asked, &result_json(&id, "Olá.", "pt"))
        .await;
    wire.outgoing("relayClose").await;
    for _ in 1..40 {
        wire.answer(PRIMARY, 31, "Olá.", "pt").await;
    }
    for note in in_progress.into_iter().chain(in_line) {
        let (status, reply) = note.await.unwrap();
        assert_eq!(
            (status, &reply["text"]),
            (StatusCode::OK, &"Olá.".into()),
            "{reply}"
        );
    }
    assert_eq!(waiting(first), [0, 0]);
    assert!(wire.out.try_recv().is_err() && relay.audio.lock().is_empty());
    let lines = lines.take();
    let count = |line: &str| lines.iter().filter(|l| *l == line).count();
    assert_eq!(
        (count("audio note: waited"), count("audio note: line full")),
        (8, 1)
    );
    let slots = tokio::time::timeout(
        Duration::from_secs(10),
        first.slot.acquire_many(NOTES_IN_PROGRESS as u32),
    );
    drop(slots.await.expect("a note slot was kept").unwrap());
}
