import XCTest
import CryptoKit
import ClusterKit
import SharedTypes
@testable import WANKit

// MARK: - Helpers

/// Message kinds only (never payloads) for assertion messages.
func kinds(_ messages: [ClusterMessage]) -> String {
    messages.map { message -> String in
        switch message {
        case .audioHello: return "audioHello"
        case .audioRequest: return "audioRequest"
        case .audioResult: return "audioResult"
        case .audioError(_, let code): return "audioError(\(code))"
        case .audioCancel: return "audioCancel"
        default: return "other"
        }
    }.joined(separator: ",")
}

actor Replies {
    private(set) var messages: [ClusterMessage] = []
    func append(_ message: ClusterMessage) { messages.append(message) }
    var count: Int { messages.count }
}

final class LogLines: @unchecked Sendable {
    private let lock = NSLock()
    private var lines: [String] = []
    func append(_ line: String) { lock.lock(); lines.append(line); lock.unlock() }
    var all: [String] { lock.lock(); defer { lock.unlock() }; return lines }
}

/// Answers after `delayNanos`, or throws CancellationError when cancelled.
struct StubTranscriber: AudioTranscriber {
    var delayNanos: UInt64 = 0
    var text = "olá, tudo bem"
    var language = "pt"
    func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
        if delayNanos > 0 { try await Task.sleep(nanoseconds: delayNanos) }
        return AudioTranscription(text: text, language: language ?? self.language)
    }
}

func waitFor(_ replies: Replies, count: Int, timeout: TimeInterval = 5) async -> [ClusterMessage] {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await replies.count >= count { break }
        try? await Task.sleep(nanoseconds: 10_000_000)
    }
    return await replies.messages
}

private func jsonObject(_ data: Data) throws -> NSDictionary {
    try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? NSDictionary)
}

private let rid = "6f9619ff-8b86-d011-b42d-00c04fc964ff"
private let rid2 = "7f9619ff-8b86-d011-b42d-00c04fc964ff"
/// 4 bytes of PCM (two samples), base64.
private let pcm4 = Data([0x01, 0x00, 0xFF, 0x7F]).base64EncodedString()
private let model = "whisper-large-v3-turbo"

final class AudioTranscribeTests: XCTestCase {

    // MARK: - Wire format: encode

