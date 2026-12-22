import ClusterKit
import Foundation
import SharedTypes
import WANKit
import XCTest
@testable import AppCore

/// Manual time for the restart policy and a record of the runner's launches,
/// offers, withdrawals, log lines and replies. No timer fires until a test
/// advances the clock.
private final class Supervision: @unchecked Sendable {
    private let lock = NSLock()
    private var time: TimeInterval = 0
    private var timers: [(due: TimeInterval, delay: TimeInterval, work: @Sendable () -> Void)] = []
    private var counts: [String: Int] = [:]
    private var waiters: [(event: String, count: Int, done: XCTestExpectation)] = []
    private var pids: [pid_t] = []
    private var fat: Set<pid_t> = []
    private var logged: [String] = []
    private var answers: [ClusterMessage] = []
    private var overlap = false
    // Diagnostic only: an ordered trail of events, timers and threads.
    private let born = Date()
    private var trail: [String] = []

    func note(_ what: String) {
        let line = "\(Int(Date().timeIntervalSince(born) * 1000))ms \(diagThread()) \(what)"
        lock.withLock { trail.append(line) }
    }

    var notes: [String] { lock.withLock { trail } }

    var clock: QwenASRTranscriber.RestartClock {
        QwenASRTranscriber.RestartClock(now: { self.lock.withLock { self.time } }, after: { delay, work in
            self.lock.withLock { self.timers.append((self.time + delay, delay, work)) }
            self.note("timer \(delay)")
        })
    }
    /// Waits of the timers scheduled and not yet fired.
    var pending: [TimeInterval] { lock.withLock { timers.map(\.delay) } }
    var lines: [String] { lock.withLock { logged } }
    var replies: [ClusterMessage] { lock.withLock { answers } }
    /// A worker was launched while an earlier one was alive or unreaped.
    var overlapped: Bool { lock.withLock { overlap } }

    func advance(_ seconds: TimeInterval) {
        let due = lock.withLock { () -> [@Sendable () -> Void] in
            time += seconds
            let due = timers.filter { $0.due <= time }.map(\.work)
            timers.removeAll { $0.due <= time }
            return due
        }
        note("advance \(seconds) fires \(due.count)")
        due.forEach { $0() }
    }

    func count(_ event: String) -> Int { lock.withLock { counts[event, default: 0] } }

    func record(_ event: String) {
        let reached = lock.withLock { () -> [XCTestExpectation] in
            counts[event, default: 0] += 1
            let total = counts[event, default: 0]
            defer { waiters.removeAll { $0.event == event && $0.count <= total } }
            return waiters.filter { $0.event == event && $0.count <= total }.map(\.done)
        }
        note(event)
        reached.forEach { $0.fulfill() }
    }

    /// Fulfills `done` once `event` has happened `count` times in all.
    func notify(_ done: XCTestExpectation, when event: String, reaches count: Int) {
        let already = lock.withLock { () -> Bool in
            if counts[event, default: 0] >= count { return true }
            waiters.append((event, count, done))
            return false
        }
        if already { done.fulfill() }
    }

    /// Called from `configure`, before the new worker runs.
    func launched() -> Int {
        lock.withLock { if pids.contains(where: { kill($0, 0) == 0 }) { overlap = true } }
        record("launch")
        return count("launch")
    }

    func started(_ pid: pid_t?) {
        lock.withLock { if let pid { pids.append(pid) } }
        record("start")
    }

    func fatten(_ pid: pid_t) { _ = lock.withLock { fat.insert(pid) } }
    func footprint(_ pid: pid_t) -> Int64 { lock.withLock { fat.contains(pid) ? .max : 4096 } }

    func log(_ line: String) {
        lock.withLock { logged.append(line) }
        record(line.contains("code=stopped") ? "job stopped" : "log")
    }

    func replied(_ message: ClusterMessage) {
        lock.withLock { answers.append(message) }
        record("reply")
    }
}

final class QwenProcessTests: XCTestCase {
    private static let ready = #"printf 'QWEN-ZH-2\n'; "#
    private static let request = "/bin/dd bs=1 count=6 of=/dev/null 2>/dev/null; "
    /// Answers up to eight 2-byte requests with "abc" on one process.
    private static let answering = #"for i in 1 2 3 4 5 6 7 8; do /bin/dd bs=1 count=6 of=/dev/null 2>/dev/null; printf '\000\000\000\000\003abc'; done; exec /bin/sleep 60"#
    private static let serving = ready + answering
    /// For workers a test kills: no child process, like the sandboxed worker.
    /// A live `dd` child would keep Linux Foundation from reaping the shell.
    private static let idle = ready + "exec /bin/sleep 60"
    private let ids = (1...4).map { "00000000-0000-4000-8000-00000000000\($0)" }

    private func runner(_ script: String, defaults: UserDefaults = .standard, timeout: DispatchTimeInterval = .seconds(3),
                        stopped: @escaping @Sendable () -> Void) -> QwenASRTranscriber {
        QwenASRTranscriber(defaults: defaults, loadTimeout: timeout, jobTimeout: timeout, clock: Supervision().clock, configure: { process in
            process.executableURL = URL(fileURLWithPath: "/bin/sh")
            process.arguments = ["-c", script]
            process.environment = [:]
        }, didStop: stopped)
    }

