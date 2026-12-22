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
             #"{"audioHello":{"capability":"audio.transcribe.v2","languages":["zh"],"maxCost":0,"model":"qwen3-asr-1.7b-8bit"}}"#),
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
        for language in ["auto", "en", "yue", "zh-CN", ""] {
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
