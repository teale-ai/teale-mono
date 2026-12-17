import XCTest
import CryptoKit
import ClusterKit
import SharedTypes
@testable import WANKit
@testable import WhisperRunner

// MARK: - End-to-end (real model, relay session with Noise)

private actor Wire {
    private(set) var sent: [Data] = []
    func send(_ d: Data) { sent.append(d) }
    var count: Int { sent.count }
}

private func waitForSent(_ wire: Wire, count: Int, timeout: TimeInterval) async -> [Data] {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await wire.count >= count { break }
        try? await Task.sleep(nanoseconds: 20_000_000)
    }
    return await wire.sent
}

private actor Collected {
    private(set) var messages: [ClusterMessage] = []
    func append(_ m: ClusterMessage) { messages.append(m) }
    var count: Int { messages.count }
}

private func waitFor(_ c: Collected, count: Int, timeout: TimeInterval) async -> [ClusterMessage] {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await c.count >= count { break }
        try? await Task.sleep(nanoseconds: 20_000_000)
    }
    return await c.messages
}

/// Message kinds only (never payloads) for assertion messages.
private func kinds(_ messages: [ClusterMessage]) -> String {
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

private func ms(_ since: Date) -> Int { Int(Date().timeIntervalSince(since) * 1000) }

private func keyHex(_ key: Curve25519.KeyAgreement.PublicKey) -> String {
    key.rawRepresentation.map { String(format: "%02x", $0) }.joined()
}

/// Runs only with a real model and clip on this Mac:
///   TEALE_AUDIO_E2E_PCM=<raw 16 kHz mono s16le file>
///   TEALE_WHISPER_MODEL_FOLDER=<openai_whisper-large-v3-v20240930_turbo folder>
///   TEALE_WHISPER_DOWNLOAD_BASE=<tokenizer download base>   (optional)
final class WhisperEndToEndTests: XCTestCase {
    private static var shared: WhisperKitTranscriber?

    private func runner() async throws -> WhisperKitTranscriber {
        let env = ProcessInfo.processInfo.environment
        guard env["TEALE_AUDIO_E2E_PCM"] != nil, env["TEALE_WHISPER_MODEL_FOLDER"] != nil else {
            throw XCTSkip("set TEALE_AUDIO_E2E_PCM and TEALE_WHISPER_MODEL_FOLDER to run the end-to-end test")
        }
        if let r = Self.shared { return r }
        var e = env
        e["TEALE_AUDIO_TRANSCRIBE"] = "1"
        let config = try XCTUnwrap(WhisperKitTranscriber.Configuration.fromEnvironment(e))
        let r = WhisperKitTranscriber(configuration: config)
        let t0 = Date()
        try await r.load()
        print("E2E model load: \(ms(t0)) ms (variant \(config.variant), compute \(config.useNeuralEngine ? "ane" : "gpu"))")
        let ready = await r.isReady
        XCTAssertTrue(ready)
        Self.shared = r
        return r
    }

    private func clip() throws -> Data {
        try Data(contentsOf: URL(fileURLWithPath: ProcessInfo.processInfo.environment["TEALE_AUDIO_E2E_PCM"]!))
    }

    /// The whole Mac path on one relay session: a local Noise_IK initiator
    /// with throwaway keys stands in for the gateway; the Mac authenticates
    /// it, replies, sends audioHello; the gateway sends the Portuguese clip as
    /// an encrypted audioRequest; WANManager routes it to the receiver and
    /// the WhisperKit runner; the audioResult comes back encrypted.
    func testPortugueseClipEndToEndOverEncryptedRelaySession() async throws {
        let r = try await runner()
        let pcm = try clip()

        let mac = WANNodeIdentity()
        let gateway = WANNodeIdentity()
        let wire = Wire()
        let connection = RelayPeerConnection(
            sessionID: UUID().uuidString, remoteNodeID: gateway.nodeID, localIdentity: mac,
            send: { await wire.send($0) }, close: { _ in })
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [keyHex(gateway.keyAgreementPublicKey)]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: r))
        await manager.configureRelayResponder(connection)

        // Gateway: msg1 -> Mac: msg2 (after authenticating the gateway key).
        let (msg1, state) = try NoiseHandshake.initiatorBegin(localStatic: gateway.keyAgreementPrivateKey, remoteStaticPublic: mac.keyAgreementPublicKey)
        await connection.receiveRelayedClusterMessage(Data([0x01]) + msg1)
        var sent = await waitForSent(wire, count: 2, timeout: 5)
        XCTAssertEqual(sent.first?.first, 0x02)
        let session = NoiseSession(keys: try NoiseHandshake.initiatorFinish(state: state, message2: Data(sent[0].dropFirst())))
        let hello = String(decoding: try session.decrypt(sent[1]), as: UTF8.self)
        print("E2E first encrypted message from the Mac: audioHello")
        guard case .audioHello = try ClusterMessage.decodeWire(Data(hello.utf8)) else { return XCTFail("expected audioHello first") }

        // Gateway -> Mac: encrypted audioRequest (lower-case UUID).
        let requestId = UUID().uuidString.lowercased()
        let requestJSON = try JSONEncoder().encode(ClusterMessage.audioRequest(
            requestId: requestId, model: "whisper-large-v3-turbo", language: "auto", pcm: pcm.base64EncodedString()))
        let stream = await connection.incomingMessages
        let pump = Task {
            // What WANManager.handleMessage does for an audio message.
            for await message in stream {
                await manager.handleAudioMessage(message, on: .relayed(connection), fromPeer: gateway.nodeID)
            }
        }
        defer { pump.cancel() }
        let encryptedRequest = try session.encrypt(requestJSON)
        let t0 = Date()
        await connection.receiveRelayedClusterMessage(encryptedRequest)
        sent = await waitForSent(wire, count: 3, timeout: 120)
        let elapsed = ms(t0)
        XCTAssertEqual(sent.count, 3)
        guard sent.count == 3 else { return }
        let resultJSON = try session.decrypt(sent[2])
        guard case .audioResult(let rid, let text, let language) = try ClusterMessage.decodeWire(resultJSON) else {
            return XCTFail("expected audioResult")
        }
        XCTAssertEqual(rid, requestId)
        XCTAssertEqual(language, "pt")
        let folded = text.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: nil)
        for word in ["bom dia", "gostaria", "horario", "funcionamento", "loja", "amanha", "obrigado"] {
            XCTAssertTrue(folded.contains(word), "missing \(word)")
        }
        let seconds = Double(pcm.count) / 32_000
        print("E2E request pcm_bytes=\(pcm.count) audio_s=\(String(format: "%.2f", seconds)) request_json_bytes=\(requestJSON.count) encrypted_bytes=\(encryptedRequest.count)")
        print("E2E audioResult in \(elapsed) ms (realtime factor \(String(format: "%.3f", Double(elapsed) / 1000 / seconds)))")
        print("E2E audioResult language=\(language) words=\(text.split(separator: " ").count) requestId_lowercase=\(rid == rid.lowercased())")

        // Same clip with language given explicitly.
        let replies = Collected()
        let t1 = Date()
        await manager.handleAudioMessage(.audioRequest(
            requestId: UUID().uuidString.lowercased(), model: "whisper-large-v3-turbo", language: "pt", pcm: pcm.base64EncodedString()),
            fromPeer: gateway.nodeID) { await replies.append($0) }
        let got = await waitFor(replies, count: 1, timeout: 120)
        guard case .audioResult(_, _, let lang2)? = got.first else { return XCTFail("expected audioResult, got \(kinds(got))") }
        XCTAssertEqual(lang2, "pt")
        print("E2E language=pt given: audioResult in \(ms(t1)) ms")
    }

    /// A full-size segment (960,000 bytes, 30.0 s) when
    /// TEALE_AUDIO_E2E_PCM_LONG names one.
    func testFullSizeSegment() async throws {
        guard let path = ProcessInfo.processInfo.environment["TEALE_AUDIO_E2E_PCM_LONG"] else {
            throw XCTSkip("set TEALE_AUDIO_E2E_PCM_LONG to run the full-size segment")
        }
        let r = try await runner()
        let pcm = try Data(contentsOf: URL(fileURLWithPath: path))
        XCTAssertEqual(pcm.count, AudioTranscribeV1.maxPCMBytes)
        let receiver = AudioTranscribeReceiver(transcriber: r)
        let replies = Collected()
        let requestId = UUID().uuidString.lowercased()
        let t0 = Date()
        await receiver.handle(.audioRequest(requestId: requestId, model: "whisper-large-v3-turbo", language: "auto", pcm: pcm.base64EncodedString()),
                              fromPeer: "gateway-test") { await replies.append($0) }
        let got = await waitFor(replies, count: 1, timeout: 180)
        let elapsed = ms(t0)
        guard case .audioResult(let rid, let text, let language)? = got.first else { return XCTFail("expected audioResult, got \(kinds(got))") }
        XCTAssertEqual(rid, requestId)
        XCTAssertEqual(language, "pt")
        let folded = text.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: nil)
        for word in ["boa tarde", "pedido", "caixas", "canetas", "entrega", "estoque", "pagamento"] {
            XCTAssertTrue(folded.contains(word), "missing \(word)")
        }
        print("E2E full-size pcm_bytes=\(pcm.count) audio_s=30.00: audioResult in \(elapsed) ms (realtime factor \(String(format: "%.3f", Double(elapsed) / 30_000)))")
        print("E2E full-size language=\(language) words=\(text.split(separator: " ").count)")
    }

    /// audioCancel on a running real-model job: audioError cancelled at once,
    /// a second request meanwhile gets busy, no audioResult, the slot frees.
    func testCancelRealJob() async throws {
        let r = try await runner()
        let pcm = try clip()
        let receiver = AudioTranscribeReceiver(transcriber: r)
        let replies = Collected()
        let requestId = UUID().uuidString.lowercased()
        await receiver.handle(.audioRequest(requestId: requestId, model: "whisper-large-v3-turbo", language: "auto", pcm: pcm.base64EncodedString()),
                              fromPeer: "gateway-test") { await replies.append($0) }
        await receiver.handle(.audioRequest(requestId: UUID().uuidString.lowercased(), model: "whisper-large-v3-turbo", language: "auto", pcm: pcm.base64EncodedString()),
                              fromPeer: "gateway-test") { await replies.append($0) }
        let t0 = Date()
        await receiver.handle(.audioCancel(requestId: requestId), fromPeer: "gateway-test") { await replies.append($0) }
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(t0) < 30 {
            try? await Task.sleep(nanoseconds: 20_000_000)
            running = await receiver.runningRequestId
        }
        let freed = ms(t0)
        let got = await waitFor(replies, count: 3, timeout: 1)
        XCTAssertNil(running)
        XCTAssertEqual(got.count, 2, "busy + cancelled, and no audioResult: \(kinds(got))")
        guard got.count == 2, case .audioError(_, let busy) = got[0], case .audioError(let cid, let cancelled) = got[1] else {
            return XCTFail("expected busy then cancelled, got \(kinds(got))")
        }
        XCTAssertEqual(busy, "busy")
        XCTAssertEqual(cid, requestId)
        XCTAssertEqual(cancelled, "cancelled")
        print("E2E cancel: busy for the second request; audioError cancelled; job stopped and slot free \(freed) ms after audioCancel")
    }

    /// The peer disconnects mid-job: the job stops, nothing is sent.
    func testDisconnectRealJob() async throws {
        let r = try await runner()
        let pcm = try clip()
        let receiver = AudioTranscribeReceiver(transcriber: r)
        let replies = Collected()
        await receiver.handle(.audioRequest(requestId: UUID().uuidString.lowercased(), model: "whisper-large-v3-turbo", language: "auto", pcm: pcm.base64EncodedString()),
                              fromPeer: "gateway-test") { await replies.append($0) }
        let t0 = Date()
        await receiver.peerDisconnected("gateway-test")
        var running = await receiver.runningRequestId
        while running != nil && Date().timeIntervalSince(t0) < 30 {
            try? await Task.sleep(nanoseconds: 20_000_000)
            running = await receiver.runningRequestId
        }
        XCTAssertNil(running)
        let got = await waitFor(replies, count: 1, timeout: 1)
        XCTAssertTrue(got.isEmpty, "nothing sent after a disconnect: \(kinds(got))")
        print("E2E disconnect: job stopped \(ms(t0)) ms after the peer left; nothing sent")
    }
}

