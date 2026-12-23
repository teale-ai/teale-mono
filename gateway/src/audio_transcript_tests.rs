use super::{
    advertise, caps, pin_with_routes, relay_with_outbox, Peer, Registry, ReliabilityConfig,
    Warnings, PRIMARY,
};
use crate::handlers::audio_http::{post_short_note, Failure, TEST_TOKEN};
use axum::http::StatusCode;
use icu_properties::{props::GeneralCategory, CodePointMapData};
use serde_json::json;
use sha2::{Digest, Sha256};
use Failure::Unavailable;

const MAX_TEXT: usize = 1024 * 1024;

// Copied from cli/src/transcribe.rs lines 928–972.
/// Unicode general category Cf (format), as of Unicode 16.
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// Nonempty, bounded, tabs and line breaks folded to spaces, no control,
/// format or separator characters except a joiner inside a word
/// (reference lines 227-240). Accents and every other letter stay as sent.
fn transcript(value: &str) -> Result<String, Failure> {
    if value.chars().count() > MAX_TEXT || value.len() > MAX_TEXT {
        return Err(Unavailable);
    }
    let value: String = value
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if value.trim().is_empty() {
        return Err(Unavailable);
    }
    let chars: Vec<char> = value.chars().collect();
    for (index, c) in chars.iter().enumerate() {
        if matches!(c, '\u{200C}' | '\u{200D}')
            && index > 0
            && index + 1 < chars.len()
            && chars[index - 1].is_alphanumeric()
            && chars[index + 1].is_alphanumeric()
        {
            continue;
        }
        if c.is_control() || is_format(*c) || matches!(c, '\u{2028}' | '\u{2029}') {
            return Err(Unavailable);
        }
    }
    Ok(value)
}

/// Keeps the supplier fresh until dropped, as a live Mac's discover
/// responses do. The registry's 30-second staleness runs on the wall clock,
/// which one case on a loaded box can outlast.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn check_cases<S: AsRef<str>>(cases: impl IntoIterator<Item = (&'static str, S, S, bool)>) {
    let registry = Registry::new(ReliabilityConfig::default());
    let fresh = registry.clone();
    let _beat = Heartbeat(tokio::spawn(async move {
        loop {
            fresh.upsert_device(PRIMARY.into(), "synthetic".into(), caps(&[]));
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }));
    let (relay, out) = relay_with_outbox(&Default::default());
    let verifier = Sha256::digest(TEST_TOKEN).into();
    // No backup: with none to follow, the primary's setup is not cut to
    // 5 seconds, which a stand-in on a starved test thread can outlast.
    let (grants, _db) = pin_with_routes(&registry, &relay, verifier, Some(0), &[], &[]).unwrap();
    let grant = grants.0.iter().find(|g| g.verifier == verifier).unwrap();
    let mut wire = Peer::new(&registry, &relay, out);
    let warnings = Warnings::default();
    let _log = tracing::subscriber::set_default(warnings.clone());

    for (language, input, expected, dropped) in cases {
        let (input, expected) = (input.as_ref(), expected.as_ref());
        advertise(&registry, PRIMARY);
        let ((status, body), ()) = tokio::join!(
            post_short_note(grant),
            wire.answer(PRIMARY, 31, input, language)
        );
        assert_eq!(status, StatusCode::OK, "{input:?}");
        if expected.is_empty() {
            // The CLI accepts no_speech with empty text and null language before calling transcript.
            assert_eq!(
                body,
                json!({"status":"no_speech","text":"","language":null,"cost":0})
            );
        } else {
            assert_eq!(
                body,
                json!({"status":"ok","text":expected,"language":language,"cost":0}),
                "{input:?}"
            );
            assert_eq!(
                transcript(body["text"].as_str().unwrap()).unwrap(),
                expected
            );
        }
        let lines = warnings.take();
        if dropped {
            assert_eq!(
                lines,
                ["audio transcript: invisible characters removed"],
                "{input:?}"
            );
        } else {
            assert!(lines.is_empty(), "{input:?}: {lines:?}");
        }
    }
}

#[tokio::test]
async fn every_control_and_format_character_through_http() {
    let categories = CodePointMapData::<GeneralCategory>::new();
    let points = [GeneralCategory::Control, GeneralCategory::Format]
        .into_iter()
        .flat_map(|category| categories.iter_ranges_for_value(category).flatten());

    // Each reply puts one code point in all four positions in both scripts.
    // Both sentences have an ordinary space before the between-words position.
    let sentences = |edge: &str, in_word: &str| {
        format!("{edge}Rain fa{in_word}lls {edge}here.{edge} {edge}Снег и{in_word}дёт {edge}тихо.{edge}")
    };
    let cases = points.map(|point| {
        let ch = char::from_u32(point).unwrap();
        let mark = ch.to_string();
        let input = sentences(&mark, &mark);
        let (expected, dropped) = match ch {
            '\r' | '\n' | '\t' => (sentences(" ", " "), false),
            '\u{200c}' | '\u{200d}' => (sentences("", &mark), true),
            _ => (sentences("", ""), true),
        };
        ("en", input, expected.trim().to_owned(), dropped)
    });
    check_cases(cases).await;
}

#[tokio::test]
async fn transcript_cleaning_examples_through_http() {
    let tags: String = ('\u{e0020}'..='\u{e007f}').collect();
    let tagged = format!("The lid fits.{tags}");
    check_cases([
        ("th", "วันนี้\u{200b}ฝนตก", "วันนี้ฝนตก", true),
        ("ar", "الحرارة \u{061c}-٥ درجات.", "الحرارة -٥ درجات.", true),
        ("he", "נותרו 12\u{200f} דקות.", "נותרו 12 דקות.", true),
        ("hi", "कक्\u{200d}षा शुरू हुई।", "कक्षा शुरू हुई।", true),
        ("si", "වෘක්\u{200d}ෂය උසයි.", "වෘක්ෂය උසයි.", true),
        (
            "fa",
            "باران می\u{200c}بارد.",
            "باران می\u{200c}بارد.",
            false,
        ),
        (
            "en",
            "The sun\u{ad}flower opened.",
            "The sunflower opened.",
            true,
        ),
        ("en", "\u{feff}The gate opens.", "The gate opens.", true),
        (
            "en",
            "A \u{202b}\u{202e}\u{2067}red\u{2069}\u{202c}\u{202c} leaf.",
            "A red leaf.",
            true,
        ),
        ("en", tagged.as_str(), "The lid fits.", true),
        (
            "en",
            "Ice melts.\u{2028}Water drips.",
            "Ice melts. Water drips.",
            false,
        ),
        ("en", " Wait.\r\n\t\u{2029}Go. ", "Wait.    Go.", false),
        ("th", "\u{200b}", "", true),
        (
            "en",
            "a\u{ad}\u{200d}b c\u{200c}\u{ad}d e\u{200d}\u{200c}f",
            "ab cd ef",
            true,
        ),
    ])
    .await;
}