    /// Every new message, encoded by the plain JSONEncoder the WAN transports
    /// use, equals the agreed JSON: payload fields directly under the case
    /// key, no `_0` wrapper.
    func testEncodeEveryAudioMessageExactly() throws {
        let cases: [(ClusterMessage, String)] = [
            (.audioHelloV1,
             #"{"audioHello":{"capability":"audio.transcribe.v1","languages":["pt","en"],"maxCost":0,"model":"whisper-large-v3-turbo"}}"#),
            (.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4),
             #"{"audioRequest":{"language":"auto","model":"whisper-large-v3-turbo","pcm":"AQD/fw==","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}"#),
            (.audioResult(requestId: rid, text: "olá", language: "pt"),
             #"{"audioResult":{"language":"pt","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff","text":"olá"}}"#),
            (.audioError(requestId: rid, code: "busy"),
             #"{"audioError":{"code":"busy","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}"#),
            (.audioCancel(requestId: rid),
             #"{"audioCancel":{"requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}"#),
        ]
        let sorted = JSONEncoder()
        sorted.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        for (message, expected) in cases {
            // Byte-exact with sorted keys.
            let sortedJSON = String(decoding: try sorted.encode(message), as: UTF8.self)
            XCTAssertTrue(sortedJSON == expected, "the sorted JSON differs from the agreed form")
            // The transports' plain encoder: the same JSON object, no `_0`.
            let plain = try JSONEncoder().encode(message)
            XCTAssertEqual(try jsonObject(plain), try jsonObject(Data(expected.utf8)))
            XCTAssertFalse(String(decoding: plain, as: UTF8.self).contains("_0"))
        }
    }

    // MARK: - Wire format: decode

    func testDecodeEveryAudioMessage() throws {
        let hello = try ClusterMessage.decodeWire(Data(#"{"audioHello":{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","languages":["pt","en"],"maxCost":0}}"#.utf8))
        guard case .audioHello(let capability, let m, let languages, let maxCost) = hello else { return XCTFail("not audioHello") }
        XCTAssertEqual(capability, "audio.transcribe.v1"); XCTAssertEqual(m, model)
        XCTAssertEqual(languages, ["pt", "en"]); XCTAssertEqual(maxCost, 0)

        let request = try ClusterMessage.decodeWire(Data(#"{"audioRequest":{"requestId":"\#(rid)","model":"whisper-large-v3-turbo","language":"auto","pcm":"\#(pcm4)"}}"#.utf8))
        guard case .audioRequest(let requestId, let reqModel, let language, let pcm) = request else { return XCTFail("not audioRequest") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(reqModel, model); XCTAssertEqual(language, "auto"); XCTAssertEqual(pcm, pcm4)

        let result = try ClusterMessage.decodeWire(Data(#"{"audioResult":{"requestId":"\#(rid)","text":"…","language":"pt"}}"#.utf8))
        guard case .audioResult(let resId, let text, let resLang) = result else { return XCTFail("not audioResult") }
        XCTAssertEqual(resId, rid); XCTAssertEqual(text, "…"); XCTAssertEqual(resLang, "pt")

        let error = try ClusterMessage.decodeWire(Data(#"{"audioError":{"requestId":"\#(rid)","code":"cancelled"}}"#.utf8))
        guard case .audioError(let errId, let code) = error else { return XCTFail("not audioError") }
        XCTAssertEqual(errId, rid); XCTAssertEqual(code, "cancelled")

        let cancel = try ClusterMessage.decodeWire(Data(#"{"audioCancel":{"requestId":"\#(rid)"}}"#.utf8))
        guard case .audioCancel(let cancelId) = cancel else { return XCTFail("not audioCancel") }
        XCTAssertEqual(cancelId, rid)
    }

    /// The `_0`-wrapped shape (Swift's default for unlabeled cases, which the
    /// Rust encoder emits for the older cases) decodes too.
    func testDecodeAudioMessageWrappedInUnderscoreZero() throws {
        let request = try ClusterMessage.decodeWire(Data(#"{"audioRequest":{"_0":{"requestId":"\#(rid)","model":"whisper-large-v3-turbo","language":"auto","pcm":"\#(pcm4)"}}}"#.utf8))
        guard case .audioRequest(let requestId, _, _, let pcm) = request else { return XCTFail("not audioRequest") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(pcm, pcm4)
        let cancel = try ClusterMessage.decodeWire(Data(#"{"audioCancel":{"_0":{"requestId":"\#(rid)"}}}"#.utf8))
        guard case .audioCancel(let cancelId) = cancel else { return XCTFail("not audioCancel") }
        XCTAssertEqual(cancelId, rid)
    }

    /// decodeWire leaves every other message as the default decoding has it.
    func testDecodeWireDoesNotChangeOtherMessages() throws {
        let data = Data(#"{"socksClose":{"_0":{"streamID":"\#(rid.uppercased())"}}}"#.utf8)
        guard case .socksClose(let p) = try ClusterMessage.decodeWire(data) else { return XCTFail("not socksClose") }
        XCTAssertEqual(p.streamID.uuidString, rid.uppercased())
        XCTAssertThrowsError(try ClusterMessage.decodeWire(Data(#"{"socksClose":{"streamID":"\#(rid)"}}"#.utf8)))
    }

    // MARK: - Limits

    private func code(_ requestId: String = rid, model: String = model, language: String = "auto", pcm: String) -> String? {
        switch AudioTranscribeReceiver.validate(requestId: requestId, model: model, language: language, pcm: pcm) {
        case .success: return nil
        case .failure(let refusal): return refusal.code
        }
    }

    func testLimits() {
        XCTAssertNil(code(pcm: Data(count: 960_000).base64EncodedString()), "960,000 bytes is the limit, allowed")
        XCTAssertNil(code(pcm: pcm4))
        XCTAssertEqual(code(pcm: Data(count: 960_002).base64EncodedString()), "too_large")
        XCTAssertEqual(code(pcm: Data(count: 3).base64EncodedString()), "invalid_audio", "odd byte count")
        XCTAssertEqual(code(pcm: Data(count: 959_999).base64EncodedString()), "invalid_audio", "odd byte count")
        XCTAssertEqual(code(pcm: ""), "invalid_audio", "empty")
        XCTAssertEqual(code(pcm: "not base64!"), "invalid_audio", "bad base64")
        XCTAssertEqual(code(pcm: "AQD/fw="), "invalid_audio", "truncated base64")
        XCTAssertEqual(code(model: "whisper-large-v3", pcm: pcm4), "unsupported_model")
        XCTAssertEqual(code(model: "glm-5.2", pcm: pcm4), "unsupported_model")
        XCTAssertEqual(code("not-a-uuid", pcm: pcm4), "invalid_request_id")
        XCTAssertEqual(code(rid.uppercased(), pcm: pcm4), "invalid_request_id", "upper-case id")
        XCTAssertEqual(code(language: "pt-BR", pcm: pcm4), "unsupported_language")
        XCTAssertNil(code(language: "pt", pcm: pcm4))
        XCTAssertNil(code(language: "en", pcm: pcm4))
    }

    func testRefusalsReplyWithAudioError() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in })
        let replies = Replies()
        let cases: [(String, String, String)] = [  // (model, pcm, expected code)
            (model, Data(count: 3).base64EncodedString(), "invalid_audio"),
            (model, Data(count: 960_002).base64EncodedString(), "too_large"),
            (model, "", "invalid_audio"),
            (model, "%%%", "invalid_audio"),
            ("gpt-4o-transcribe", pcm4, "unsupported_model"),
        ]
        for (m, pcm, _) in cases {
            await receiver.handle(.audioRequest(requestId: rid, model: m, language: "auto", pcm: pcm), fromPeer: "gw") { await replies.append($0) }
        }
        let got = await replies.messages
        XCTAssertEqual(got.count, cases.count)
        for (message, (_, _, expected)) in zip(got, cases) {
            guard case .audioError(let requestId, let code) = message else { XCTFail("expected audioError, got \(kinds([message]))"); continue }
            XCTAssertEqual(requestId, rid)
            XCTAssertEqual(code, expected)
        }
        let running = await receiver.runningRequestId
        XCTAssertNil(running, "a refused request never runs")
    }

    // MARK: - Jobs

    func testRequestReturnsResultWithSameRequestId() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in })
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1)
        guard case .audioResult(let requestId, let text, let language)? = got.first else { return XCTFail("expected audioResult, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(text, "olá, tudo bem"); XCTAssertEqual(language, "pt")
    }

    func testSecondRequestWhileRunningIsBusy() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 500_000_000), log: { _ in })
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        await receiver.handle(.audioRequest(requestId: rid2, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 2)
        XCTAssertEqual(got.count, 2)
        guard case .audioError(let busyId, let code)? = got.first else { return XCTFail("expected busy first, got \(kinds(got))") }
        XCTAssertEqual(busyId, rid2); XCTAssertEqual(code, "busy")
        guard got.count == 2, case .audioResult(let resultId, _, _) = got[1] else { return XCTFail("expected the first job's result") }
        XCTAssertEqual(resultId, rid)
    }

    func testCancelStopsJobAndRepliesCancelled() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 5_000_000_000), log: { _ in })
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let started = Date()
        await receiver.handle(.audioCancel(requestId: rid), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1)
        guard case .audioError(let requestId, let code)? = got.first else { return XCTFail("expected audioError, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(code, "cancelled")
        // The job really stops (slot frees long before the 5 s stub delay)
        // and sends nothing more.
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(started) < 2 {
            try? await Task.sleep(nanoseconds: 10_000_000)
            running = await receiver.runningRequestId
        }
        XCTAssertNil(running)
        XCTAssertLessThan(Date().timeIntervalSince(started), 2)
        let after = await waitFor(replies, count: 2, timeout: 0.3)
        XCTAssertEqual(after.count, 1, "no audioResult after a cancel")
    }

    func testCancelFromAnotherPeerOrUnknownIdIsIgnored() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 300_000_000), log: { _ in })
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        await receiver.handle(.audioCancel(requestId: rid), fromPeer: "someone-else") { await replies.append($0) }
        await receiver.handle(.audioCancel(requestId: rid2), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1)
        guard case .audioResult(let requestId, _, _)? = got.first else { return XCTFail("the job should finish, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid)
    }

    func testDisconnectStopsJobWithoutReply() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 5_000_000_000), log: { _ in })
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        await receiver.peerDisconnected("gw")
        let started = Date()
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(started) < 2 {
            try? await Task.sleep(nanoseconds: 10_000_000)
            running = await receiver.runningRequestId
        }
        XCTAssertNil(running, "the job stops on disconnect")
        let got = await waitFor(replies, count: 1, timeout: 0.3)
        XCTAssertTrue(got.isEmpty, "nothing is sent to a closed connection")
        // The slot is free again: a new request runs.
        await receiver.handle(.audioRequest(requestId: rid2, model: model, language: "auto", pcm: pcm4), fromPeer: "gw2") { _ in }
        let next = await receiver.runningRequestId
        XCTAssertEqual(next, rid2)
    }

    /// The end of an OLDER connection from the same node does not stop a job
    /// that came on a newer one; the end of its own connection does.
    func testDisconnectMatchesTheJobsConnection() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 5_000_000_000), log: { _ in })
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw", connection: "session-B") { _ in }
        await receiver.peerDisconnected("gw", connection: "session-A")
        let stillRunning = await receiver.runningRequestId
        XCTAssertEqual(stillRunning, rid)
        await receiver.peerDisconnected("gw", connection: "session-B")
        let started = Date()
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(started) < 2 {
            try? await Task.sleep(nanoseconds: 10_000_000)
            running = await receiver.runningRequestId
        }
        XCTAssertNil(running)
    }

    /// A runner that does not return in time: the job times out with
    /// audioError `timeout` (once), and the slot frees when the cancelled
    /// runner returns.
    func testJobTimeoutFreesTheSlot() async {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 30_000_000_000), log: { _ in }, jobTimeout: 0.2)
        let replies = Replies()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1, timeout: 3)
        guard case .audioError(let requestId, let code)? = got.first else { return XCTFail("expected timeout, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(code, "timeout")
        let started = Date()
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(started) < 2 {
            try? await Task.sleep(nanoseconds: 10_000_000)
            running = await receiver.runningRequestId
        }
        XCTAssertNil(running)
        let all = await waitFor(replies, count: 2, timeout: 0.3)
        XCTAssertEqual(all.count, 1, "exactly one reply for the attempt")
        await receiver.handle(.audioRequest(requestId: rid2, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { _ in }
        let next = await receiver.runningRequestId
        XCTAssertEqual(next, rid2)
    }

    func testLogsCarryNoAudioOrTranscript() async {
        let lines = LogLines()
        let secret = "frase secreta de teste"
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(text: secret), log: { lines.append($0) })
        let replies = Replies()
        let audio = Data((0..<4000).map { UInt8($0 % 251) })
        let b64 = audio.base64EncodedString()
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: b64), fromPeer: "gw") { await replies.append($0) }
        _ = await waitFor(replies, count: 1)
        await receiver.handle(.audioRequest(requestId: rid, model: model, language: "auto", pcm: "AQD"), fromPeer: "gw") { await replies.append($0) }
        _ = await waitFor(replies, count: 2)
        let all = lines.all
        XCTAssertFalse(all.isEmpty)
        for line in all {
            XCTAssertFalse(line.contains(secret), "transcript in log: \(line)")
            XCTAssertFalse(line.contains(String(b64.prefix(16))), "audio in log: \(line)")
            XCTAssertFalse(line.contains("AQD"), "audio in log: \(line)")
        }
        XCTAssertTrue(all.contains { $0.contains("requestId=\(rid)") && $0.contains("bytes=4000") && $0.contains("code=ok") && $0.contains("duration_ms=") })
    }

    // MARK: - WANManager routing and advert

    func testWANManagerWithoutModelRepliesModelUnavailable() async {
        let manager = WANManager()
        let replies = Replies()
        await manager.handleAudioMessage(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let got = await replies.messages
        guard case .audioError(let requestId, let code)? = got.first else { return XCTFail("expected audioError, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(code, "model_unavailable")
        XCTAssertNil(manager.advertisedAudioCapabilities)
    }

    func testWANManagerAdvertisesOnlyWhileReceiverInstalled() async {
        let manager = WANManager()
        XCTAssertNil(manager.advertisedAudioCapabilities)
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        XCTAssertEqual(manager.advertisedAudioCapabilities, [AudioCapabilityAdvert(capability: "audio.transcribe.v1", model: "whisper-large-v3-turbo", languages: ["pt", "en"])])

        let replies = Replies()
        await manager.handleAudioMessage(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1)
        guard case .audioResult(let requestId, _, _)? = got.first else { return XCTFail("expected audioResult, got \(kinds(got))") }
        XCTAssertEqual(requestId, rid)

        await manager.setAudioReceiver(nil)
        XCTAssertNil(manager.advertisedAudioCapabilities)
    }

    func testAdvertFieldsEncodeOnlyWhenServing() throws {
        let hardware = HardwareCapability(chipFamily: .unknown, chipName: "Test", totalRAMGB: 0, gpuCoreCount: 0, memoryBandwidthGBs: 0, tier: .tier4)
        let sorted = JSONEncoder()
        sorted.outputFormatting = [.sortedKeys]
        let advertJSON = #""audioCapabilities":[{"capability":"audio.transcribe.v1","languages":["pt","en"],"model":"whisper-large-v3-turbo"}]"#

        let serving = String(decoding: try sorted.encode(NodeCapabilities(hardware: hardware, audioCapabilities: [AudioTranscribeV1.advert])), as: UTF8.self)
        XCTAssertTrue(serving.contains(advertJSON), serving)
        let idle = String(decoding: try sorted.encode(NodeCapabilities(hardware: hardware)), as: UTF8.self)
        XCTAssertFalse(idle.contains("audioCapabilities"), idle)

        let beat = String(decoding: try sorted.encode(ClusterMessage.heartbeat(HeartbeatPayload(deviceID: UUID(), audioCapabilities: [AudioTranscribeV1.advert]))), as: UTF8.self)
        XCTAssertTrue(beat.contains(advertJSON), beat)
        let quiet = String(decoding: try sorted.encode(ClusterMessage.heartbeat(HeartbeatPayload(deviceID: UUID()))), as: UTF8.self)
        XCTAssertFalse(quiet.contains("audioCapabilities"), quiet)
        print("ADVERT \(advertJSON)")

        let decoded = try JSONDecoder().decode(NodeCapabilities.self, from: try JSONEncoder().encode(NodeCapabilities(hardware: hardware)))
        XCTAssertNil(decoded.audioCapabilities)
    }

    func testTrustedRelayKeysComeFromConfiguration() {
        let key = String(repeating: "ab", count: 32)
        let defaults = UserDefaults(suiteName: "AudioTranscribeTests-\(UUID().uuidString)")!
        XCTAssertEqual(WANManager.configuredTrustedRelayKeys([:], defaults: defaults), [])
        XCTAssertEqual(WANManager.configuredTrustedRelayKeys(["TEALE_RELAY_TRUSTED_WG_KEYS": "\(key.uppercased()), nothex"], defaults: defaults), [key])
        defaults.set(key, forKey: "teale.relay.trustedWGKeys")
        XCTAssertEqual(WANManager.configuredTrustedRelayKeys([:], defaults: defaults), [key])
    }
}

// MARK: - Relay session: Noise responder, plaintext refusal, logs

/// Bytes the Mac side writes to the relay session.
actor RelayWire {
    private(set) var sent: [Data] = []
    private(set) var closed = false
    func send(_ data: Data) { sent.append(data) }
    func close() { closed = true }
    var count: Int { sent.count }
}

func waitForSent(_ wire: RelayWire, count: Int, timeout: TimeInterval = 5) async -> [Data] {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await wire.count >= count { break }
        try? await Task.sleep(nanoseconds: 10_000_000)
    }
    return await wire.sent
}

func keyHex(_ key: Curve25519.KeyAgreement.PublicKey) -> String {
    key.rawRepresentation.map { String(format: "%02x", $0) }.joined()
}

/// A local stand-in for the gateway: Noise_IK initiator with throwaway keys.
struct GatewayStandIn {
    let identity = WANNodeIdentity()
    var nodeID: String { identity.nodeID }
    var staticKeyHex: String { keyHex(identity.keyAgreementPublicKey) }

    /// Run the handshake against `connection` (the Mac's responder); returns
    /// the gateway's transport session.
    func handshake(with connection: RelayPeerConnection, macIdentity: WANNodeIdentity, wire: RelayWire) async throws -> NoiseSession {
        let (msg1, state) = try NoiseHandshake.initiatorBegin(
            localStatic: identity.keyAgreementPrivateKey,
            remoteStaticPublic: macIdentity.keyAgreementPublicKey
        )
        let before = await wire.count
        await connection.receiveRelayedClusterMessage(Data([0x01]) + msg1)
        let sent = await waitForSent(wire, count: before + 1)
        guard sent.count > before, sent[before].first == 0x02 else {
            throw NoiseError.handshakeFailed("no 0x02 reply from the Mac")
        }
        return NoiseSession(keys: try NoiseHandshake.initiatorFinish(state: state, message2: Data(sent[before].dropFirst())))
    }
}

final class RelayAudioSessionTests: XCTestCase {
    override func tearDown() {
        RelayPeerConnection.logSink = nil
        super.tearDown()
    }

    private func makeConnection(mac: WANNodeIdentity, gatewayNodeID: String, wire: RelayWire) -> RelayPeerConnection {
        RelayPeerConnection(
            sessionID: UUID().uuidString, remoteNodeID: gatewayNodeID, localIdentity: mac,
            send: { await wire.send($0) }, close: { _ in await wire.close() })
    }

    /// Gateway initiates; the Mac authenticates its static key (configured
    /// trust), replies 0x02, then sends audioHello as the FIRST encrypted
    /// message; one JSON object per encrypted message, no length prefix.
    func testGatewayHandshakeThenAudioHelloThenEncryptedJob() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)

        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        await manager.configureRelayResponder(connection)

        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
        let encryptedOn = await connection.isEncrypted
        XCTAssertTrue(encryptedOn)
        let remoteKey = await connection.remoteStaticKeyHex
        XCTAssertEqual(remoteKey, gateway.staticKeyHex)

        // audioHello, encrypted, is the next thing on the wire.
        let sent = await waitForSent(wire, count: 2)
        XCTAssertEqual(sent.count, 2)
        let helloJSON = try session.decrypt(sent[1])
        XCTAssertEqual(helloJSON.first, UInt8(ascii: "{"), "one JSON object per message, no length prefix")
        let hello = try JSONSerialization.jsonObject(with: helloJSON) as? NSDictionary
        XCTAssertEqual(hello, try JSONSerialization.jsonObject(with: Data(#"{"audioHello":{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","languages":["pt","en"],"maxCost":0}}"#.utf8)) as? NSDictionary)

        // The gateway sends an encrypted audioRequest; the Mac answers encrypted.
        let stream = await connection.incomingMessages
        let reader = Task { () -> ClusterMessage? in
            for await message in stream { return message }
            return nil
        }
        let request = try JSONEncoder().encode(ClusterMessage.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4))
        await connection.receiveRelayedClusterMessage(try session.encrypt(request))
        let inbound = await reader.value
        guard let inbound, case .audioRequest = inbound else { return XCTFail("audioRequest not delivered, got \(inbound.map { kinds([$0]) } ?? "nothing")") }
        await manager.handleAudioMessage(inbound, on: .relayed(connection), fromPeer: gateway.nodeID)

        let all = await waitForSent(wire, count: 3)
        XCTAssertEqual(all.count, 3)
        let resultJSON = try session.decrypt(all[2])
        XCTAssertEqual(resultJSON.first, UInt8(ascii: "{"))
        guard case .audioResult(let requestId, let text, let language) = try ClusterMessage.decodeWire(resultJSON) else {
            return XCTFail("expected audioResult")
        }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(text, "olá, tudo bem"); XCTAssertEqual(language, "pt")
        XCTAssertFalse(String(decoding: resultJSON, as: UTF8.self).contains("_0"))
    }

    func testQwenOnlyEndpointPinsFirstHelloAndRejectsLegacyClient() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager(audioProfile: .qwenMandarin)
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(text: "你好。"), log: { _ in }, profile: .qwenMandarin)
        await manager.setAudioReceiver(receiver)
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        XCTAssertEqual(manager.advertisedAudioCapabilities, [.init(capability: "audio.transcribe.v2", model: "qwen3-asr-1.7b-8bit", languages: ["auto", "zh"])])
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
        let sent = await waitForSent(wire, count: 2)
        guard sent.count == 2 else { return XCTFail("expected one hello") }
        let hello = try ClusterMessage.decodeWire(session.decrypt(sent[1]))
        guard case .audioHello("audio.transcribe.v2", "qwen3-asr-1.7b-8bit", ["auto", "zh"], 0) = hello else {
            return XCTFail("wrong hello")
        }
        let id = "00000000-0000-4000-8000-000000000001"
        let transport = WANTransportConnection.relayed(connection)
        await manager.handleAudioMessage(.audioRequest(requestId: id, model: model, language: "auto", pcm: "%"),
                                         on: transport, fromPeer: gateway.nodeID)
        let refused = await waitForSent(wire, count: 3)
        guard refused.count == 3, case .audioError(id, "unsupported_model") = try ClusterMessage.decodeWire(session.decrypt(refused[2])) else {
            return XCTFail("legacy request ran on Qwen endpoint")
        }
        await manager.handleAudioMessage(.audioRequest(requestId: id, model: "qwen3-asr-1.7b-8bit", language: "zh", pcm: "AAA="),
                                         on: transport, fromPeer: gateway.nodeID)
        let done = await waitForSent(wire, count: 4)
        guard done.count == 4, case .audioResult(id, "你好。", "zh") = try ClusterMessage.decodeWire(session.decrypt(done[3])) else {
            return XCTFail("expected the agreed result")
        }
        await manager.setAudioReceiver(nil)
        XCTAssertNil(manager.advertisedAudioCapabilities)
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), profile: .qwenMandarin, isReady: { false }))
        XCTAssertNil(manager.advertisedAudioCapabilities)
    }

    func testQwenEndpointAnswersAutoWithTheDetectedCode() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager(audioProfile: .qwenMandarin)
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(text: "Bom dia."), log: { _ in },
                                                               profile: .qwenMandarin))
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
        _ = await waitForSent(wire, count: 2)
        let id = "00000000-0000-4000-8000-000000000002"
        await manager.handleAudioMessage(.audioRequest(requestId: id, model: "qwen3-asr-1.7b-8bit", language: "auto", pcm: "AAA="),
                                         on: .relayed(connection), fromPeer: gateway.nodeID)
        let done = await waitForSent(wire, count: 3)
        guard done.count == 3, case .audioResult(id, "Bom dia.", "pt") = try ClusterMessage.decodeWire(session.decrypt(done[2])) else {
            return XCTFail("expected the detected code")
        }
    }

    func testSessionOpenedBeforeQwenReadinessCannotCarryQwenAudio() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager(audioProfile: .qwenMandarin)
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), profile: .qwenMandarin))
        await manager.handleAudioMessage(.audioRequest(requestId: "00000000-0000-4000-8000-000000000001", model: "qwen3-asr-1.7b-8bit", language: "zh", pcm: "AAA="),
                                         on: .relayed(connection), fromPeer: gateway.nodeID)
        let sent = await waitForSent(wire, count: 2)
        guard sent.count == 2, case .audioError(_, "not_authorized") = try ClusterMessage.decodeWire(session.decrypt(sent[1])) else {
            return XCTFail("unnegotiated session accepted audio")
        }
    }

    /// A full-size segment (960,000 PCM bytes = 30 s) crosses the encrypted
    /// relay session, and the relayData frame that carries it fits the Mac's
    /// 4 MiB WebSocket message limit.
    func testFullSizeSegmentOverEncryptedSession() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)

        let pcm = Data((0..<960_000).map { UInt8(truncatingIfNeeded: $0 &* 31) })
        let requestJSON = try JSONEncoder().encode(ClusterMessage.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm.base64EncodedString()))
        let encrypted = try session.encrypt(requestJSON)
        let frame = try JSONEncoder().encode(RelayMessage.relayData(RelayMessage.RelayDataPayload(
            fromNodeID: gateway.nodeID, toNodeID: mac.nodeID, sessionID: UUID().uuidString, data: encrypted)))
        print("FULLSIZE pcm_bytes=\(pcm.count) request_json_bytes=\(requestJSON.count) encrypted_bytes=\(encrypted.count) relay_frame_bytes=\(frame.count)")
        XCTAssertGreaterThan(frame.count, 1024 * 1024, "over URLSession's default 1 MiB")
        XCTAssertLessThan(frame.count, 4 * 1024 * 1024, "within the raised 4 MiB limit")

        let stream = await connection.incomingMessages
        let pump = Task {
            for await message in stream {
                await manager.handleAudioMessage(message, on: .relayed(connection), fromPeer: gateway.nodeID)
            }
        }
        defer { pump.cancel() }
        await connection.receiveRelayedClusterMessage(encrypted)
        let sent = await waitForSent(wire, count: 3)
        XCTAssertEqual(sent.count, 3)
        guard sent.count == 3, case .audioResult(let requestId, _, _) = try ClusterMessage.decodeWire(try session.decrypt(sent[2])) else {
            return XCTFail("expected audioResult")
        }
        XCTAssertEqual(requestId, rid)
    }

    /// A stray or replayed 0x01 packet on an established session is dropped;
    /// the session keeps its keys and keeps working.
    func testStrayHandshakePacketDoesNotBreakEstablishedSession() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)

        // Replay of the gateway's own message 1 shape, and garbage.
        let (replayed, _) = try NoiseHandshake.initiatorBegin(localStatic: gateway.identity.keyAgreementPrivateKey, remoteStaticPublic: mac.keyAgreementPublicKey)
        await connection.receiveRelayedClusterMessage(Data([0x01]) + replayed)
        await connection.receiveRelayedClusterMessage(Data([0x01, 0x02, 0x03]))
        let after = await wire.count
        XCTAssertEqual(after, 1, "no second handshake reply")

        let stream = await connection.incomingMessages
        let reader = Task { () -> ClusterMessage? in
            for await message in stream { return message }
            return nil
        }
        await connection.receiveRelayedClusterMessage(try session.encrypt(try JSONEncoder().encode(ClusterMessage.audioCancel(requestId: rid))))
        guard case .audioCancel(let requestId)? = await reader.value else { return XCTFail("the session no longer decrypts") }
        XCTAssertEqual(requestId, rid)
    }

    /// An initiator whose static key is not a configured trusted key: no
    /// reply, nothing encrypted, the session itself left as it was.
    func testUntrustedInitiatorIsRefused() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [String(repeating: "00", count: 32)]
        await manager.configureRelayResponder(connection)

        let (msg1, _) = try NoiseHandshake.initiatorBegin(localStatic: gateway.identity.keyAgreementPrivateKey, remoteStaticPublic: mac.keyAgreementPublicKey)
        await connection.receiveRelayedClusterMessage(Data([0x01]) + msg1)
        let sent = await waitForSent(wire, count: 1, timeout: 0.5)
        XCTAssertTrue(sent.isEmpty, "no handshake reply to an untrusted initiator")
        let encrypted = await connection.isEncrypted
        XCTAssertFalse(encrypted)
        let authenticated = await connection.initiatorAuthenticated
        XCTAssertFalse(authenticated)
        let closed = await wire.closed
        XCTAssertFalse(closed, "the session is not torn down")
    }

    /// Audio on a session the trusted gateway did not authenticate (here a
    /// plaintext relay session reaching the manager) never reaches the
    /// receiver.
    func testAudioOnUnauthenticatedSessionNeverRuns() async throws {
        let wire = RelayWire()
        let connection = makeConnection(mac: WANNodeIdentity(), gatewayNodeID: "some-peer", wire: wire)
        let manager = WANManager()
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(delayNanos: 1_000_000_000), log: { _ in })
        await manager.setAudioReceiver(receiver)
        await manager.handleAudioMessage(.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4), on: .relayed(connection), fromPeer: "some-peer")
        let running = await receiver.runningRequestId
        XCTAssertNil(running)
        let sent = await wire.sent
        XCTAssertTrue(sent.isEmpty, "nothing audio goes out on a plaintext session")
    }

    /// A send issued while the responder handshake is in flight waits for
    /// it: it leaves encrypted, after message 2 and after audioHello.
    func testSendsWaitForTheResponderHandshake() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = RelayPeerConnection(
            sessionID: UUID().uuidString, remoteNodeID: gateway.nodeID, localIdentity: mac,
            send: { data in
                if data.first == 0x02 { try? await Task.sleep(nanoseconds: 300_000_000) }
                await wire.send(data)
            }, close: { _ in await wire.close() })
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        await manager.configureRelayResponder(connection)

        let (msg1, state) = try NoiseHandshake.initiatorBegin(localStatic: gateway.identity.keyAgreementPrivateKey, remoteStaticPublic: mac.keyAgreementPublicKey)
        let handshake = Task { await connection.receiveRelayedClusterMessage(Data([0x01]) + msg1) }
        try await Task.sleep(nanoseconds: 100_000_000)
        try await connection.send(.heartbeatAck(HeartbeatPayload(deviceID: UUID())))
        await handshake.value

        let sent = await waitForSent(wire, count: 3)
        XCTAssertEqual(sent.count, 3)
        guard sent.count == 3 else { return }
        XCTAssertEqual(sent[0].first, 0x02)
        let session = NoiseSession(keys: try NoiseHandshake.initiatorFinish(state: state, message2: Data(sent[0].dropFirst())))
        guard case .audioHello = try ClusterMessage.decodeWire(try session.decrypt(sent[1])) else { return XCTFail("audioHello must be first") }
        guard case .heartbeatAck = try ClusterMessage.decodeWire(try session.decrypt(sent[2])) else { return XCTFail("the waiting send must leave encrypted") }
    }

    /// A cancelled session does not stay alive through its responder hooks.
    func testClosedSessionIsReleased() async throws {
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        weak var weakConnection: RelayPeerConnection?
        do {
            let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
            weakConnection = connection
            await manager.configureRelayResponder(connection)
            _ = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
            await connection.cancel()
        }
        for _ in 0..<50 where weakConnection != nil {
            try await Task.sleep(nanoseconds: 10_000_000)
        }
        XCTAssertNil(weakConnection)
    }

    /// FIX (a): audio on the legacy unencrypted path is refused, never
    /// delivered (so it never reaches the receiver or Whisper), and the
    /// request gets audioError encryption_required. Other messages still pass.
    func testAudioOnUnencryptedPathIsRefused() async throws {
        let mac = WANNodeIdentity()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: "legacy-peer", wire: wire)
        let lines = LogLines()
        RelayPeerConnection.logSink = { lines.append($0) }

        let stream = await connection.incomingMessages
        let reader = Task { () -> [ClusterMessage] in
            var got: [ClusterMessage] = []
            for await message in stream {
                got.append(message)
                if got.count == 1 { break }
            }
            return got
        }
        let plaintextRequest = try JSONEncoder().encode(ClusterMessage.audioRequest(requestId: rid, model: model, language: "auto", pcm: pcm4))
        await connection.receiveRelayedClusterMessage(plaintextRequest)
        await connection.receiveRelayedClusterMessage(try JSONEncoder().encode(ClusterMessage.audioCancel(requestId: rid)))
        // A non-audio plaintext message is still delivered (legacy peers).
        await connection.receiveRelayedClusterMessage(try JSONEncoder().encode(ClusterMessage.socksClose(SocksClosePayload(streamID: UUID()))))
        let delivered = await reader.value
        XCTAssertEqual(delivered.count, 1)
        guard case .socksClose = delivered[0] else { return XCTFail("only the non-audio message is delivered, got \(kinds(delivered))") }

        let sent = await waitForSent(wire, count: 1)
        XCTAssertEqual(sent.count, 1, "one refusal, for the request only")
        guard case .audioError(let requestId, let code) = try ClusterMessage.decodeWire(sent[0]) else { return XCTFail("expected audioError") }
        XCTAssertEqual(requestId, rid); XCTAssertEqual(code, "encryption_required")

        // And the Mac never SENDS audio on the plaintext path.
        do {
            try await connection.send(.audioResult(requestId: rid, text: "x", language: "pt"))
            XCTFail("audio sent on a plaintext session")
        } catch {}
        XCTAssertTrue(lines.all.contains { $0.contains("refused audioRequest on unencrypted session") })
        XCTAssertFalse(lines.all.contains { $0.contains(pcm4) })
    }

    /// FIX (b): a decode failure logs length and error kind only, never any
    /// preview of the (decrypted) bytes, on both paths.
    func testDecodeFailureLogsNoPreview() async throws {
        let lines = LogLines()
        RelayPeerConnection.logSink = { lines.append($0) }
        let marker = "SECRET-PREVIEW-MARKER"
        let garbage = Data(#"{"notAMessage":{"text":"\#(marker) \#(pcm4)"}}"#.utf8)

        // Plaintext path.
        let plainWire = RelayWire()
        let plain = makeConnection(mac: WANNodeIdentity(), gatewayNodeID: "legacy-peer", wire: plainWire)
        await plain.receiveRelayedClusterMessage(garbage)

        // Encrypted path.
        let mac = WANNodeIdentity()
        let gateway = GatewayStandIn()
        let wire = RelayWire()
        let connection = makeConnection(mac: mac, gatewayNodeID: gateway.nodeID, wire: wire)
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.configureRelayResponder(connection)
        let session = try await gateway.handshake(with: connection, macIdentity: mac, wire: wire)
        await connection.receiveRelayedClusterMessage(try session.encrypt(garbage))

        let failures = lines.all.filter { $0.contains("failed to decode ClusterMessage") }
        XCTAssertEqual(failures.count, 2, "\(lines.all)")
        for line in lines.all {
            XCTAssertFalse(line.contains(marker), "preview in log: \(line)")
            XCTAssertFalse(line.contains("notAMessage"), "preview in log: \(line)")
            XCTAssertFalse(line.contains(pcm4), "preview in log: \(line)")
        }
        XCTAssertTrue(failures.allSatisfy { $0.contains("\(garbage.count) bytes") && $0.contains("DecodingError") })
    }
}
