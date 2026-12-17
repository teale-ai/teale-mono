use teale_protocol::audio::{self, Frame, MAX_HELLO, MAX_PCM, MAX_REPLY, MAX_REQUEST};
use uuid::Uuid;

const EXAMPLES: &str = include_str!("fixtures/audio_relay_v1.jsonl");

#[test]
fn supplier_examples_round_trip_byte_for_byte() {
    for (line, limit) in EXAMPLES.lines().zip([MAX_HELLO, MAX_REQUEST, MAX_REPLY, MAX_REPLY, MAX_REPLY]) {
        let frame = Frame::decode(line.as_bytes(), limit).unwrap();
        assert!(frame.encode().unwrap() == line.as_bytes());
    }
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
        hello.replace("audio.transcribe.v1", "chat"),
        hello.replace("whisper-large-v3-turbo", "teale/auto"),
        request.replace("AAA=", "AAA"), request.replace("AAA=", "AAB="),
        request.replace("AAA=", "AA=="), request.replace("AAA=", "AA!="),
        request.replace("-4000-", "-1000-"), request.replace("-8000-", "-0000-"),
        request.replace("00000001\"", "0000000A\""), request.replace("auto", "pt"),
        result.replace("Olá.", " "), result.replace("\"pt\"", "\"auto\""),
        result.replace("\"language\"", "\"_0\":{},\"language\""),
        format!("{{{},{} }}", &cancel[1..cancel.len()-1], &cancel[1..cancel.len()-1]),
        cancel.replace("{\"requestId\":", "[").replace("\"}}", "\"]}"),
        format!("{result}{{}}"), result[..result.len()-1].to_owned(),
    ] {
        assert!(Frame::decode(bad.as_bytes(), MAX_REQUEST).is_err());
    }
    assert!(Frame::decode(&[0xff], MAX_REPLY).is_err());
}

#[test]
fn pcm_and_frame_limits() {
    let id = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
    for len in [0, 1, 3, MAX_PCM+1, MAX_PCM+2] {
        assert!(!audio::valid_pcm(len));
    }
    for len in [2, MAX_PCM] {
        let bytes = Frame::request(id, &vec![0;len]).unwrap().encode().unwrap();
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
