// Whisper judges a note's language: an unjudged window is asked at Qwen and
// at the requester's Whisper route at once. Included in
// `relay_client::tests::audio_dispatch::qwen_auto::judge`.
use crate::handlers::audio_http::Verdict;
use crate::handlers::audio_relay::pool::{Pool, QwenFirst, Route, Supplier};
use teale_protocol::audio::{Service, QWEN_AUTO_LANGUAGES};

const WHISPER_ONLY: &str = "audio language judge: whisper only";
const UNAVAILABLE: &str = "audio language judge: unavailable";

fn seed(mac: &str) -> u8 {
    match mac {
        PRIMARY => 31,
        BACKUP => 22,
        QWEN => 41,
        QWEN_2 => 42,
        _ => panic!("not a synthetic Mac"),
    }
}

/// Forwards each relay event to the `Peer` of the Mac it goes to, so that
/// the two sessions of one window are served apart. Stops when dropped.
pub(super) struct Split(tokio::task::JoinHandle<()>);

impl Drop for Split {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn split<'a, const N: usize>(
    registry: &'a Arc<Registry>,
    relay: &'a RelayHandle,
    mut out: mpsc::UnboundedReceiver<Message>,
    macs: [&'static str; N],
) -> ([Peer<'a>; N], Split) {
    let mut queues = std::collections::HashMap::new();
    let peers = macs.map(|mac| {
        let (queue, events) = mpsc::unbounded_channel();
        queues.insert(mac, queue);
        Peer {
            relay,
            registry,
            out: events,
            target: mac,
            id: String::new(),
        }
    });
    let forward = tokio::spawn(async move {
        while let Some(message) = out.recv().await {
            let frame: serde_json::Value =
                serde_json::from_str(message.to_text().unwrap()).unwrap();
            let to = frame
                .as_object()
                .and_then(|event| event.values().next())
                .and_then(|payload| payload["toNodeID"].as_str())
                .unwrap_or_default();
            let queue = queues.get(to).expect("a relay event for another node");
            queue.send(message).unwrap();
        }
    });
    (peers, Split(forward))
}

impl Peer<'_> {
    /// This Whisper Mac's next job, answered with `text` in `language`.
    pub(super) async fn whisper_says(&mut self, text: &str, language: &str) {
        let (mut noise, id) = self.accept(self.target, seed(self.target)).await;
        self.reply(&mut noise, &result_json(&id, text, language))
            .await;
        self.outgoing("relayClose").await;
    }

    /// This Qwen Mac's next automatic job, answered with `text` in `language`.
    pub(super) async fn qwen_says(&mut self, text: &str, language: &str) {
        let (mut noise, id) = self.accept_auto(self.target, seed(self.target)).await;
        self.reply(&mut noise, &result_json(&id, text, language))
            .await;
        self.outgoing("relayClose").await;
    }

    /// This Mac's next job refused with `code`.
    async fn refuses(&mut self, auto: bool, code: &str) {
        let (mut noise, id) = if auto {
            self.accept_auto(self.target, seed(self.target)).await
        } else {
            self.accept(self.target, seed(self.target)).await
        };
        let error = serde_json::json!({"audioError":{"requestId":id,"code":code}});
        self.reply(&mut noise, &serde_json::to_vec(&error).unwrap())
            .await;
        self.outgoing("relayClose").await;
    }
}

/// Nothing more went out to any Mac, no relay session is left and no Mac
/// holds a job.
pub(super) async fn quiet(macs: &mut [Peer<'_>], relay: &RelayHandle, registry: &Registry) {
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    for mac in macs.iter_mut() {
        assert!(mac.out.try_recv().is_err(), "another relay event");
        assert_eq!(registry.in_flight(mac.target), 0);
    }
    assert!(relay.audio.lock().is_empty());
}

/// The module's own lines, without the registry's.
fn audio_lines(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("audio "))
        .collect()
}

fn judge_lines(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("audio language judge"))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn whisper_naming_a_language_qwen_knows_lets_qwen_answer_from_then_on() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let mut verdict = Verdict::default();
    let (result, (), ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says("Bom dia.", "pt"),
        whisper.whisper_says("Bom dia!", "pt"),
    );
    assert!(answered(&result, "Bom dia.", "pt", Engine::Qwen));
    assert_eq!(verdict, Verdict::QwenAllowed);
    // The second window is asked at Qwen alone.
    let (result, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says("Tudo bem?", "pt")
    );
    assert!(answered(&result, "Tudo bem?", "pt", Engine::Qwen));
    assert_eq!(verdict, Verdict::QwenAllowed);
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn whisper_naming_a_language_qwen_does_not_know_sends_the_note_to_whisper() {
    // Qwen still working when Whisper answers, or already done.
    for (code, qwen_done) in [("he", false), ("uk", true), ("no", false)] {
        let lines = Lines::default();
        let _log = tracing::subscriber::set_default(lines.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = one_qwen(&registry, &relay, Some(0));
        advertise(&registry, PRIMARY);
        advertise_auto(&registry, QWEN);
        let (_live, lifetime) = watch::channel(());
        let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
        let [qwen, whisper] = &mut macs;
        let peer = route(&grants, ROUTED);
        let mut verdict = Verdict::default();
        let (result, ()) = tokio::join!(peer.judged(segment(&lifetime), &mut verdict), async {
            let (mut noise, id) = qwen.accept_auto(QWEN, 41).await;
            if qwen_done {
                qwen.reply(&mut noise, &result_json(&id, "Dobryi den.", "ru"))
                    .await;
                qwen.outgoing("relayClose").await;
                whisper.whisper_says("Dobryi den.", code).await;
            } else {
                whisper.whisper_says("Dobryi den.", code).await;
                // Its session is closed at once; a late answer reaches nothing.
                qwen.cancelled(&mut noise, &id).await;
                let late = noise.encrypt(&result_json(&id, "Bom dia.", "pt"));
                qwen.data(&late, qwen.address()).await;
            }
        });
        assert!(
            answered(&result, "Dobryi den.", code, Engine::Whisper),
            "{code}"
        );
        assert_eq!(verdict, Verdict::WhisperOnly);
        // Every later window of the note goes to Whisper only.
        for text in ["Druhe.", "Tretie."] {
            let (result, ()) = tokio::join!(
                peer.judged(segment(&lifetime), &mut verdict),
                whisper.whisper_says(text, code)
            );
            assert!(answered(&result, text, code, Engine::Whisper));
        }
        assert_eq!(verdict, Verdict::WhisperOnly);
        quiet(&mut macs, &relay, &registry).await;
        let lines = lines.take();
        assert_eq!(judge_lines(&lines), [WHISPER_ONLY], "{code}");
        assert!(!lines.iter().any(|l| l == FALLBACK));
    }
}

#[tokio::test(start_paused = true)]
async fn the_note_is_judged_on_whisper_s_code_alone() {
    let known = QWEN_AUTO_LANGUAGES.into_iter().chain(["tl"]);
    let mut cases: Vec<_> = known.map(|code| (code, Verdict::QwenAllowed)).collect();
    cases.extend(["he", "uk", "no", "jw", "gl", "und"].map(|code| (code, Verdict::WhisperOnly)));
    // No language with text is a refused reply: Whisper gave no answer.
    cases.push(("", Verdict::Unjudged));
    for (code, expected) in cases {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = one_qwen(&registry, &relay, Some(0));
        advertise(&registry, PRIMARY);
        advertise_auto(&registry, QWEN);
        let (_live, lifetime) = watch::channel(());
        let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
        let [qwen, whisper] = &mut macs;
        let mut verdict = Verdict::default();
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
            async {
                qwen.qwen_says("Bom dia.", "pt").await;
                whisper.whisper_says("Texto.", code).await;
            }
        );
        assert_eq!(verdict, expected, "{code:?}");
        if expected == Verdict::WhisperOnly {
            assert!(answered(&result, "Texto.", code, Engine::Whisper));
        } else {
            assert!(answered(&result, "Bom dia.", "pt", Engine::Qwen));
        }
        quiet(&mut macs, &relay, &registry).await;
        let warned = warnings.take();
        if expected == Verdict::Unjudged {
            assert_eq!(warned, ["audio rejected: language", UNAVAILABLE]);
        } else {
            assert!(warned.is_empty(), "{code}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn when_qwen_fails_a_known_language_takes_whisper_s_answer_already_in_hand() {
    let mut cases: Vec<_> = ErrorCode::ALL.into_iter().map(Miss::Code).collect();
    cases.extend([Miss::Lost, Miss::Timeout, Miss::OldHello]);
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
        let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
        let [qwen, whisper] = &mut macs;
        let start = tokio::time::Instant::now();
        let mut verdict = Verdict::default();
        let supplier = async {
            whisper.whisper_says("Olá.", "pt").await;
            match case {
                Miss::Code(code) => qwen.refuses(true, code.as_str()).await,
                Miss::Lost => {
                    for _ in 0..2 {
                        let (mut noise, id) = qwen.accept_auto(QWEN, 41).await;
                        qwen.inbound(IncomingRelayMessage::RelayClose(qwen.address()))
                            .await;
                        qwen.cancelled(&mut noise, &id).await;
                    }
                }
                Miss::Timeout => {
                    for _ in 0..2 {
                        let (mut noise, id) = qwen.accept_auto(QWEN, 41).await;
                        qwen.cancelled(&mut noise, &id).await;
                    }
                    assert_eq!(start.elapsed(), std::time::Duration::from_secs(30));
                }
                Miss::OldHello => {
                    qwen.offer_hello(QWEN, 41, QWEN_FIXTURES).await;
                    qwen.outgoing("relayClose").await;
                }
                Miss::Language(code) => qwen.qwen_says("Shalom.", code).await,
            }
        };
        let (result, ()) = tokio::join!(
            route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
            supplier
        );
        assert!(answered(&result, "Olá.", "pt", Engine::Whisper), "{case:?}");
        assert_eq!(verdict, Verdict::QwenAllowed);
        // Whisper was asked once: nothing more reached it.
        quiet(&mut macs, &relay, &registry).await;
        let lines = warnings.take();
        assert_eq!(lines.last().map(String::as_str), Some(FALLBACK), "{case:?}");
        assert_eq!(lines.iter().filter(|l| *l == FALLBACK).count(), 1);
        assert!(judge_lines(&lines).is_empty());
        if matches!(case, Miss::Lost) {
            assert_eq!(lines, [RESENDING, NOT_RESENT, FALLBACK]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn qwen_hearing_nothing_beside_whisper_s_text_takes_it_without_a_fallback_line() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let mut verdict = Verdict::default();
    let (result, (), ()) = tokio::join!(
        route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says(" ", "pt"),
        whisper.whisper_says("Olá.", "pt"),
    );
    assert!(answered(&result, "Olá.", "pt", Engine::Whisper));
    assert_eq!(verdict, Verdict::QwenAllowed);
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn whisper_hearing_nothing_leaves_the_note_unjudged() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let mut verdict = Verdict::default();
    // Qwen's text stands; the note is not judged.
    let (result, (), ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says("Bom dia.", "pt"),
        whisper.whisper_says("", "pt"),
    );
    assert!(answered(&result, "Bom dia.", "pt", Engine::Qwen));
    assert_eq!(verdict, Verdict::Unjudged);
    // With no usable Qwen answer the window is skipped, Whisper not asked again.
    for qwen_text in ["busy", "Shalom."] {
        let qwen_side = async {
            if qwen_text == "busy" {
                qwen.refuses(true, "busy").await;
            } else {
                qwen.qwen_says(qwen_text, "he").await;
            }
        };
        let (result, (), ()) = tokio::join!(
            peer.judged(segment(&lifetime), &mut verdict),
            qwen_side,
            whisper.whisper_says(" ", "en"),
        );
        assert!(matches!(result, Ok((Segment::NoSpeech, _))), "{qwen_text}");
        assert_eq!(verdict, Verdict::Unjudged);
    }
    // The next window is asked at both again, and judged.
    let (result, (), ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says("Tudo bem?", "pt"),
        whisper.whisper_says("Tudo bem?", "pt"),
    );
    assert!(answered(&result, "Tudo bem?", "pt", Engine::Qwen));
    assert_eq!(verdict, Verdict::QwenAllowed);
    quiet(&mut macs, &relay, &registry).await;
    let lines = warnings.take();
    assert!(!lines.iter().any(|l| l == FALLBACK) && judge_lines(&lines).is_empty());
}

#[derive(Clone, Copy, Debug)]
enum Silent {
    NoMac,
    Busy,
    Lost,
    Timeout,
}

#[tokio::test(start_paused = true)]
async fn without_a_whisper_answer_qwen_answers_and_the_note_stays_unjudged() {
    for (case, qwen_answers) in [Silent::NoMac, Silent::Busy, Silent::Lost, Silent::Timeout]
        .into_iter()
        .flat_map(|case| [(case, true), (case, false)])
    {
        let warnings = Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        let registry = Registry::new(ReliabilityConfig::default());
        let (relay, out) = relay_with_outbox(&Default::default());
        let (grants, _db) = one_qwen(&registry, &relay, Some(0));
        if !matches!(case, Silent::NoMac) {
            advertise(&registry, PRIMARY);
        }
        advertise_auto(&registry, QWEN);
        let (_live, lifetime) = watch::channel(());
        let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
        let [qwen, whisper] = &mut macs;
        let start = tokio::time::Instant::now();
        let mut verdict = Verdict::default();
        let whisper_side = async {
            match case {
                Silent::NoMac => (),
                Silent::Busy => whisper.refuses(false, "busy").await,
                Silent::Lost | Silent::Timeout => {
                    // Lost once, resent once to the same Mac.
                    for _ in 0..2 {
                        let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
                        if matches!(case, Silent::Lost) {
                            whisper
                                .inbound(IncomingRelayMessage::RelayClose(whisper.address()))
                                .await;
                        }
                        whisper.cancelled(&mut noise, &id).await;
                    }
                    if matches!(case, Silent::Timeout) {
                        assert_eq!(start.elapsed(), WINDOW_TIMEOUT);
                    }
                }
            }
        };
        let qwen_side = async {
            if qwen_answers {
                qwen.qwen_says("Bom dia.", "pt").await;
            } else {
                qwen.refuses(true, "busy").await;
            }
        };
        let (result, (), ()) = tokio::join!(
            route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
            whisper_side,
            qwen_side
        );
        if qwen_answers {
            assert!(
                answered(&result, "Bom dia.", "pt", Engine::Qwen),
                "{case:?}"
            );
        } else {
            // The window fails as a Whisper failure fails it today.
            assert!(matches!(result, Err(HttpFailure::Unavailable)), "{case:?}");
        }
        assert_eq!(verdict, Verdict::Unjudged);
        quiet(&mut macs, &relay, &registry).await;
        let lines = warnings.take();
        assert_eq!(judge_lines(&lines), [UNAVAILABLE], "{case:?}");
        assert!(!lines.iter().any(|l| l == FALLBACK));
        let lost: Vec<_> = lines
            .iter()
            .filter(|l| l.starts_with("audio request lost"))
            .collect();
        match case {
            Silent::Lost => assert_eq!(lost, [RESENDING, NOT_RESENT]),
            Silent::Timeout => assert_eq!(lost, [RESENDING]),
            _ => assert!(lost.is_empty()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn both_hearing_nothing_skips_the_window_unjudged() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let mut verdict = Verdict::default();
    let (result, (), ()) = tokio::join!(
        route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
        qwen.qwen_says("", "und"),
        whisper.whisper_says("", ""),
    );
    assert!(matches!(result, Ok((Segment::NoSpeech, _))));
    assert_eq!(verdict, Verdict::Unjudged);
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_caller_gone_during_the_double_ask_ends_both() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let mut verdict = Verdict::default();
    let (result, ()) = tokio::join!(
        route(&grants, ROUTED).judged(segment(&lifetime), &mut verdict),
        async {
            let (mut qwen_noise, qwen_id) = qwen.accept_auto(QWEN, 41).await;
            let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
            live.send(()).unwrap();
            qwen.cancelled(&mut qwen_noise, &qwen_id).await;
            whisper.cancelled(&mut noise, &id).await;
        }
    );
    assert!(matches!(result, Err(HttpFailure::Denied)));
    assert_eq!(verdict, Verdict::Unjudged);
    tokio::time::sleep(WINDOW_TIMEOUT).await;
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

/// A peer of the shared list built by hand, with its SIGUSR2 `switch`, its
/// Whisper suppliers in order, and its own turns. The signal itself
/// is tested by `after_sigusr2_automatic_windows_go_to_whisper_only`.
fn by_hand(
    registry: &Arc<Registry>,
    relay: &RelayHandle,
    switch: watch::Receiver<()>,
    whisper: &[&str],
) -> QwenFirst {
    let pool = Arc::new(Pool {
        registry: registry.clone(),
        scheduler: Arc::new(Scheduler::new(SchedulerConfig::default())),
        relay: relay.clone(),
        identity: StaticSecret::from([11; 32]),
        empty_reasks: 0,
        turns: Default::default(),
    });
    let route = |service, macs: &[&str]| Route {
        service,
        limits: Limits {
            per_supplier: 1,
            total: Limits::MAX_ACTIVE,
        },
        pool: pool.clone(),
        suppliers: macs
            .iter()
            .map(|mac| Supplier {
                id: (*mac).into(),
                key: PublicKey::from(&StaticSecret::from([seed(mac); 32])),
            })
            .collect(),
        eligible: Arc::new(|_: &Supplier| true),
    };
    QwenFirst {
        qwen: route(Service::QwenAuto, &[QWEN]),
        whisper: Arc::new(route(Service::Whisper, whisper)),
        switch,
    }
}

#[tokio::test(start_paused = true)]
async fn after_sigusr2_nothing_is_judged() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (switch, closed) = watch::channel(());
    drop(switch);
    let peer = by_hand(&registry, &relay, closed, &[PRIMARY]);
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [_, whisper] = &mut macs;
    let mut verdict = Verdict::default();
    // A language Qwen does not know, then one it knows: Whisper alone each time.
    for (text, code) in [("Shalom.", "he"), ("Olá.", "pt")] {
        let (result, ()) = tokio::join!(
            peer.judged(segment(&lifetime), &mut verdict),
            whisper.whisper_says(text, code)
        );
        assert!(answered(&result, text, code, Engine::Whisper));
        assert_eq!(verdict, Verdict::Unjudged);
    }
    quiet(&mut macs, &relay, &registry).await;
    assert!(audio_lines(&lines.take()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_pilot_and_the_explicit_route_are_never_judged() {
    let lines = Lines::default();
    let _log = tracing::subscriber::set_default(lines.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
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
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY, QWEN_2]);
    let [_, whisper, explicit] = &mut macs;
    for code in ["he", "pt"] {
        let mut verdict = Verdict::default();
        let (result, ()) = tokio::join!(
            route(&grants, PILOT).judged(segment(&lifetime), &mut verdict),
            whisper.whisper_says("Shalom.", code)
        );
        assert!(matches!(result, Ok((Segment::Speech { .. }, None))));
        assert_eq!(verdict, Verdict::Unjudged);
    }
    let mut verdict = Verdict::default();
    let (result, ()) = tokio::join!(
        route(&grants, qwen_verifier()).judged(qwen_segment(&lifetime), &mut verdict),
        async {
            let (mut noise, id) = explicit.accept_qwen(QWEN_2, 42).await;
            explicit
                .reply(&mut noise, &result_json(&id, "你好。", "zh"))
                .await;
            explicit.outgoing("relayClose").await;
        }
    );
    assert!(matches!(result, Ok((Segment::Speech { ref text, .. }, None)) if text == "你好。"));
    assert_eq!(verdict, Verdict::Unjudged);
    quiet(&mut macs, &relay, &registry).await;
    assert!(audio_lines(&lines.take()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn without_the_list_a_judged_window_keeps_today_s_one_whisper_request() {
    let pcm = [42, 12, 7, 1];
    for shared in [None, Some(&[][..])] {
        let lines = Lines::default();
        let _log = tracing::subscriber::set_default(lines.clone());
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
        advertise_auto(&registry, QWEN);
        let (_live, lifetime) = watch::channel(());
        let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
        let [_, wire] = &mut macs;
        let mut verdict = Verdict::default();
        let window = AdmittedPcm {
            pcm: &pcm,
            ..segment(&lifetime)
        };
        let (result, ()) =
            tokio::join!(route(&grants, ROUTED).judged(window, &mut verdict), async {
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
                wire.reply(&mut noise, &result_json(&request_id, "Shalom.", "he"))
                    .await;
                wire.outgoing("relayClose").await;
            });
        assert!(matches!(result, Ok((Segment::Speech { .. }, None))));
        assert_eq!(verdict, Verdict::Unjudged);
        quiet(&mut macs, &relay, &registry).await;
        assert!(audio_lines(&lines.take()).is_empty());
    }
}

/// Two notes at once on one Whisper Mac, with a second Qwen Mac: the second
/// note's Qwen ask takes the free Qwen Mac, its Whisper ask waits for its
/// turn instead of going unjudged, and it is judged on that window.
#[tokio::test(start_paused = true)]
async fn two_notes_at_once_on_one_whisper_mac_are_judged_in_turn() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let members = [(PRIMARY, 31), (QWEN, 41), (QWEN_2, 42)];
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[],
        Some(&[(QWEN, 41), (QWEN_2, 42)]),
        &members,
    )
    .unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    advertise_auto(&registry, QWEN_2);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, QWEN_2, PRIMARY]);
    let [qwen, qwen_2, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let (mut first, mut second) = (Verdict::default(), Verdict::default());
    let (one, two, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut first),
        peer.judged(segment(&lifetime), &mut second),
        async {
            // One Qwen Mac each; the Whisper Mac takes the notes in turn.
            tokio::join!(
                qwen.qwen_says("Bom dia.", "pt"),
                qwen_2.qwen_says("Boa tarde.", "pt"),
                async {
                    whisper.whisper_says("Bom dia.", "pt").await;
                    whisper.whisper_says("Boa tarde.", "pt").await;
                }
            );
        }
    );
    assert!(answered(&one, "Bom dia.", "pt", Engine::Qwen));
    assert!(answered(&two, "Boa tarde.", "pt", Engine::Qwen));
    assert_eq!(
        (first, second),
        (Verdict::QwenAllowed, Verdict::QwenAllowed)
    );
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

/// One Mac of each engine, two notes whose first windows overlap: each of
/// the second note's asks waits for its own Mac's turn, the Qwen ask while
/// the first note's Whisper ask is still open, and both notes are judged on
/// their first window and answered.
#[tokio::test(start_paused = true)]
async fn with_one_mac_of_each_two_first_windows_take_turns_at_each_mac() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let (mut first, mut second) = (Verdict::default(), Verdict::default());
    let (one, two, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut first),
        peer.judged(segment(&lifetime), &mut second),
        async {
            let (mut qwen_noise, qwen_id) = qwen.accept_auto(QWEN, 41).await;
            let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
            // Only the first note's two sessions: the second note waits.
            assert_eq!(relay.audio.lock().len(), 2);
            qwen.reply(&mut qwen_noise, &result_json(&qwen_id, "Bom dia.", "pt"))
                .await;
            qwen.outgoing("relayClose").await;
            // The Qwen Mac's next turn goes to the second note at once.
            let (mut next_noise, next_id) = qwen.accept_auto(QWEN, 41).await;
            assert_eq!(relay.audio.lock().len(), 2);
            whisper
                .reply(&mut noise, &result_json(&id, "Bom dia.", "pt"))
                .await;
            whisper.outgoing("relayClose").await;
            qwen.reply(&mut next_noise, &result_json(&next_id, "Boa tarde.", "pt"))
                .await;
            qwen.outgoing("relayClose").await;
            whisper.whisper_says("Boa tarde.", "pt").await;
        }
    );
    assert!(answered(&one, "Bom dia.", "pt", Engine::Qwen));
    assert!(answered(&two, "Boa tarde.", "pt", Engine::Qwen));
    assert_eq!(
        (first, second),
        (Verdict::QwenAllowed, Verdict::QwenAllowed)
    );
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_note_waiting_for_its_turn_whose_caller_is_gone_sends_nothing() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    let (grants, _db) = one_qwen(&registry, &relay, Some(0));
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let (_live, lifetime) = watch::channel(());
    let (gone, waiting) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    let peer = route(&grants, ROUTED);
    let (mut first, mut second, mut third) = Default::default();
    let ended = std::cell::Cell::new(false);
    let (one, two, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut first),
        async {
            let result = peer.judged(segment(&waiting), &mut second).await;
            ended.set(true);
            result
        },
        async {
            let (mut qwen_noise, qwen_id) = qwen.accept_auto(QWEN, 41).await;
            let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
            gone.send(()).unwrap();
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            // It ended while the first note still held its turn.
            assert!(ended.get());
            qwen.reply(&mut qwen_noise, &result_json(&qwen_id, "Bom dia.", "pt"))
                .await;
            qwen.outgoing("relayClose").await;
            whisper
                .reply(&mut noise, &result_json(&id, "Bom dia.", "pt"))
                .await;
            whisper.outgoing("relayClose").await;
        }
    );
    assert!(answered(&one, "Bom dia.", "pt", Engine::Qwen));
    assert!(matches!(two, Err(HttpFailure::Denied)));
    assert_eq!(second, Verdict::Unjudged);
    // The turn is free for a third note at once.
    let (three, (), ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut third),
        qwen.qwen_says("Tudo bem?", "pt"),
        whisper.whisper_says("Tudo bem?", "pt"),
    );
    assert!(answered(&three, "Tudo bem?", "pt", Engine::Qwen));
    assert_eq!(third, Verdict::QwenAllowed);
    // Nothing was ever sent for the second note.
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn judged_notes_and_notes_after_sigusr2_do_not_wait_for_a_turn() {
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());
    let registry = Registry::new(ReliabilityConfig::default());
    let (relay, out) = relay_with_outbox(&Default::default());
    // Two Qwen Macs: a judged note's Qwen ask finds the second.
    let members = [(PRIMARY, 31), (QWEN, 41), (QWEN_2, 42)];
    let (grants, _db) = auto_pin(
        &registry,
        &relay,
        ROUTED,
        Some(0),
        &[],
        &[],
        Some(&[(QWEN, 41), (QWEN_2, 42)]),
        &members,
    )
    .unwrap();
    advertise(&registry, PRIMARY);
    advertise(&registry, BACKUP);
    advertise_auto(&registry, QWEN);
    advertise_auto(&registry, QWEN_2);
    let (_live, lifetime) = watch::channel(());
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, QWEN_2, PRIMARY, BACKUP]);
    let [qwen, qwen_2, whisper, backup] = &mut macs;
    let peer = route(&grants, ROUTED);
    let (mut held, mut judged) = (Verdict::default(), Verdict::QwenAllowed);
    let done = std::cell::Cell::new(false);
    let (one, two, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut held),
        async {
            let result = peer.judged(segment(&lifetime), &mut judged).await;
            done.set(true);
            result
        },
        async {
            let (mut qwen_noise, qwen_id) = qwen.accept_auto(QWEN, 41).await;
            let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
            qwen_2.qwen_says("Olá.", "pt").await;
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            // Answered while the unjudged note's two sessions are still open.
            assert!(done.get() && relay.audio.lock().len() == 2);
            qwen.reply(&mut qwen_noise, &result_json(&qwen_id, "Bom dia.", "pt"))
                .await;
            qwen.outgoing("relayClose").await;
            whisper
                .reply(&mut noise, &result_json(&id, "Bom dia.", "pt"))
                .await;
            whisper.outgoing("relayClose").await;
        }
    );
    assert!(answered(&one, "Bom dia.", "pt", Engine::Qwen));
    assert!(answered(&two, "Olá.", "pt", Engine::Qwen));
    // SIGUSR2 while a note's double ask holds its turn: a new note goes to
    // Whisper (the backup, the primary being held) without waiting.
    let (switch, open) = watch::channel(());
    let peer = by_hand(&registry, &relay, open, &[PRIMARY, BACKUP]);
    let (mut held, mut after) = Default::default();
    let done = std::cell::Cell::new(false);
    let (one, two, ()) = tokio::join!(
        peer.judged(segment(&lifetime), &mut held),
        async {
            // Polled after the first note has taken its turn.
            tokio::task::yield_now().await;
            drop(switch);
            let result = peer.judged(segment(&lifetime), &mut after).await;
            done.set(true);
            result
        },
        async {
            let (mut qwen_noise, qwen_id) = qwen.accept_auto(QWEN, 41).await;
            let (mut noise, id) = whisper.accept(PRIMARY, 31).await;
            backup.whisper_says("Olá.", "pt").await;
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            assert!(done.get() && relay.audio.lock().len() == 2);
            qwen.reply(&mut qwen_noise, &result_json(&qwen_id, "Bom dia.", "pt"))
                .await;
            qwen.outgoing("relayClose").await;
            whisper
                .reply(&mut noise, &result_json(&id, "Bom dia.", "pt"))
                .await;
            whisper.outgoing("relayClose").await;
        }
    );
    assert!(answered(&one, "Bom dia.", "pt", Engine::Qwen));
    assert!(answered(&two, "Olá.", "pt", Engine::Whisper));
    assert_eq!((held, after), (Verdict::QwenAllowed, Verdict::Unjudged));
    quiet(&mut macs, &relay, &registry).await;
    assert!(warnings.take().is_empty());
}

/// An unknown-language note over HTTP: Whisper's texts, joined by the
/// list's rule, under Whisper's label. Real clock (the decoder runs).
#[tokio::test]
async fn a_note_in_a_language_qwen_does_not_know_is_whisper_s_whole() {
    use crate::handlers::audio_http::{post_long_note, TEST_TOKEN};
    use axum::http::StatusCode;
    use sha2::{Digest, Sha256};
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
        Some(&[(QWEN, 41)]),
        &members,
    )
    .unwrap();
    let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
    advertise(&registry, PRIMARY);
    advertise_auto(&registry, QWEN);
    let _beat = heartbeat(&registry, &[PRIMARY, QWEN]);
    let (mut macs, _split) = split(&registry, &relay, out, [QWEN, PRIMARY]);
    let [qwen, whisper] = &mut macs;
    // The pinned long note's eight speech windows: three with text.
    let texts = ["שלום.", "מה שלומך?", "להתראות."];
    let (note, ()) = tokio::join!(post_long_note(grant), async {
        let (mut noise, id) = qwen.accept_auto(QWEN, 41).await;
        whisper.whisper_says(texts[0], "he").await;
        qwen.cancelled(&mut noise, &id).await;
        for text in texts[1..].iter().copied().chain([""; 5]) {
            whisper.whisper_says(text, "he").await;
        }
    });
    assert_eq!(note.0, StatusCode::OK);
    assert_eq!(
        note.1,
        serde_json::json!({"status":"ok","text":"שלום. מה שלומך? להתראות.","language":"he","cost":0})
    );
    quiet(&mut macs, &relay, &registry).await;
    let lines = lines.take();
    let notes: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("audio note") || l.starts_with("audio qwen"))
        .collect();
    assert_eq!(notes, ["audio note: whisper"]);
    assert_eq!(judge_lines(&lines), [WHISPER_ONLY]);
    // Both note slots are free again.
    let slots = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        grant.slot.acquire_many(2),
    );
    drop(slots.await.expect("a note slot was kept").unwrap());
}

mod turns {
    use super::*;
    include!("audio_turns_tests.rs");
}
