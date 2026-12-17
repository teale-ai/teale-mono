import XCTest
import ClusterKit
import SharedTypes
@testable import WANKit

// Round 2 of the audio receiver: the Codex read r1 repros (da58681e), as
// tests. Each one fails at da58681e and passes after the fix. They use only
// APIs that exist at both heads.

/// A runner that returns only when released: it ignores cancellation, like a
/// Core ML call that finishes its current work first.
private actor SteppedRunner: AudioTranscriber {
    private var starts = 0
    private var waiting: [Int: CheckedContinuation<Void, Never>] = [:]
    func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
        starts += 1
        let n = starts
        await withCheckedContinuation { waiting[n] = $0 }
        return AudioTranscription(text: "fixture", language: "pt")
    }
    /// Runner calls in progress right now.
    var inProgress: Int { waiting.count }
    func release(_ n: Int) { waiting.removeValue(forKey: n)?.resume() }
}

final class AudioRound2Tests: XCTestCase {
    private let id = "6f9619ff-8b86-d011-b42d-00c04fc964ff"

    private func request(_ requestId: String) -> ClusterMessage {
        .audioRequest(requestId: requestId, model: AudioTranscribeV1.model, language: "auto",
                      pcm: Data(repeating: 0, count: 4).base64EncodedString())
    }

    private func waitUntilFree(_ receiver: AudioTranscribeReceiver, timeout: TimeInterval = 2) async -> String? {
        let deadline = Date().addingTimeInterval(timeout)
        var running = await receiver.runningRequestId
        while running != nil && Date() < deadline {
            try? await Task.sleep(nanoseconds: 5_000_000)
            running = await receiver.runningRequestId
        }
        return running
    }