    /// Launch n runs `scripts[n - 1]` (the last one from then on).
    private func supervised(_ scripts: [String], _ supervision: Supervision, defaults: UserDefaults = .standard,
                            jobTimeout: DispatchTimeInterval = .seconds(3)) -> QwenASRTranscriber {
        QwenASRTranscriber(defaults: defaults, loadTimeout: .seconds(3), jobTimeout: jobTimeout, clock: supervision.clock,
                           footprint: { supervision.footprint($0) }, log: { supervision.log($0) }, configure: { process in
            let launch = supervision.launched()
            process.executableURL = URL(fileURLWithPath: "/bin/sh")
            process.arguments = ["-c", scripts[min(launch, scripts.count) - 1]]
            process.environment = [:]
        }, didStart: { supervision.started($0.workerPID) }, didStop: { supervision.record("stop") })
    }

    private func reach(_ supervision: Supervision, _ event: String, _ count: Int) async {
        let done = expectation(description: "\(event) #\(count)")
        supervision.notify(done, when: event, reaches: count)
        await fulfillment(of: [done], timeout: 5)
    }

    private func freshDirectory() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.resolvingSymlinksInPath().appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        XCTAssertEqual(mkfifo(dir.appendingPathComponent("started").path, 0o600), 0)
        return dir
    }

    /// Reads one request, opens `started` while it generates, and answers
    /// with the printf bytes `answer` once `go` exists; then serves on.
    private static func generating(in dir: URL, answer: String) -> String {
        ready + request + #"echo > '\#(dir.path)/started'; while [ ! -e '\#(dir.path)/go' ]; do /bin/sleep 0.01; done; printf '\#(answer)'; "# + answering
    }

    /// Returns once the worker double has opened and closed `started`.
    private func waitForStarted(in dir: URL) async {
        let done = expectation(description: "worker signaled started")
        let fifo = dir.appendingPathComponent("started").path
        DispatchQueue.global().async {
            _ = FileHandle(forReadingAtPath: fifo)?.readDataToEndOfFile()
            done.fulfill()
        }
        await fulfillment(of: [done], timeout: 5)
    }

    private func summary(_ message: ClusterMessage) -> String {
        switch message {
        case .audioError(let id, let code): return "error \(id) \(code)"
        case .audioResult(let id, let text, let language): return "result \(id) \(text) \(language)"
        default: return "other"
        }
    }

    private func qwenReceiver(_ engine: QwenASRTranscriber, _ supervision: Supervision) -> AudioTranscribeReceiver {
        AudioTranscribeReceiver(transcriber: engine, log: { supervision.log($0) }, jobTimeout: 28, profile: .qwenMandarin,
                                isReady: { engine.isReady })
    }

    private func request(_ id: String, _ receiver: AudioTranscribeReceiver, _ supervision: Supervision) async {
        await receiver.handle(.audioRequest(requestId: id, model: "qwen3-asr-1.7b-8bit", language: "zh", pcm: "AAA="),
                              fromPeer: "gw") { supervision.replied($0) }
    }

    /// Withdrawn at once, one restart at exactly `wait`, offered again only
    /// after the new worker's warm-up, never two workers alive.
    private func assertRestart(_ supervision: Supervision, _ engine: QwenASRTranscriber, failure: Int, wait: TimeInterval) async {
        await reach(supervision, "stop", failure)
        XCTAssertFalse(engine.isReady)
        XCTAssertEqual(supervision.pending, [wait])
        XCTAssertEqual(supervision.count("launch"), failure)
        supervision.advance(wait - 0.5)
        XCTAssertEqual(supervision.pending, [wait], "restarted before the wait")
        XCTAssertFalse(engine.isReady)
        supervision.advance(0.5)
        XCTAssertEqual(supervision.pending, [])
        await reach(supervision, "start", failure + 1)
        if supervision.count("start") < failure + 1 {
            await diagnose(supervision, engine, "restart\(failure)", old: engine.workerPID)
        }
        XCTAssertEqual(supervision.count("launch"), failure + 1)
        XCTAssertEqual(supervision.count("stop"), failure)
        XCTAssertTrue(engine.isReady)
        XCTAssertFalse(supervision.overlapped)
    }

    private func assertServedByNewWorker(_ engine: QwenASRTranscriber, replacing old: pid_t) async throws {
        let result = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
        XCTAssertEqual(result.text, "abc")
        XCTAssertNotEqual(engine.workerPID, old)
        // The killed worker was reaped: not even a zombie is left.
        let gone = kill(old, 0) == -1 && errno == ESRCH
        XCTAssertTrue(gone, "the killed worker was not reaped")
    }

    func testPrivateRuntimeRequiresArm64MacOS27() async {
        // 17 to 25: the compatibility numbers assumed for macOS 27 to 35.
        for (major, supported) in [(15, false), (16, false), (17, true), (25, true), (26, false), (27, true), (28, true)] {
            XCTAssertEqual(QwenASRTranscriber.supportsRuntime(arm64: true, osMajor: major), supported, "macOS major \(major)")
        }
        XCTAssertFalse(QwenASRTranscriber.supportsRuntime(arm64: false, osMajor: 27))
        XCTAssertFalse(QwenASRTranscriber.supportsRuntime(arm64: false, osMajor: 17))
        XCTAssertEqual(QwenASRTranscriber.gateLine(osMajor: 17, supported: true), "Audio: Qwen gate told macOS major 17, accepted")
        XCTAssertEqual(QwenASRTranscriber.gateLine(osMajor: 16, supported: false), "Audio: Qwen gate told macOS major 16, refused")
    }

    func testBundledWorkerUsesOnlyPlainPrefixAndFixedEnvironment() async throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.resolvingSymlinksInPath().appendingPathComponent(UUID().uuidString)
        defer { try? fm.removeItem(at: root) }
        let resources = root.appendingPathComponent("Teale test.app/Contents/Resources")
        let prefix = resources.appendingPathComponent("QwenRuntime")
        let snapshot = resources.appendingPathComponent("QwenASR/a8379a2e2f9e313c9292cdf1af4055ab56d50d55")
        for dir in [snapshot, prefix.appendingPathComponent("lib/python3.12/lib-dynload"),
                    prefix.appendingPathComponent("lib/python3.12/site-packages")] {
            try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        let python = prefix.appendingPathComponent("bin/python3.12")
        let worker = resources.appendingPathComponent("qwen_asr_worker.py")
        // The vendor interpreter links libpython statically: the prefix has none.
        let files = [python, worker, prefix.appendingPathComponent("lib/python3.12/os.py"),
                     prefix.appendingPathComponent("lib/python3.12/encodings/__init__.py")]
        for file in files {
            try fm.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data().write(to: file)
        }
        try fm.setAttributes([.posixPermissions: 0o555], ofItemAtPath: python.path)
        let child = Process()
        child.environment = ["PYTHONPATH": "/outside", "DYLD_LIBRARY_PATH": "/outside", "PATH": "/outside"]
        try QwenASRTranscriber.configureWorker(child, resources: resources)
        XCTAssertEqual(child.executableURL?.path, "/usr/bin/sandbox-exec")
        XCTAssertEqual(Array(child.arguments?.prefix(3) ?? []), ["-D", "QWEN_PREFIX=" + prefix.path, "-p"])
        XCTAssertTrue(child.arguments?[3].contains("(deny file-map-executable)") == true)
        XCTAssertEqual(Array(child.arguments?.suffix(6) ?? []), [python.path, "-I", "-B", "-S", worker.path, snapshot.path])
        XCTAssertEqual(child.environment?["HOME"], "/var/empty")
        XCTAssertEqual(child.environment?["HF_HUB_OFFLINE"], "1")
        for key in ["PYTHONPATH", "DYLD_LIBRARY_PATH", "PATH"] { XCTAssertNil(child.environment?[key]) }
        let external = root.appendingPathComponent("external")
        try fm.moveItem(at: python, to: external)
        XCTAssertThrowsError(try QwenASRTranscriber.configureWorker(Process(), resources: resources))
        try fm.createSymbolicLink(at: python, withDestinationURL: external)
        XCTAssertThrowsError(try QwenASRTranscriber.configureWorker(Process(), resources: resources))
        try fm.removeItem(at: python)
        try fm.moveItem(at: external, to: python)
        try fm.moveItem(at: prefix, to: external)
        try fm.createSymbolicLink(at: prefix, withDestinationURL: external)
        XCTAssertThrowsError(try QwenASRTranscriber.configureWorker(Process(), resources: resources))
    }

    func testMalformedReadinessNeverEnablesRunner() async {
        let withdrawn = expectation(description: "withdrawn")
        let engine = runner("printf 'bad'; exit 1") { withdrawn.fulfill() }
        do {
            try await engine.load()
            XCTFail("accepted malformed readiness")
        } catch {}
        XCTAssertFalse(engine.isReady)
        await fulfillment(of: [withdrawn], timeout: 2)
    }

    func testSlowBundleValidationConsumesStartupBudget() async {
        let withdrawn = expectation(description: "slow validation")
        let engine = QwenASRTranscriber(loadTimeout: .milliseconds(30), configure: { process in
            Thread.sleep(forTimeInterval: 0.1)
            process.executableURL = URL(fileURLWithPath: "/bin/sh")
            process.arguments = ["-c", "printf 'QWEN-ZH-2\\n'; exec /bin/sleep 60"]
        }, didStop: { withdrawn.fulfill() })
        do {
            try await engine.load()
            XCTFail("started worker after validation exceeded startup budget")
        } catch {}
        XCTAssertFalse(engine.isReady)
        await fulfillment(of: [withdrawn], timeout: 2)
    }

    func testSilentChildTimesOutAtStartup() async {
        let withdrawn = expectation(description: "withdrawn")
        let engine = runner("exec /bin/sleep 60", timeout: .milliseconds(200)) { withdrawn.fulfill() }
        do {
            try await engine.load()
            XCTFail("accepted silent worker")
        } catch {}
        XCTAssertFalse(engine.isReady)
        await fulfillment(of: [withdrawn], timeout: 2)
    }

    func testUnfitHostRefusesBeforeLaunchingWorker() async throws {
        #if os(macOS) && arch(arm64)
        try XCTSkipIf(QwenASRTranscriber.supportsRuntime(arm64: true, osMajor: ProcessInfo.processInfo.operatingSystemVersion.majorVersion),
                      "this Mac can run the private runtime")
        #endif
        let withdrawn = expectation(description: "withdrawn")
        let engine = QwenASRTranscriber(clock: Supervision().clock) { withdrawn.fulfill() }
        do {
            try await engine.load()
            XCTFail("started the worker on an unfit host")
        } catch {}
        XCTAssertNil(engine.workerPID, "a worker process was launched")
        XCTAssertFalse(engine.isReady)
        await fulfillment(of: [withdrawn], timeout: 2)
    }

    func testCancelMidGenerationThenSecondRequestSucceedsOnSameWorker() async throws {
        let dir = try freshDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let supervision = Supervision()
        let engine = supervised([Self.generating(in: dir, answer: #"\000\000\000\000\003xyz"#)], supervision)
        defer { engine.stop() }
        try await engine.load()
        let worker = try XCTUnwrap(engine.workerPID)
        let job = Task { try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh") }
        await waitForStarted(in: dir)
        job.cancel()
        // The worker is kept, and nothing else runs until its answer is in.
        XCTAssertTrue(engine.isReady)
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("accepted a job while the cancelled one finished")
        } catch {}
        XCTAssertTrue(FileManager.default.createFile(atPath: dir.appendingPathComponent("go").path, contents: nil))
        do {
            _ = try await job.value
            XCTFail("received a cancelled transcription")
        } catch is CancellationError {}
        let next = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
        XCTAssertEqual(next.text, "abc")
        XCTAssertEqual(engine.workerPID, worker)
        XCTAssertTrue(engine.isReady)
        XCTAssertEqual(supervision.count("launch"), 1)
        XCTAssertEqual(supervision.count("stop"), 0)
    }

    func testCancelBeforeSendingNeverReachesTheWorker() async throws {
        let supervision = Supervision()
        // Answers the n-th request it reads with "r<n>".
        let engine = supervised([Self.ready + #"for i in 1 2; do /bin/dd bs=1 count=6 of=/dev/null 2>/dev/null; printf "\000\000\000\000\002r$i"; done; exec /bin/sleep 60"#], supervision)
        defer { engine.stop() }
        try await engine.load()
        let job = Task { () async throws -> AudioTranscription in
            withUnsafeCurrentTask { $0?.cancel() }
            return try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
        }
        do {
            _ = try await job.value
            XCTFail("received a cancelled transcription")
        } catch is CancellationError {}
        let next = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
        XCTAssertEqual(next.text, "r1")
        XCTAssertEqual(supervision.count("stop"), 0)
    }

    func testDiscardedAnswerReachesNobody() async throws {
        let dir = try freshDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let supervision = Supervision()
        let engine = supervised([Self.generating(in: dir, answer: #"\000\000\000\000\006DROPME"#)], supervision)
        defer { engine.stop() }
        try await engine.load()
        let worker = try XCTUnwrap(engine.workerPID)
        let receiver = qwenReceiver(engine, supervision)
        await request(ids[0], receiver, supervision)
        await waitForStarted(in: dir)
        await receiver.handle(.audioCancel(requestId: ids[0]), fromPeer: "gw") { supervision.replied($0) }
        // Busy by today's rule while the discarded generation finishes.
        await request(ids[1], receiver, supervision)
        XCTAssertTrue(engine.isReady)
        XCTAssertTrue(FileManager.default.createFile(atPath: dir.appendingPathComponent("go").path, contents: nil))
        await reach(supervision, "job stopped", 1)
        await request(ids[2], receiver, supervision)
        await reach(supervision, "reply", 3)
        XCTAssertEqual(supervision.replies.map(summary), ["error \(ids[0]) cancelled", "error \(ids[1]) busy", "result \(ids[2]) abc zh"])
        XCTAssertFalse(supervision.lines.contains { $0.contains("DROPME") })
        XCTAssertFalse(String(describing: supervision.replies).contains("DROPME"))
        XCTAssertEqual(engine.workerPID, worker)
        XCTAssertEqual(supervision.count("stop"), 0)
    }

    func testFailedRequestsReplyInternalAndTheSameWorkerServesNext() async throws {
        let supervision = Supervision()
        // The worker's replies to a 512-token result and a two-segment result
        // (status failed), then text that is not UTF-8, then "abc".
        let failing = #"for i in 1 2; do /bin/dd bs=1 count=6 of=/dev/null 2>/dev/null; printf '\001\000\000\000\000'; done; "# +
            Self.request + #"printf '\000\000\000\000\002\377\376'; "#
        let engine = supervised([Self.ready + failing + Self.answering], supervision)
        defer { engine.stop() }
        try await engine.load()
        let worker = try XCTUnwrap(engine.workerPID)
        let receiver = qwenReceiver(engine, supervision)
        for (index, id) in ids.enumerated() {
            await request(id, receiver, supervision)
            await reach(supervision, "reply", index + 1)
        }
        XCTAssertEqual(supervision.replies.map(summary), ["error \(ids[0]) internal", "error \(ids[1]) internal",
                                                          "error \(ids[2]) internal", "result \(ids[3]) abc zh"])
        XCTAssertEqual(engine.workerPID, worker)
        XCTAssertEqual(supervision.count("launch"), 1)
        XCTAssertEqual(supervision.count("stop"), 0)
    }

    func testWorkerExitWithdrawsThenRestartsAfterTwoSecondsAndOffersAfterWarmUp() async throws {
        let supervision = Supervision()
        let engine = supervised([Self.idle, Self.serving], supervision)
        defer { engine.stop() }
        try await engine.load()
        let first = try XCTUnwrap(engine.workerPID)
        XCTAssertEqual(kill(first, SIGKILL), 0)
        await assertRestart(supervision, engine, failure: 1, wait: 2)
        try await assertServedByNewWorker(engine, replacing: first)
    }

    func testChannelFailureWithdrawsThenRestartsAfterTwoSecondsAndOffersAfterWarmUp() async throws {
        let supervision = Supervision()
        // The process stays alive but closes its end of the channel.
        let engine = supervised([Self.ready + "exec /bin/sleep 60 0<&- 1>&-", Self.serving], supervision)
        defer { engine.stop() }
        try await engine.load()
        let first = try XCTUnwrap(engine.workerPID)
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("read a reply from a closed channel")
        } catch {}
        await assertRestart(supervision, engine, failure: 1, wait: 2)
        try await assertServedByNewWorker(engine, replacing: first)
    }

    func testJobDeadlineWithdrawsThenRestartsAfterTwoSecondsAndOffersAfterWarmUp() async throws {
        let supervision = Supervision()
        let engine = supervised([Self.ready + Self.request + "exec /bin/sleep 60", Self.serving], supervision,
                                jobTimeout: .milliseconds(300))
        defer { engine.stop() }
        try await engine.load()
        let first = try XCTUnwrap(engine.workerPID)
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("accepted a reply after the job deadline")
        } catch {}
        await assertRestart(supervision, engine, failure: 1, wait: 2)
        try await assertServedByNewWorker(engine, replacing: first)
    }

    func testMemoryLimitWithdrawsThenRestartsAfterTwoSecondsAndOffersAfterWarmUp() async throws {
        let supervision = Supervision()
        let engine = supervised([Self.idle, Self.serving], supervision)
        defer { engine.stop() }
        try await engine.load()
        let first = try XCTUnwrap(engine.workerPID)
        supervision.fatten(first)
        await assertRestart(supervision, engine, failure: 1, wait: 2)
        try await assertServedByNewWorker(engine, replacing: first)
    }

    func testFailureAfterThirdRestartInTenMinutesStaysWithdrawnAndLogsOnce() async throws {
        let supervision = Supervision()
        // Restarted workers keep today's memory and job bounds.
        let engine = supervised([Self.idle, Self.idle, Self.ready + Self.request + "exec /bin/sleep 60", Self.idle],
                                supervision, jobTimeout: .milliseconds(500))
        defer { engine.stop() }
        try await engine.load()
        XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
        await assertRestart(supervision, engine, failure: 1, wait: 2)
        supervision.fatten(try XCTUnwrap(engine.workerPID))
        await assertRestart(supervision, engine, failure: 2, wait: 10)
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("accepted a reply after the job deadline")
        } catch {}
        await assertRestart(supervision, engine, failure: 3, wait: 30)
        XCTAssertEqual(supervision.lines, [])
        XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
        await reach(supervision, "stop", 4)
        await reach(supervision, "log", 1)
        XCTAssertEqual(supervision.pending, [])
        supervision.advance(3600)
        XCTAssertFalse(engine.isReady)
        XCTAssertEqual(supervision.count("launch"), 4)
        XCTAssertEqual(supervision.count("start"), 4)
        XCTAssertEqual(supervision.lines, [QwenASRTranscriber.withdrawnLine])
        XCTAssertFalse(QwenASRTranscriber.withdrawnLine.contains("/"))
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("served after the supplier was withdrawn")
        } catch {}
    }

    func testTenQuietMinutesClearTheRestartCount() async throws {
        let supervision = Supervision()
        let engine = supervised([Self.idle], supervision)
        defer { engine.stop() }
        try await engine.load()
        for (failure, wait) in zip(1..., QwenASRTranscriber.restartDelays) {
            XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
            await assertRestart(supervision, engine, failure: failure, wait: wait)
        }
        // The third failure was 30 s ago; ten minutes after it the count is clear.
        supervision.advance(QwenASRTranscriber.failureWindow - 30)
        XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
        await assertRestart(supervision, engine, failure: 4, wait: 2)
        XCTAssertEqual(supervision.lines, [])
    }

    func testOffSwitchDuringRestartWaitCancelsTheRestart() async throws {
        let suite = "QwenProcessTests-" + UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let supervision = Supervision()
        let engine = supervised([Self.idle], supervision, defaults: defaults)
        defer { engine.stop() }
        try await engine.load()
        XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
        await reach(supervision, "stop", 1)
        XCTAssertEqual(supervision.pending, [2])
        defaults.set(true, forKey: QwenASRTranscriber.disabledKey)
        engine.checkHealth()
        supervision.advance(2)
        let relaunched = expectation(description: "relaunched while switched off")
        relaunched.isInverted = true
        supervision.notify(relaunched, when: "launch", reaches: 2)
        await fulfillment(of: [relaunched], timeout: 0.5)
        XCTAssertFalse(engine.isReady)
        // Switching on again starts clean: at once, and with a cleared count.
        defaults.set(false, forKey: QwenASRTranscriber.disabledKey)
        engine.checkHealth()
        await reach(supervision, "start", 2)
        XCTAssertEqual(supervision.count("launch"), 2)
        XCTAssertTrue(engine.isReady)
        XCTAssertEqual(kill(try XCTUnwrap(engine.workerPID), SIGKILL), 0)
        await reach(supervision, "stop", 2)
        XCTAssertEqual(supervision.pending, [2])
    }

    func testNothingOfferedBetweenDeathAndWarmUp() async throws {
        let dir = try freshDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let supervision = Supervision()
        let warm = dir.appendingPathComponent("warm")
        let loading = "echo > '\(dir.path)/started'; while [ ! -e '\(warm.path)' ]; do /bin/sleep 0.01; done; "
        let engine = supervised([Self.idle, loading + Self.serving], supervision)
        defer { engine.stop() }
        try await engine.load()
        let first = try XCTUnwrap(engine.workerPID)
        XCTAssertEqual(kill(first, SIGKILL), 0)
        await reach(supervision, "stop", 1)
        XCTAssertFalse(engine.isReady)
        supervision.advance(2)
        await waitForStarted(in: dir)
        if engine.workerPID == first { await diagnose(supervision, engine, "warmup", old: first) }
        // The new worker runs but has not loaded and warmed up.
        XCTAssertNotEqual(engine.workerPID, first)
        XCTAssertFalse(engine.isReady)
        XCTAssertEqual(supervision.count("start"), 1)
        do {
            _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTFail("served before the new worker's warm-up")
        } catch {}
        XCTAssertTrue(FileManager.default.createFile(atPath: warm.path, contents: nil))
        await reach(supervision, "start", 2)
        XCTAssertTrue(engine.isReady)
    }

    func testOffSwitchWithdrawsAnIdleResidentWorker() async throws {
        let suite = "QwenProcessTests-" + UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let withdrawn = expectation(description: "off switch withdrew readiness")
        let engine = runner("printf 'QWEN-ZH-2\\n'; exec /bin/sleep 60", defaults: defaults) { withdrawn.fulfill() }
        defer { engine.stop() }
        try await engine.load()
        defaults.set(true, forKey: QwenASRTranscriber.disabledKey)
        XCTAssertFalse(engine.isReady)
        await fulfillment(of: [withdrawn], timeout: 2)
    }

    func testResidentProcessServesTwoFramedRequests() async throws {
        let engine = runner(#"printf 'QWEN-ZH-2\n'; for i in 1 2; do /bin/dd bs=1 count=6 of=/dev/null 2>/dev/null; printf '\000\000\000\000\003abc'; done; exec /bin/sleep 60"#) {}
        defer { engine.stop() }
        try await engine.load()
        for _ in 0..<2 {
            let result = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
            XCTAssertEqual(result.text, "abc")
            XCTAssertEqual(result.language, "zh")
        }
    }

    func testHungGenerationAndMalformedReplyFramingWithdraw() async throws {
        for script in ["exec /bin/sleep 60",
                       #"printf '\000\377\377\377\377'; exec /bin/sleep 60"#,
                       #"printf '\002\000\000\000\000'; exec /bin/sleep 60"#,
                       #"printf '\001\000\000\000\001x'; exec /bin/sleep 60"#] {
            let withdrawn = expectation(description: "withdrawn")
            let engine = runner("printf 'QWEN-ZH-2\\n'; " + script, timeout: .milliseconds(500)) { withdrawn.fulfill() }
            try await engine.load()
            do {
                _ = try await engine.transcribe(pcm16le: Data([0, 0]), language: "zh")
                XCTFail("expected rejection")
            } catch {}
            XCTAssertFalse(engine.isReady)
            await fulfillment(of: [withdrawn], timeout: 2)
            engine.stop()
        }
    }

    /// A worker that dies by itself (a crash, or the system killing it for
    /// memory) is relaunched every time, and the dead one is reaped first.
    /// Each round is a fresh runner: SIGKILL from outside, the 2 s wait, then
    /// the new worker must start. On macOS the relaunch used to hang now and
    /// then; on failure the test prints every thread's stack.
    func testWorkerThatDiesByItselfIsRelaunchedEveryTime() async throws {
        for round in 1...40 {
            let supervision = Supervision()
            let engine = supervised([Self.idle], supervision)
            defer { engine.stop() }
            try await engine.load()
            let first = try XCTUnwrap(engine.workerPID)
            XCTAssertEqual(kill(first, SIGKILL), 0)
            await reach(supervision, "stop", 1)
            supervision.advance(2)
            let deadline = Date().addingTimeInterval(3)
            while supervision.count("start") < 2, Date() < deadline { try await Task.sleep(nanoseconds: 10_000_000) }
            guard supervision.count("start") == 2 else {
                for line in threadStacks() { FileHandle.standardError.write(Data("stack \(line)\n".utf8)) }
                XCTFail("round \(round): no relaunch 3 s after the wait; launches \(supervision.count("launch"))")
                return
            }
            XCTAssertNotEqual(engine.workerPID, first)
            XCTAssertTrue(kill(first, 0) == -1 && errno == ESRCH, "round \(round): the dead worker was not reaped")
            XCTAssertFalse(supervision.overlapped)
        }
    }

    // MARK: - Diagnostic only (round 1 on Darwin); prints lines starting QWEN-DIAG.

    private func say(_ line: String) {
        FileHandle.standardError.write(Data("QWEN-DIAG \(line)\n".utf8))
    }

    /// Polls every 10 ms; the wait in ms, or nil after `limit` seconds.
    private func poll(_ limit: TimeInterval, _ condition: () -> Bool) async -> Int? {
        let start = Date()
        while !condition() {
            if Date().timeIntervalSince(start) > limit { return nil }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        return Int(Date().timeIntervalSince(start) * 1000)
    }

    private func counts(_ supervision: Supervision) -> String {
        let names = ["launch", "start", "stop"]
        return names.map { "\($0)=\(supervision.count($0))" }.joined(separator: " ") + " pending=\(supervision.pending)"
    }

    /// The trail, the runner's state, the old worker's state, the fd budget
    /// and a socket pair made as qwen_open_channel makes it; then waits 15 s
    /// for a late launch and checks whether the old worker was reaped.
    private func diagnose(_ supervision: Supervision, _ engine: QwenASRTranscriber, _ tag: String, old: pid_t?) async {
        for line in supervision.notes { say("\(tag) \(line)") }
        say("\(tag) \(counts(supervision)) ready=\(engine.isReady) pid=\(String(describing: engine.workerPID))")
        if let old {
            let alive = kill(old, 0), aliveErrno = alive == 0 ? 0 : errno
            say("\(tag) old=\(old) kill0=\(alive) errno=\(aliveErrno)")
        }
        let (limit, open) = diagFileDescriptors()
        let (made, madeErrno) = diagOpenChannel()
        say("\(tag) nofile=\(limit) open=\(open) channel=\(made) errno=\(madeErrno)")
        let seen = supervision.notes.count
        let late = await poll(15) { supervision.count("launch") > 1 }
        say("\(tag) late launch after \(late.map { "\($0)ms" } ?? "none in 15 s"); \(counts(supervision))")
        for line in supervision.notes.dropFirst(seen) { say("\(tag) \(line)") }
        if let old {
            var status: Int32 = 0
            let reaped = waitpid(old, &status, WNOHANG), reapedErrno = reaped == -1 ? errno : 0
            say("\(tag) waitpid(old)=\(reaped) errno=\(reapedErrno)")
        }
    }

    /// Foundation alone: waitUntilExit on a child killed from outside, called
    /// once isRunning is false (or at once), from the launching context or
    /// another one. Never fails; prints one line per round.
    func testZDiagnosticWaitUntilExitAfterObservedExit() async throws {
        say("env \(ProcessInfo.processInfo.operatingSystemVersionString) cpus=\(ProcessInfo.processInfo.activeProcessorCount)")
        for mode in ["queue", "same-thread", "other-thread", "queue-kill-wait", "handler-other-thread"] {
            for round in 1...4 {
                let queue = DispatchQueue(label: "qwen-diag-\(mode)-\(round)", qos: .utility)
                let first = DiagLane(), second = DiagLane()
                let launchOn: (@escaping () -> Void) -> Void = mode.hasPrefix("queue") ? { queue.async(execute: $0) } : { first.run($0) }
                let waitOn: (@escaping () -> Void) -> Void = mode.hasPrefix("queue") ? { queue.async(execute: $0) } :
                    mode == "same-thread" ? { first.run($0) } : { second.run($0) }
                let exited = DispatchSemaphore(value: 0)
                let fds = diagSocketPair()
                let local = FileHandle(fileDescriptor: fds.0, closeOnDealloc: true)
                let launched: (Process, String)? = await withCheckedContinuation { continuation in
                    launchOn {
                        let process = Process()
                        process.executableURL = URL(fileURLWithPath: "/bin/sh")
                        process.arguments = ["-c", "printf x; exec /bin/sleep 60"]
                        process.environment = [:]
                        let child = FileHandle(fileDescriptor: fds.1, closeOnDealloc: true)
                        process.standardInput = child
                        process.standardOutput = child
                        process.standardError = FileHandle.nullDevice
                        if mode.hasPrefix("handler") { process.terminationHandler = { _ in exited.signal() } }
                        do { try process.run() } catch { continuation.resume(returning: nil); return }
                        try? child.close()
                        continuation.resume(returning: (process, diagThread()))
                    }
                }
                guard let launched else { say("probe \(mode) #\(round) launch threw"); continue }
                let (process, launchThread) = launched
                _ = try? local.read(upToCount: 1)
                let pid = process.processIdentifier
                kill(pid, SIGKILL)
                var seen = "-"
                if mode != "queue-kill-wait" {
                    seen = (await poll(3) { !process.isRunning }).map { "\($0)ms" } ?? "never"
                }
                let state = DiagBox()
                waitOn {
                    state.set("thread", diagThread())
                    state.set("running", "\(process.isRunning)")
                    if mode.hasPrefix("handler") {
                        state.set("signal", exited.wait(timeout: .now() + 3) == .success ? "yes" : "timeout")
                    } else {
                        process.waitUntilExit()
                    }
                    state.set("done", "yes")
                }
                let returned = await poll(3) { state.get("done") != nil }
                let gone = kill(pid, 0) == -1 && errno == ESRCH
                say("probe \(mode) #\(round) launch=\(launchThread) wait=\(state.get("thread") ?? "-") seen=\(seen) " +
                    "running=\(state.get("running") ?? "-") returned=\(returned.map { "\($0)ms" } ?? "HUNG 3s") " +
                    "signal=\(state.get("signal") ?? "-") reaped=\(gone)")
            }
        }
    }

    /// The worker-exit restart through the runner, repeated: an idle or a
    /// serving second worker, killed from outside or by the memory limit.
    /// Never fails; prints one line per round and the trail of a stuck one.
    func testZDiagnosticWorkerExitRestartLoop() async throws {
        let cases: [(String, [String], Bool)] = [("idle-idle-kill", [Self.idle, Self.idle], false),
                                                 ("idle-serving-kill", [Self.idle, Self.serving], false),
                                                 ("idle-serving-fat", [Self.idle, Self.serving], true)]
        for (label, scripts, fat) in cases {
            for round in 1...6 {
                let supervision = Supervision()
                let engine = supervised(scripts, supervision)
                do { try await engine.load() } catch { say("loop \(label) #\(round) load threw"); continue }
                guard let first = engine.workerPID else { continue }
                if fat { supervision.fatten(first) } else { kill(first, SIGKILL) }
                let stopped = await poll(3) { supervision.count("stop") >= 1 }
                supervision.advance(2)
                let started = await poll(3) { supervision.count("start") >= 2 }
                say("loop \(label) #\(round) stop=\(stopped.map { "\($0)ms" } ?? "none") start2=\(started.map { "\($0)ms" } ?? "NONE 3s") " +
                    counts(supervision))
                if started == nil { for line in supervision.notes { say("loop \(label) #\(round) \(line)") } }
                engine.stop()
            }
        }
    }
}

/// Diagnostic only: a thread that runs jobs in order and never runs its run loop.
private final class DiagLane: @unchecked Sendable {
    private let lock = NSLock()
    private var jobs: [() -> Void] = []
    private let waiting = DispatchSemaphore(value: 0)

    init() {
        let thread = Thread { [self] in
            while true {
                waiting.wait()
                let job = lock.withLock { jobs.removeFirst() }
                job()
            }
        }
        thread.start()
    }

    func run(_ job: @escaping () -> Void) {
        lock.withLock { jobs.append(job) }
        waiting.signal()
    }
}

/// Diagnostic only: strings set on one thread and read on another.
private final class DiagBox: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [String: String] = [:]
    func set(_ key: String, _ value: String) { lock.withLock { values[key] = value } }
    func get(_ key: String) -> String? { lock.withLock { values[key] } }
}

private func diagThread() -> String {
    #if canImport(Darwin)
    var id: UInt64 = 0
    pthread_threadid_np(nil, &id)
    return "t\(id)"
    #else
    return "t" + String(String(UInt(pthread_self()), radix: 16).suffix(5))
    #endif
}

private func diagSocketPair() -> (Int32, Int32) {
    var fds: [Int32] = [-1, -1]
    #if canImport(Darwin)
    _ = socketpair(AF_UNIX, SOCK_STREAM, 0, &fds)
    #else
    _ = socketpair(AF_UNIX, Int32(SOCK_STREAM.rawValue), 0, &fds)
    #endif
    return (fds[0], fds[1])
}

/// The soft open-file limit and how many descriptors below it are open.
private func diagFileDescriptors() -> (UInt64, Int) {
    var limit = rlimit()
    #if canImport(Darwin)
    _ = getrlimit(RLIMIT_NOFILE, &limit)
    #else
    _ = getrlimit(__rlimit_resource_t(RLIMIT_NOFILE.rawValue), &limit)
    #endif
    let soft = UInt64(limit.rlim_cur)
    let open = (0..<Int32(min(soft, 10_000))).filter { fcntl($0, F_GETFD) != -1 }.count
    return (soft, open)
}

/// The steps of qwen_open_channel: (0 or -1, errno), descriptors closed again.
private func diagOpenChannel() -> (Int32, Int32) {
    var fds: [Int32] = [-1, -1]
    #if canImport(Darwin)
    guard socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0 else { return (-1, errno) }
    #else
    guard socketpair(AF_UNIX, Int32(SOCK_STREAM.rawValue), 0, &fds) == 0 else { return (-1, errno) }
    #endif
    defer { close(fds[0]); close(fds[1]) }
    var enabled: Int32 = 1
    for fd in fds {
        guard fcntl(fd, F_SETFD, FD_CLOEXEC) >= 0 else { return (-1, errno) }
        #if canImport(Darwin)
        guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, socklen_t(MemoryLayout<Int32>.size)) == 0 else { return (-1, errno) }
        #else
        _ = enabled
        #endif
    }
    return (0, 0)
}

#if os(macOS)
private var stackFrames = UnsafeMutablePointer<UnsafeMutableRawPointer?>.allocate(capacity: 64)
private var stackDepth: Int32 = -1

/// Every other thread's stack: each one records its frames in a SIGUSR2
/// handler, and they are named with dladdr afterwards.
private func threadStacks() -> [String] {
    _ = stackFrames
    stackDepth = -1
    signal(SIGUSR2) { _ in stackDepth = backtrace(stackFrames, 64) }
    var list: thread_act_array_t?
    var count: mach_msg_type_number_t = 0
    guard task_threads(mach_task_self_, &list, &count) == KERN_SUCCESS, let list else { return ["task_threads failed"] }
    var lines: [String] = []
    for index in 0..<Int(count) {
        guard let thread = pthread_from_mach_thread_np(list[index]), pthread_equal(thread, pthread_self()) == 0 else { continue }
        var id: UInt64 = 0
        pthread_threadid_np(thread, &id)
        stackDepth = -1
        guard pthread_kill(thread, SIGUSR2) == 0 else { continue }
        var tries = 0
        while stackDepth < 0, tries < 100 { usleep(2_000); tries += 1 }
        let frames = (0..<Int(max(stackDepth, 0))).map { frame -> String in
            var info = Dl_info()
            guard let address = stackFrames[frame], dladdr(address, &info) != 0 else { return "?" }
            if let name = info.dli_sname { return String(cString: name) }
            let image = info.dli_fname.map { String(cString: $0).split(separator: "/").last.map(String.init) ?? "" } ?? "?"
            return image + "+" + String(UInt(bitPattern: address) - UInt(bitPattern: info.dli_fbase), radix: 16)
        }
        lines.append("t\(id): " + frames.prefix(24).joined(separator: " < "))
    }
    return lines
}
#else
private func threadStacks() -> [String] { [] }
#endif
