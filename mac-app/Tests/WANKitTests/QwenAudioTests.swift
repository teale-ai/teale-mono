import Foundation
import XCTest
import ClusterKit
import SharedTypes
import WANKit

final class QwenAudioTests: XCTestCase {
    private let id = "00000000-0000-4000-8000-000000000001"
    private let selected = "qwen3-asr-1.7b-8bit"

    func testStartupElectionAndSharedWireFixtures() throws {
        XCTAssertEqual(AudioSupplierProfile.configured([:]), .whisper)
        XCTAssertEqual(AudioSupplierProfile.configured(["TEALE_AUDIO_PROFILE": selected]), .qwenMandarin)
        XCTAssertNil(AudioSupplierProfile.configured(["TEALE_AUDIO_PROFILE": "typo"]))
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        let fixtures: [(ClusterMessage, String)] = [
            (.audioHello(for: .qwenMandarin),
             #"{"audioHello":{"capability":"audio.transcribe.v2","languages":["auto","zh"],"maxCost":0,"model":"qwen3-asr-1.7b-8bit"}}"#),
            (.audioRequest(requestId: id, model: selected, language: "zh", pcm: "AAA="),
             #"{"audioRequest":{"language":"zh","model":"qwen3-asr-1.7b-8bit","pcm":"AAA=","requestId":"00000000-0000-4000-8000-000000000001"}}"#),
            (.audioResult(requestId: id, text: "你好。", language: "zh"),
             #"{"audioResult":{"language":"zh","requestId":"00000000-0000-4000-8000-000000000001","text":"你好。"}}"#),
            (.audioHelloV1,
             #"{"audioHello":{"capability":"audio.transcribe.v1","languages":["pt","en"],"maxCost":0,"model":"whisper-large-v3-turbo"}}"#)
        ]
        for (frame, json) in fixtures {
            let data = Data(json.utf8)
            XCTAssertEqual(try encoder.encode(frame), data)
            XCTAssertEqual(try encoder.encode(ClusterMessage.decodeWire(data)), data)
        }
    }

    func testMismatchRejectedBeforePCMDecoding() throws {
        func refusal(_ model: String, _ language: String, _ profile: AudioSupplierProfile) -> String? {
            switch AudioTranscribeReceiver.validate(requestId: id, model: model, language: language, pcm: "%", profile: profile) {
            case .failure(let error): return error.code
            case .success: return nil
            }
        }
        XCTAssertEqual(refusal(selected, "zh", .whisper), AudioErrorCode.unsupportedModel)
        XCTAssertEqual(refusal(AudioTranscribeV1.model, "auto", .qwenMandarin), AudioErrorCode.unsupportedModel)
        for language in ["en", "yue", "zh-CN", "", "AUTO", "und"] {
            XCTAssertEqual(refusal(selected, language, .qwenMandarin), AudioErrorCode.unsupportedLanguage)
        }
        XCTAssertEqual(refusal(selected, "zh", .qwenMandarin), AudioErrorCode.invalidAudio)
        XCTAssertThrowsError(try AudioTranscribeReceiver.validate(requestId: "00000000-0000-1000-8000-000000000001",
                                                                 model: selected, language: "zh", pcm: "AAA=",
                                                                 profile: .qwenMandarin).get())
        let max = Data(count: AudioTranscribeV1.maxPCMBytes)
        let accepted = try AudioTranscribeReceiver.validate(requestId: id, model: selected, language: "zh",
                                                            pcm: max.base64EncodedString(), profile: .qwenMandarin).get()
        XCTAssertEqual(accepted.count, max.count)
        XCTAssertThrowsError(try AudioTranscribeReceiver.validate(requestId: id, model: selected, language: "zh",
                                                                  pcm: (max + Data(count: 2)).base64EncodedString(),
                                                                  profile: .qwenMandarin).get())
    }

    /// The five lines of the shared wire (design section 5), verbatim. The
    /// encoder's key order is not fixed on every platform, so each line is
    /// decoded, and its frame encoded with sorted keys equals the line with
    /// its keys sorted.
    func testAutoWireFixtureLines() throws {
        let auto = "00000000-0000-4000-8000-000000000002"
        let lines = [
            #"{"audioHello":{"capability":"audio.transcribe.v2","model":"qwen3-asr-1.7b-8bit","languages":["auto","zh"],"maxCost":0}}"#,
            #"{"audioRequest":{"requestId":"00000000-0000-4000-8000-000000000002","model":"qwen3-asr-1.7b-8bit","language":"auto","pcm":"AAA="}}"#,
            #"{"audioResult":{"requestId":"00000000-0000-4000-8000-000000000002","text":"Bom dia.","language":"pt"}}"#,
            #"{"audioResult":{"requestId":"00000000-0000-4000-8000-000000000002","text":"","language":"und"}}"#,
            #"{"audioError":{"requestId":"00000000-0000-4000-8000-000000000002","code":"internal"}}"#,
        ]
        let frames: [ClusterMessage] = [
            .audioHello(for: .qwenMandarin),
            .audioRequest(requestId: auto, model: selected, language: "auto", pcm: "AAA="),
            .audioResult(requestId: auto, text: "Bom dia.", language: "pt"),
            .audioResult(requestId: auto, text: "", language: QwenDetectedLanguage.undetermined),
            .audioError(requestId: auto, code: AudioErrorCode.internal),
        ]
        let sorted = [
            #"{"audioHello":{"capability":"audio.transcribe.v2","languages":["auto","zh"],"maxCost":0,"model":"qwen3-asr-1.7b-8bit"}}"#,
            #"{"audioRequest":{"language":"auto","model":"qwen3-asr-1.7b-8bit","pcm":"AAA=","requestId":"00000000-0000-4000-8000-000000000002"}}"#,
            #"{"audioResult":{"language":"pt","requestId":"00000000-0000-4000-8000-000000000002","text":"Bom dia."}}"#,
            #"{"audioResult":{"language":"und","requestId":"00000000-0000-4000-8000-000000000002","text":""}}"#,
            #"{"audioError":{"code":"internal","requestId":"00000000-0000-4000-8000-000000000002"}}"#,
        ]
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        for (line, (frame, keysSorted)) in zip(lines, zip(frames, sorted)) {
            let data = Data(line.utf8)
            XCTAssertEqual(try JSONSerialization.jsonObject(with: data) as? NSDictionary,
                           try JSONSerialization.jsonObject(with: Data(keysSorted.utf8)) as? NSDictionary)
            XCTAssertEqual(try encoder.encode(ClusterMessage.decodeWire(data)), Data(keysSorted.utf8))
            XCTAssertEqual(try encoder.encode(frame), Data(keysSorted.utf8))
            XCTAssertEqual(try encoder.encode(ClusterMessage.decodeWire(JSONEncoder().encode(frame))), Data(keysSorted.utf8))
        }
        XCTAssertEqual(AudioSupplierProfile.qwenMandarin.advert.languages, ["auto", "zh"])
    }

    func testAutoAcceptedAndOtherLanguagesRefused() throws {
        func refusal(_ language: String, _ pcm: String) -> String? {
            switch AudioTranscribeReceiver.validate(requestId: id, model: selected, language: language, pcm: pcm, profile: .qwenMandarin) {
            case .failure(let error): return error.code
            case .success: return nil
            }
        }
        XCTAssertNil(refusal("auto", "AAA="))
        XCTAssertNil(refusal("zh", "AAA="))
        XCTAssertEqual(refusal("auto", "%"), AudioErrorCode.invalidAudio)
        XCTAssertEqual(refusal("en", "AAA="), AudioErrorCode.unsupportedLanguage)
        XCTAssertEqual(refusal("pt", "AAA="), AudioErrorCode.unsupportedLanguage)
    }

    func testDetectedCodesAreTheThirtyOfTheWire() {
        let wire = "ar cs da de el en es fa fi fil fr hi hu id it ja ko mk ms nl pl pt ro ru sv th tr vi yue zh"
        XCTAssertEqual(QwenDetectedLanguage.codes, Set(wire.split(separator: " ").map(String.init)))
        XCTAssertEqual(QwenDetectedLanguage.codes.count, 30)
        XCTAssertEqual(QwenDetectedLanguage.undetermined, "und")
        XCTAssertFalse(QwenDetectedLanguage.codes.contains("tl"))
    }

    /// Stands in for the launcher on an `auto` request (no language).
    private struct AutoEngine: AudioTranscriber {
        let result: AudioTranscription
        func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
            guard language == nil, pcm16le == Data([0, 0]) else { throw AudioTranscriberError.unsupportedLanguage }
            return result
        }
    }

    func testAutoResultIsLabelledWithADetectedCodeOrUnd() async {
        let cases: [(String, String, Bool)] = [
            ("Bom dia.", "pt", true), ("你好。", "zh", true), ("Kumusta", "fil", true), ("", "und", true),
            ("text", "und", false), ("", "pt", false), ("text", "xx", false), ("text", "tl", false), ("text", "", false),
            ("text", "auto", false), (String(repeating: "界", count: 2731), "zh", false),
        ]
        for (text, language, accept) in cases {
            let receiver = AudioTranscribeReceiver(transcriber: AutoEngine(result: .init(text: text, language: language)),
                                                   log: { _ in }, profile: .qwenMandarin)
            let replied = expectation(description: "one reply")
            let expectedID = id
            await receiver.handle(.audioRequest(requestId: id, model: selected, language: "auto", pcm: "AAA="), fromPeer: "gw") { frame in
                switch frame {
                case .audioResult(let replyID, let value, let tag):
                    XCTAssertTrue(accept, "\(language)")
                    XCTAssertEqual(replyID, expectedID)
                    XCTAssertEqual(value, text)
                    XCTAssertEqual(tag, language)
                case .audioError(let replyID, let code):
                    XCTAssertFalse(accept, "\(language)")
                    XCTAssertEqual(replyID, expectedID)
                    XCTAssertEqual(code, AudioErrorCode.modelUnavailable)
                default: XCTFail("unexpected response type")
                }
                replied.fulfill()
            }
            await fulfillment(of: [replied], timeout: 2)
        }
    }

    private struct Engine: AudioTranscriber {
        let result: AudioTranscription
        func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
            guard language == "zh", pcm16le == Data([0, 0]) else { throw AudioTranscriberError.unsupportedLanguage }
            return result
        }
    }

    func testRequestResultPinAndLimits() async {
        for (text, language, accept) in [("你好。", "zh", true), ("", "zh", true),
                                         ("text", "en", false), (String(repeating: "界", count: 2731), "zh", false)] {
            let engine = Engine(result: .init(text: text, language: language))
            let receiver = AudioTranscribeReceiver(transcriber: engine, log: { _ in }, profile: .qwenMandarin)
            let replied = expectation(description: "one reply")
            let expectedID = id
            await receiver.handle(.audioRequest(requestId: id, model: selected, language: "zh", pcm: "AAA="), fromPeer: "gw") { frame in
                switch frame {
                case .audioResult(let replyID, let value, let tag):
                    XCTAssertTrue(accept)
                    XCTAssertEqual(replyID, expectedID)
                    XCTAssertEqual(value, text)
                    XCTAssertEqual(tag, "zh")
                case .audioError(let replyID, let code):
                    XCTAssertFalse(accept)
                    XCTAssertEqual(replyID, expectedID)
                    XCTAssertEqual(code, AudioErrorCode.modelUnavailable)
                default: XCTFail("unexpected response type")
                }
                replied.fulfill()
            }
            await fulfillment(of: [replied], timeout: 2)
        }
    }
}
