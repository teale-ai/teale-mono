use teale_protocol::audio::{self, Frame, MAX_HELLO, MAX_PCM, MAX_REPLY, MAX_REQUEST};
use uuid::Uuid;

const EXAMPLES: &str = include_str!("fixtures/audio_relay_v1.jsonl");

#[test]
fn supplier_examples_round_trip_byte_for_byte() {
    for (line, limit) in
        EXAMPLES
            .lines()
            .zip([MAX_HELLO, MAX_REQUEST, MAX_REPLY, MAX_REPLY, MAX_REPLY])
    {
        let frame = Frame::decode(line.as_bytes(), limit).unwrap();
        assert!(frame.encode().unwrap() == line.as_bytes());
    }
}

#[test]
fn installed_mac_hello_and_result_keep_their_wire_format() {
    // ClusterMessage's labeled payloads, with a synthetic request UUID in the result.
    let hello = r#"{"audioHello":{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","languages":["pt","en"],"maxCost":0}}"#;
    let result = r#"{"audioResult":{"requestId":"00000000-0000-4000-8000-000000000001","text":"…","language":"pt"}}"#;
    for (json, limit) in [(hello, MAX_HELLO), (result, MAX_REPLY)] {
        let decoded = Frame::decode(json.as_bytes(), limit).unwrap();
        assert_eq!(decoded.encode().unwrap(), json.as_bytes());
    }
    let reversed = hello.replace(r#"["pt","en"]"#, r#"["en","pt"]"#);
    assert!(Frame::decode(reversed.as_bytes(), MAX_HELLO).is_ok());
}

#[test]
fn rejects_wrong_shape_duplicates_unknown_fields_and_truncation() {
    let hello = EXAMPLES.lines().next().unwrap();
    let request = EXAMPLES.lines().nth(1).unwrap();
    let result = EXAMPLES.lines().nth(2).unwrap();
    let cancel = EXAMPLES.lines().last().unwrap();
    for bad in [
        hello.replace("\"maxCost\":0", "\"maxCost\":0,\"maxCost\":1"),
        hello.replace("\"maxCost\":0", "\"maxCost\":1,\"maxCost\":0"),
        hello.replace("\"maxCost\":0", "\"maxCost\":1"),
        hello.replace("\"pt\",\"en\"", "\"pt\",\"pt\""),
        hello.replace("\"pt\",\"en\"", "\"pt\""),
        hello.replace("\"pt\",\"en\"", "\"pt\",\"en\",\"es\""),
        hello.replace("\"pt\",\"en\"", "\"pt\",\"es\""),
        hello.replace("\"pt\",\"en\"", "\"other\",\"en\""),
        hello.replace("audio.transcribe.v1", "chat"),
        hello.replace("whisper-large-v3-turbo", "teale/auto"),
        request.replace("AAA=", "AAA"),
        request.replace("AAA=", "AAB="),
        request.replace("AAA=", "AA=="),
        request.replace("AAA=", "AA!="),
        request.replace("-4000-", "-1000-"),
        request.replace("-8000-", "-0000-"),
        request.replace("00000001\"", "0000000A\""),
        request.replace("auto", "pt"),
        result.replace("\"pt\"", "7"),
        result.replace("\"pt\"", "null"),
        result.replace("\"language\"", "\"_0\":{},\"language\""),
        format!(
            "{{{},{} }}",
            &cancel[1..cancel.len() - 1],
            &cancel[1..cancel.len() - 1]
        ),
        cancel
            .replace("{\"requestId\":", "[")
            .replace("\"}}", "\"]}"),
        format!("{result}{{}}"),
        result[..result.len() - 1].to_owned(),
    ] {
        assert!(Frame::decode(bad.as_bytes(), MAX_REQUEST).is_err());
    }
    assert!(Frame::decode(&[0xff], MAX_REPLY).is_err());
}

#[test]
fn a_result_with_empty_or_blank_text_is_a_reply() {
    // Whisper heard nothing: the Mac replies `code=ok` with no text.
    let result = EXAMPLES.lines().nth(2).unwrap();
    for (json, text) in [
        ("", ""),
        (" ", " "),
        ("\\n\\t ", "\n\t "),
        ("\u{3000}", "\u{3000}"),
    ] {
        let line = result.replace("Olá.", json);
        let Ok(Frame::AudioResult {
            request_id,
            text: decoded,
            ..
        }) = Frame::decode(line.as_bytes(), MAX_REPLY)
        else {
            panic!("blank result did not decode")
        };
        assert!(request_id == "00000000-0000-4000-8000-000000000001" && decoded == text);
    }
    // The id check still holds, and the reply size bound still caps the text.
    let bad_id = result.replace("Olá.", "").replace("-4000-", "-1000-");
    assert!(Frame::decode(bad_id.as_bytes(), MAX_REPLY).is_err());
    let long = result.replace("Olá.", &" ".repeat(MAX_REPLY));
    assert!(Frame::decode(long.as_bytes(), MAX_REQUEST).is_err());
}

#[test]
fn a_result_in_any_language_decodes_but_a_hello_names_only_pt_and_en() {
    use audio::Language;
    // Whisper's language guess on a window without speech is arbitrary, and
    // the Mac sends "" when Whisper returns no result.
    let result = EXAMPLES.lines().nth(2).unwrap();
    for (text, code) in [
        ("", "nn"),
        ("", ""),
        ("Hola.", "es"),
        ("Olá.", "auto"),
        ("Olá.", "other"),
    ] {
        let line = result
            .replace("Olá.", text)
            .replace("\"pt\"", &format!("\"{code}\""));
        assert!(
            matches!(
                Frame::decode(line.as_bytes(), MAX_REPLY),
                Ok(Frame::AudioResult { language, text: t, .. }) if t == text && language == code
            ),
            "{code}"
        );
    }
    let hello = Frame::AudioHello {
        capability: audio::TASK.into(),
        model: audio::MODEL.into(),
        languages: vec![Language::Pt, Language::Other],
        max_cost: 0,
    };
    assert!(hello.encode().is_err());
}

#[test]
fn every_receiver_error_code_decodes_to_a_defined_failure() {
    use audio::{ErrorCode as C, Failure as F};
    // PR 419's AudioErrorCode at fd80aa93, word for word, and its failure.
    let receiver = [
        ("invalid_audio", C::InvalidAudio, F::Invalid),
        ("too_large", C::TooLarge, F::Invalid),
        ("unsupported_model", C::UnsupportedModel, F::Invalid),
        ("invalid_request_id", C::InvalidRequestId, F::Invalid),
        ("unsupported_language", C::UnsupportedLanguage, F::Invalid),
        ("model_unavailable", C::ModelUnavailable, F::Unavailable),
        ("busy", C::Busy, F::Unavailable),
        ("cancelled", C::Cancelled, F::Cancelled),
        ("encryption_required", C::EncryptionRequired, F::Invalid),
        ("not_authorized", C::NotAuthorized, F::Invalid),
        ("timeout", C::Timeout, F::Unavailable),
        ("internal", C::Internal, F::Unavailable),
        // Codes this gateway does not know: one generic failure.
        ("no_speech", C::Unknown, F::Unavailable),
        ("", C::Unknown, F::Unavailable),
    ];
    let id = "9f2c4e1a-3b5d-4c7e-8a9f-0b1c2d3e4f50";
    for (word, code, failure) in receiver {
        let line = format!("{{\"audioError\":{{\"requestId\":\"{id}\",\"code\":\"{word}\"}}}}");
        let Ok(Frame::AudioError {
            request_id,
            code: decoded,
        }) = Frame::decode(line.as_bytes(), MAX_REPLY)
        else {
            panic!("{word} did not decode")
        };
        assert!(
            request_id == id && decoded == code && decoded.failure() == failure,
            "{word}"
        );
        if code != C::Unknown {
            assert!(code.as_str() == word);
        }
    }
    assert!(C::ALL.len() == 13 && C::ALL.iter().filter(|c| **c != C::Unknown).count() == 12);
    // A non-string code is still an invalid frame, not a failure code.
    assert!(Frame::decode(
        format!("{{\"audioError\":{{\"requestId\":\"{id}\",\"code\":7}}}}").as_bytes(),
        MAX_REPLY
    )
    .is_err());
}

#[test]
fn audio_capability_is_read_from_registration_and_heartbeat() {
    use serde_json::json;
    let advert = json!([{"capability": "audio.transcribe.v1", "model": "whisper-large-v3-turbo", "languages": ["pt", "en"]}]);
    let registration =
        json!({"loadedModels": [], "isAvailable": true, "audioCapabilities": advert});
    assert!(audio::advertised(&registration));
    for no in [
        json!({"loadedModels": ["whisper-large-v3-turbo"]}),
        json!({"audioCapabilities": null}),
        json!({"audioCapabilities": []}),
        json!({"audioCapabilities": {"capability": "audio.transcribe.v1"}}),
        json!({"audioCapabilities": [{"capability": "audio.transcribe.v1", "model": "other"}]}),
        json!({"audioCapabilities": [{"capability": "chat", "model": "whisper-large-v3-turbo"}]}),
    ] {
        assert!(!audio::advertised(&no));
    }
    let heartbeat = |payload: serde_json::Value| serde_json::to_vec(&payload).unwrap();
    assert!(
        audio::heartbeat(&heartbeat(
            json!({"heartbeat": {"_0": {"audioCapabilities": advert}}})
        )) == Some(true)
    );
    assert!(
        audio::heartbeat(&heartbeat(
            json!({"heartbeat": {"audioCapabilities": advert}})
        )) == Some(true)
    );
    assert!(
        audio::heartbeat(&heartbeat(
            json!({"heartbeat": {"_0": {"loadedModels": []}}})
        )) == Some(false)
    );
    // A heartbeatAck is neither an advert nor a withdrawal, whatever it holds.
    assert!(audio::heartbeat(&heartbeat(
        json!({"heartbeatAck": {"_0": {"audioCapabilities": advert}}})
    ))
    .is_none());
    assert!(audio::heartbeat(&heartbeat(
        json!({"heartbeatAck": {"_0": {"loadedModels": []}}})
    ))
    .is_none());
    assert!(audio::heartbeat(&heartbeat(
        json!({"hello": {"_0": {"audioCapabilities": advert}}})
    ))
    .is_none());
    assert!(audio::heartbeat(b"not json").is_none());
    for line in EXAMPLES.lines() {
        assert!(audio::heartbeat(line.as_bytes()).is_none());
    }
}

#[test]
fn pcm_and_frame_limits() {
    let id = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
    for len in [0, 1, 3, MAX_PCM + 1, MAX_PCM + 2] {
        assert!(!audio::valid_pcm(len));
    }
    for len in [2, MAX_PCM] {
        let bytes = Frame::request(id, &vec![0; len]).unwrap().encode().unwrap();
        assert!(bytes.len() <= MAX_REQUEST);
        assert!(Frame::decode(&bytes, MAX_REQUEST).is_ok());
    }
    for (index, limit) in [(0, MAX_HELLO), (1, MAX_REQUEST), (2, MAX_REPLY)] {
        let mut data = EXAMPLES.lines().nth(index).unwrap().as_bytes().to_vec();
        data.resize(limit, b' ');
        assert!(Frame::decode(&data, limit).is_ok());
        data.push(b' ');
        assert!(Frame::decode(&data, limit).is_err());
    }
}

#[test]
fn explicit_mandarin_service_has_exact_wire_and_advert_contracts() {
    use audio::{Adverts, Service};
    use serde_json::json;
    let cases = include_str!("fixtures/audio_relay_v2.jsonl");
    for (line, limit) in
        cases
            .lines()
            .zip([MAX_HELLO, MAX_REQUEST, MAX_REPLY, MAX_REPLY, MAX_REPLY])
    {
        assert_eq!(
            Frame::decode(line.as_bytes(), limit)
                .unwrap()
                .encode()
                .unwrap(),
            line.as_bytes()
        );
    }
    let mut lines = cases.lines();
    let hello = lines.next().unwrap();
    let request = lines.next().unwrap();
    let decoded = Frame::decode(hello.as_bytes(), MAX_HELLO).unwrap();
    assert!(decoded.matches_hello(Service::QwenMandarin));
    assert!(!decoded.matches_hello(Service::Whisper));
    for wrong in [
        hello.replace(audio::QWEN_TASK, audio::TASK),
        hello.replace(audio::QWEN_MODEL, audio::MODEL),
        hello.replace(r#"["zh"]"#, r#"["zh","en"]"#),
        hello.replace("Cost\":0", "Cost\":1"),
        request.replace("zh", "auto"),
        request.replace(audio::QWEN_MODEL, audio::MODEL),
    ] {
        assert!(
            Frame::decode(wrong.as_bytes(), MAX_REQUEST).is_err(),
            "{wrong}"
        );
    }
    let id = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
    assert_eq!(
        Frame::request_for(Service::QwenMandarin, id, &[0, 0])
            .unwrap()
            .encode()
            .unwrap(),
        request.as_bytes()
    );
    let advert =
        json!({"capability":audio::QWEN_TASK,"model":audio::QWEN_MODEL,"languages":["zh"]});
    let read = |items| Adverts::read(&json!({"audioCapabilities":items}));
    assert!(read(json!([advert])).qwen);
    assert!(!read(json!([advert])).whisper);
    for wrong in [
        json!([]),
        json!([{"capability":audio::QWEN_TASK,"model":audio::QWEN_MODEL}]),
        json!([{"capability":audio::QWEN_TASK,"model":audio::QWEN_MODEL,"languages":["en","zh"]}]),
        json!([{"capability":audio::TASK,"model":audio::MODEL}, advert]),
    ] {
        assert!(!read(wrong).qwen);
    }
    assert!(!Adverts::read(&json!({"loadedModels":[audio::QWEN_MODEL]})).qwen);
}