    /// MAJOR 1 (read r1 testHelloBeforeListenerSubscription): the gateway's
    /// first request, sent right after audioHello and before any listener
    /// has subscribed, must still be delivered.
    func testFirstRequestAfterHelloBeforeListenerIsDelivered() async throws {
        let mac = WANNodeIdentity(), gateway = GatewayStandIn(), wire = RelayWire()
        let connection = RelayPeerConnection(sessionID: UUID().uuidString, remoteNodeID: gateway.nodeID,
                                             localIdentity: mac, send: { await wire.send($0) }, close: { _ in })
        let manager = WANManager()
        manager.trustedRelayStaticKeys = [gateway.staticKeyHex]
        await manager.setAudioReceiver(AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in }))
        // A pending initiation at accept, the listener not yet scheduled.
        let (first, state) = try NoiseHandshake.initiatorBegin(localStatic: gateway.identity.keyAgreementPrivateKey,
                                                               remoteStaticPublic: mac.keyAgreementPublicKey)
        await connection.receiveRelayedClusterMessage(Data([0x01]) + first)
        await manager.configureRelayResponder(connection)
        let frames = await wire.sent
        guard frames.count == 2 else { return XCTFail("expected handshake reply and hello, got \(frames.count) frames") }
        let session = NoiseSession(keys: try NoiseHandshake.initiatorFinish(state: state, message2: Data(frames[0].dropFirst())))
        guard case .audioHello = try ClusterMessage.decodeWire(try session.decrypt(frames[1])) else {
            return XCTFail("expected hello")
        }
        // First request: after the hello, before the listener subscribes.
        await connection.receiveRelayedClusterMessage(try session.encrypt(try JSONEncoder().encode(request(id))))
        let stream = await connection.incomingMessages
        let secondID = UUID().uuidString.lowercased()
        await connection.receiveRelayedClusterMessage(try session.encrypt(try JSONEncoder().encode(request(secondID))))
        await connection.finishLocally()
        var ids = [String]()
        for await message in stream {
            if case .audioRequest(let rid, _, _, _) = message { ids.append(rid) }
        }
        XCTAssertTrue(ids.contains(secondID), "control: a request after the subscription")
        XCTAssertEqual(ids.first, id, "the first request, sent after audioHello and before the listener, is delivered first")
    }

    /// MAJOR 2 (read r1 testRetryWhileFirstCallFinishes): after a timeout the
    /// runner stays owned until it has really returned (a retry meanwhile is
    /// busy, never a second overlapping run); the late completion of the
    /// timed-out attempt neither answers the old call again nor touches the
    /// retry; every attempt gets exactly one reply.
    func testTimedOutRunnerKeepsTheSlotAndRetryIsNotErased() async throws {
        let runner = SteppedRunner()
        let receiver = AudioTranscribeReceiver(transcriber: runner, log: { _ in }, jobTimeout: 0.5)
        let original = Replies(), retryWhileRunning = Replies(), otherWhileRunning = Replies(), retry = Replies()

        await receiver.handle(request(id), fromPeer: "gw") { await original.append($0) }
        let timedOut = await waitFor(original, count: 1, timeout: 3)
        guard case .audioError(_, "timeout")? = timedOut.first else { return XCTFail("expected timeout") }

        // The first runner has not returned: same UUID and a new UUID are busy.
        await receiver.handle(request(id), fromPeer: "gw") { await retryWhileRunning.append($0) }
        await receiver.handle(request(UUID().uuidString.lowercased()), fromPeer: "gw") { await otherWhileRunning.append($0) }
        let busy1 = await waitFor(retryWhileRunning, count: 1, timeout: 1)
        let busy2 = await waitFor(otherWhileRunning, count: 1, timeout: 1)
        guard case .audioError(_, "busy")? = busy1.first, case .audioError(_, "busy")? = busy2.first else {
            return XCTFail("a request while the timed-out runner still runs must be busy")
        }
        let overlapping = await runner.inProgress
        XCTAssertEqual(overlapping, 1, "never two runner calls at once")

        // The first runner returns late: no second reply to the old call.
        await runner.release(1)
        let free = await waitUntilFree(receiver)
        XCTAssertNil(free, "the slot frees once the runner has returned")
        let oldAfter = await waitFor(original, count: 2, timeout: 0.2)
        XCTAssertEqual(oldAfter.count, 1, "the old call has only its timeout")

        // A retry with the same UUID now runs and gets exactly one result.
        await receiver.handle(request(id), fromPeer: "gw") { await retry.append($0) }
        let current = await receiver.runningRequestId
        XCTAssertEqual(current, id)
        for _ in 0..<200 {
            if await runner.inProgress > 0 { break }
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        await runner.release(2)
        let retried = await waitFor(retry, count: 2, timeout: 0.5)
        XCTAssertEqual(retried.count, 1, "exactly one reply for the retry")
        guard case .audioResult(let gotID, _, _)? = retried.first else { return XCTFail("retry lost its reply") }
        XCTAssertEqual(gotID, id)
        let oldFinal = await original.count
        let busyFinal = await retryWhileRunning.count
        XCTAssertEqual(oldFinal, 1)
        XCTAssertEqual(busyFinal, 1)
    }

    /// MINOR 3 (read r1 testCanonicalID): an upper-case request id is refused
    /// with audioError invalid_request_id, and nothing the Mac sends carries
    /// upper case.
    func testUpperCaseRequestIdIsRefusedInLowerCase() async throws {
        let receiver = AudioTranscribeReceiver(transcriber: StubTranscriber(), log: { _ in })
        let replies = Replies()
        await receiver.handle(request(id.uppercased()), fromPeer: "gw") { await replies.append($0) }
        let got = await waitFor(replies, count: 1)
        guard case .audioError(let returned, let code)? = got.first else { return XCTFail("expected audioError invalid_request_id") }
        XCTAssertEqual(code, "invalid_request_id")
        XCTAssertEqual(returned, id, "the reply's request id is lower-case")
        let running = await receiver.runningRequestId
        XCTAssertNil(running, "nothing ran")
    }

    /// MINOR 4 (read r1 test.log): the audio tests print no PCM, base64,
    /// transcript or whole message; they print counts, language and timing.
    func testAudioTestsPrintNoPayloads() throws {
        let here = URL(fileURLWithPath: #filePath)
        let testsRoot = here.deletingLastPathComponent().deletingLastPathComponent()
        let files = [
            testsRoot.appendingPathComponent("WANKitTests/AudioTranscribeTests.swift"),
            testsRoot.appendingPathComponent("WhisperRunnerTests/WhisperRunnerTests.swift"),
        ]
        let forbidden = ["String(decoding", "text=\\(", "\\(hello)", "reply JSON", "\\(text)", "\\(got)", "\\(message)", "\\(delivered)"]
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            for (n, line) in source.components(separatedBy: "\n").enumerated()
            where line.contains("print(") || line.contains("XCTFail(") || line.contains("XCTAssertEqual(") {
                for pattern in forbidden where line.contains(pattern) {
                    XCTFail("\(file.lastPathComponent):\(n + 1) prints a payload (\(pattern))")
                }
            }
        }
    }
}