final class WhisperRunnerTests: XCTestCase {

    // MARK: - PCM conversion

    func testFloatSamplesFromPCM16LE() {
        // 0, 16384 (0.5), -32768 (-1.0), 32767, little-endian.
        let pcm = Data([0x00, 0x00, 0x00, 0x40, 0x00, 0x80, 0xFF, 0x7F])
        let samples = WhisperKitTranscriber.floatSamples(fromPCM16LE: pcm)
        XCTAssertEqual(samples.count, 4)
        XCTAssertEqual(samples[0], 0)
        XCTAssertEqual(samples[1], 0.5)
        XCTAssertEqual(samples[2], -1.0)
        XCTAssertEqual(samples[3], 32767.0 / 32768.0)
    }

    // MARK: - Configuration

    func testConfigurationIsOffUnlessSwitchedOn() {
        let defaults = UserDefaults(suiteName: "WhisperRunnerTests-\(UUID().uuidString)")!
        XCTAssertNil(WhisperKitTranscriber.Configuration.fromEnvironment([:], defaults: defaults))
        XCTAssertNil(WhisperKitTranscriber.Configuration.fromEnvironment(["TEALE_AUDIO_TRANSCRIBE": "0"], defaults: defaults))
        defaults.set(true, forKey: WhisperKitTranscriber.Configuration.enableDefaultsKey)
        XCTAssertNotNil(WhisperKitTranscriber.Configuration.fromEnvironment([:], defaults: defaults))
    }

    func testConfigurationReadsEnvironment() throws {
        let defaults = UserDefaults(suiteName: "WhisperRunnerTests-\(UUID().uuidString)")!
        let config = try XCTUnwrap(WhisperKitTranscriber.Configuration.fromEnvironment([
            "TEALE_AUDIO_TRANSCRIBE": "1",
            "TEALE_WHISPER_MODEL_FOLDER": "/tmp/models/turbo",
            "TEALE_WHISPER_DOWNLOAD_BASE": "/tmp/base",
            "TEALE_WHISPER_COMPUTE": "ane",
        ], defaults: defaults))
        XCTAssertEqual(config.modelFolder?.path, "/tmp/models/turbo")
        XCTAssertEqual(config.downloadBase.path, "/tmp/base")
        XCTAssertEqual(config.variant, "openai_whisper-large-v3-v20240930_turbo")
        XCTAssertTrue(config.useNeuralEngine)
    }

    func testUnloadedRunnerRefusesWithModelUnavailable() async {
        let runner = WhisperKitTranscriber(configuration: .init(modelFolder: URL(fileURLWithPath: "/nonexistent")))
        do {
            _ = try await runner.transcribe(pcm16le: Data(count: 32_000), language: nil)
            XCTFail("expected modelUnavailable")
        } catch {
            XCTAssertEqual(error as? AudioTranscriberError, .modelUnavailable)
        }
    }
}
