import Darwin
import Foundation
#if os(macOS)
import Security
#endif
import QwenProcess
import SharedTypes
import WANKit

/// The worker answered that this request failed its checks. The receiver
/// replies `internal`; the same worker serves the next request.
struct QwenRequestFailed: Error {}

/// One resident, supervised MLX Audio process per opted-in supplier. Raw PCM
/// and UTF-8 replies travel only on an inherited local socket.
///
/// A worker that is gone or stuck is killed and the capability withdrawn at
/// once. After the first start was offered, a new worker starts 2 s, 10 s,
/// then 30 s later and is offered only once it is ready. A fourth failure
/// before ten failure-free minutes leaves it withdrawn until the app restarts.
/// Nothing restarts while the off-switch is set; clearing it starts clean.
final class QwenASRTranscriber: AudioTranscriber, @unchecked Sendable {
    static let disabledKey = "teale.qwenASR.disabled"
    static let restartDelays: [TimeInterval] = [2, 10, 30]
    static let failureWindow: TimeInterval = 600
    /// Fixed text: no audio, transcript, requester or path.
    static let withdrawnLine = "Audio: Qwen withdrawn after repeated worker failures until the app restarts"
    private static let revision = "a8379a2e2f9e313c9292cdf1af4055ab56d50d55"
    private static let readyMarker = Data("QWEN-ASR-3\n".utf8)
    private static let outputLimit = 8192
    private static let footprintLimit: Int64 = 7 * 1024 * 1024 * 1024
    // A request starts with a selector byte and a 3-byte big-endian length:
    // `forced` pins Chinese, `detect` lets the model name the language.
    private static let forced: UInt8 = 0
    private static let detect: UInt8 = 1
    // Each reply starts with a status byte and a 4-byte big-endian length:
    // `answered` with the UTF-8 text, `requestFailed` with none. A `detect`
    // request is answered `detected`: a 3-byte NUL-padded code, then the text.
    private static let answered: UInt8 = 0
    private static let requestFailed: UInt8 = 1
    private static let detected: UInt8 = 2

    /// Time and timers for the restart policy; tests advance their own.
    struct RestartClock: Sendable {
        var now: @Sendable () -> TimeInterval
        var after: @Sendable (TimeInterval, @escaping @Sendable () -> Void) -> Void

        static let system = RestartClock(
            now: { TimeInterval(DispatchTime.now().uptimeNanoseconds) / 1_000_000_000 },
            after: { delay, work in DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + delay, execute: work) })
    }

    private let lock = NSLock()
    private var process = Process()
    /// Left by the latest worker's termination handler, once it is reaped.
    private var reaped = DispatchGroup()
    private let ioQueue = DispatchQueue(label: "teale.qwen-asr.io", qos: .utility)
    private let defaults: UserDefaults
    private let configure: @Sendable (Process) throws -> Void
    private let loadTimeout: DispatchTimeInterval
    private let jobTimeout: DispatchTimeInterval
    private let clock: RestartClock
    private let footprint: @Sendable (pid_t) -> Int64
    private let log: @Sendable (String) -> Void
    private let didStart: @Sendable (QwenASRTranscriber) -> Void
    private let didStop: @Sendable () -> Void
    private var socket: FileHandle?
    private var monitor: DispatchSourceTimer?
    private var deadline: DispatchTime?
    private var ready = false
    /// For good: stop(), a failed first start or too many failures.
    private var stopped = false
    /// A worker has been offered once; later failures restart it.
    private var offered = false
    /// The off-switch took the worker down; switching on starts clean.
    private var switchedOff = false
    /// Changes on every launch and teardown, so stale events act on nothing.
    private var generation: UInt64 = 0
    private var restartToken: UInt64?
    private var failures = 0
    private var lastFailure: TimeInterval?
    private var jobs: UInt64 = 0
    /// The current job was cancelled: its answer is read and dropped.
    private var discarded = false

    init(defaults: UserDefaults = .standard, loadTimeout: DispatchTimeInterval = .seconds(120), jobTimeout: DispatchTimeInterval = .seconds(30),
         clock: RestartClock = .system, footprint: @escaping @Sendable (pid_t) -> Int64 = { qwen_physical_footprint($0) },
         log: @escaping @Sendable (String) -> Void = { FileHandle.standardError.write(Data("[WAN] \($0)\n".utf8)) },
         configure: @escaping @Sendable (Process) throws -> Void = { try QwenASRTranscriber.configureBundledWorker($0) },
         didStart: @escaping @Sendable (QwenASRTranscriber) -> Void = { _ in },
         didStop: @escaping @Sendable () -> Void) {
        self.defaults = defaults
        self.configure = configure
        self.loadTimeout = loadTimeout
        self.jobTimeout = jobTimeout
        self.clock = clock
        self.footprint = footprint
        self.log = log
        self.didStart = didStart
        self.didStop = didStop
    }

    var isReady: Bool {
        lock.withLock { ready && !stopped && process.isRunning && !defaults.bool(forKey: Self.disabledKey) }
    }

    /// The latest worker process, if one was ever launched; for tests.
    var workerPID: pid_t? {
        lock.withLock { process.processIdentifier == 0 ? nil : process.processIdentifier }
    }

    func load() async throws {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                ioQueue.async {
                    if self.startWorker() {
                        continuation.resume()
                    } else {
                        continuation.resume(throwing: AudioTranscriberError.modelUnavailable)
                    }
                }
            }
        } onCancel: { self.stop() }
    }

    /// Runs on ioQueue. The worker prints its marker only after it loaded the
    /// model and passed its warm-up; only then is the capability offered.
    private func startWorker() -> Bool {
        let (attempt, previous, reaped) = lock.withLock { () -> (UInt64, Process, DispatchGroup) in
            generation += 1
            return (generation, process, self.reaped)
        }
        do {
            // Never two workers: the killed one has exited and been reaped.
            // Its termination handler says so. waitUntilExit() is not used: on
            // macOS it can block for good here after a worker died by itself.
            if previous.processIdentifier != 0 { reaped.wait() }
            let handle = try launch(attempt)
            guard try Self.readExactly(Self.readyMarker.count, from: handle) == Self.readyMarker else {
                throw AudioTranscriberError.modelUnavailable
            }
            try lock.withLock {
                guard !stopped, generation == attempt, healthyLocked() else { throw AudioTranscriberError.modelUnavailable }
                deadline = nil
                ready = true
                offered = true
            }
            didStart(self)
            return true
        } catch {
            workerLost(attempt)
            return false
        }
    }

    /// MLX needs arm64 macOS 27 or later. ASSUMPTION, unproven: an app built
    /// with an older SDK may be told a compatibility number, the real major
    /// minus ten (as macOS 11 told 10.16), so 17 to 25 stand for 27 to 35. No
    /// released macOS had those numbers. The gate logs what it was told.
    static func supportsRuntime(arm64: Bool, osMajor: Int) -> Bool {
        arm64 && (osMajor >= 27 || (17...25).contains(osMajor))
    }

    static func gateLine(osMajor: Int, supported: Bool) -> String {
        "Audio: Qwen gate told macOS major \(osMajor), \(supported ? "accepted" : "refused")"
    }

    private static func configureBundledWorker(_ process: Process) throws {
        #if os(macOS) && arch(arm64)
        let major = ProcessInfo.processInfo.operatingSystemVersion.majorVersion
        let supported = supportsRuntime(arm64: true, osMajor: major)
        FileHandle.standardError.write(Data("[WAN] \(gateLine(osMajor: major, supported: supported))\n".utf8))
        guard supported else {
            throw AudioTranscriberError.modelUnavailable
        }
        let app = Bundle.main.bundleURL.resolvingSymlinksInPath()
        guard let team = Bundle.main.object(forInfoDictionaryKey: "TealeQwenTeamID") as? String,
              team.range(of: "^[A-Z0-9]{10}$", options: .regularExpression) != nil else {
            throw AudioTranscriberError.modelUnavailable
        }
        // Scripts and the plain prefix live in sealed resources. Check the seal
        // before starting Python, including after the app has been relocated.
        let requirement = "anchor apple generic and identifier \"com.teale.app\" and " +
            "certificate 1[field.1.2.840.113635.100.6.2.6] exists and " +
            "certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"\(team)\""
        var code: SecStaticCode?
        var expected: SecRequirement?
        let flags = SecCSFlags(rawValue: kSecCSStrictValidate | kSecCSCheckNestedCode | kSecCSCheckAllArchitectures | SecCSFlags.noNetworkAccess.rawValue)
        guard SecStaticCodeCreateWithPath(app as CFURL, [], &code) == errSecSuccess, let code,
              SecRequirementCreateWithString(requirement as CFString, [], &expected) == errSecSuccess, let expected,
              SecStaticCodeCheckValidity(code, flags, expected) == errSecSuccess else {
            throw AudioTranscriberError.modelUnavailable
        }
        try configureWorker(process, resources: app.appendingPathComponent("Contents/Resources"))
        #else
        throw AudioTranscriberError.modelUnavailable
        #endif
    }

    static func configureWorker(_ process: Process, resources: URL) throws {
        let prefix = resources.appendingPathComponent("QwenRuntime")
        let python = prefix.appendingPathComponent("bin/python3.12")
        let worker = resources.appendingPathComponent("qwen_asr_worker.py")
        let snapshot = resources.appendingPathComponent("QwenASR").appendingPathComponent(Self.revision)
        // No libpython: the bundled interpreter links it statically.
        let files = [python, worker, prefix.appendingPathComponent("lib/python3.12/os.py"),
                     prefix.appendingPathComponent("lib/python3.12/encodings/__init__.py")]
        let dirs = [snapshot, prefix.appendingPathComponent("lib/python3.12/lib-dynload"),
                    prefix.appendingPathComponent("lib/python3.12/site-packages")]
        for path in files + dirs {
            guard path.path == path.resolvingSymlinksInPath().path else { throw AudioTranscriberError.modelUnavailable }
        }
        for path in files {
            guard try path.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
                throw AudioTranscriberError.modelUnavailable
            }
        }
        for path in dirs {
            guard try path.resourceValues(forKeys: [.isDirectoryKey]).isDirectory == true else {
                throw AudioTranscriberError.modelUnavailable
            }
        }
        guard FileManager.default.isExecutableFile(atPath: python.path) else { throw AudioTranscriberError.modelUnavailable }
        // Launch fails closed if the OS sandbox or staged runtime is missing.
        let profile = """
            (version 1)(allow default)(deny network*)(deny process-fork)
            (deny file-map-executable)
            (allow file-map-executable (subpath (param "QWEN_PREFIX"))
                (subpath "/usr/lib") (subpath "/System/Library")
                (subpath "/System/Volumes/Preboot/Cryptexes/OS/usr/lib")
                (subpath "/System/Volumes/Preboot/Cryptexes/OS/System/Library"))
            (deny file-write* (subpath "/"))(allow file-write* (literal "/dev/null"))
            """
        process.executableURL = URL(fileURLWithPath: "/usr/bin/sandbox-exec")
        process.arguments = ["-D", "QWEN_PREFIX=" + prefix.path, "-p", profile, python.path, "-I", "-B", "-S", worker.path, snapshot.path]
        process.currentDirectoryURL = resources
        process.environment = [
            "HOME": "/var/empty", "HF_HOME": "/var/empty", "HF_MODULES_CACHE": "/var/empty",
            "HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1", "HF_HUB_DISABLE_IMPLICIT_TOKEN": "1",
            "HF_HUB_DISABLE_TELEMETRY": "1", "DO_NOT_TRACK": "1", "TOKENIZERS_PARALLELISM": "false",
            "TRANSFORMERS_VERBOSITY": "error", "LC_ALL": "C"
        ]
    }

    private func launch(_ attempt: UInt64) throws -> FileHandle {
        var fds: [Int32] = [-1, -1]
        guard qwen_open_channel(&fds) == 0 else { throw AudioTranscriberError.modelUnavailable }
        let local = FileHandle(fileDescriptor: fds[0], closeOnDealloc: true)
        let child = FileHandle(fileDescriptor: fds[1], closeOnDealloc: true)
        defer { try? child.close() }
        // Resource seal validation may read the full model. Count it against
        // startup and allow cancellation to acquire the lock while it runs.
        let loadDeadline = DispatchTime.now() + loadTimeout
        let candidate = Process()
        try configure(candidate)
        try lock.withLock {
            guard !stopped, !switchedOff, generation == attempt, socket == nil, !process.isRunning,
                  DispatchTime.now() < loadDeadline, !defaults.bool(forKey: Self.disabledKey) else {
                throw AudioTranscriberError.modelUnavailable
            }
            let exited = DispatchGroup()
            exited.enter()
            candidate.terminationHandler = { _ in exited.leave() }
            process = candidate
            reaped = exited
            process.standardInput = child
            process.standardOutput = child
            process.standardError = FileHandle.nullDevice
            do {
                try process.run()
            } catch {
                // Never launched, so no handler runs; an entered group may not be freed.
                exited.leave()
                throw error
            }
            socket = local
            deadline = loadDeadline
            if monitor == nil {
                let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
                timer.schedule(deadline: .now(), repeating: .milliseconds(200))
                timer.setEventHandler { [weak self] in self?.checkHealth() }
                monitor = timer
                timer.resume()
            }
        }
        return local
    }

    /// Every 200 ms until the runner stops for good, also while a restart
    /// waits or the off-switch is on.
    func checkHealth() {
        enum Step { case lost(UInt64), switchOff, switchOn }
        let step: Step? = lock.withLock {
            guard !stopped else { return nil }
            let disabled = defaults.bool(forKey: Self.disabledKey)
            if switchedOff { return disabled ? nil : .switchOn }
            if offered, disabled { return .switchOff }
            return socket != nil && !healthyLocked() ? .lost(generation) : nil
        }
        switch step {
        case .lost(let attempt): workerLost(attempt)
        case .switchOff: switchOff()
        case .switchOn: switchOn()
        case nil: break
        }
    }

    /// Caller holds the lock, including when transitioning from loading to ready.
    private func healthyLocked() -> Bool {
        guard process.isRunning, !defaults.bool(forKey: Self.disabledKey) else { return false }
        if let deadline, DispatchTime.now() >= deadline { return false }
        let footprint = footprint(process.processIdentifier)
        return (0...Self.footprintLimit).contains(footprint)
    }

    /// Caller holds the lock. Kills the worker, if any; stale reads and
    /// timers of it no longer match `generation`.
    private func endWorkerLocked() {
        ready = false
        deadline = nil
        if let socket { shutdown(socket.fileDescriptor, SHUT_RDWR) }
        socket = nil
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
        generation += 1
    }

    /// The worker of `attempt` exited, broke its channel or framing, passed
    /// a deadline or its memory limit, or a restarted one failed to start.
    private func workerLost(_ attempt: UInt64) {
        let offered = lock.withLock { self.offered }
        if !offered {
            // A first start fails closed, as before.
            stop()
        } else if defaults.bool(forKey: Self.disabledKey) {
            switchOff()
        } else {
            fail(attempt)
        }
    }

    private func fail(_ attempt: UInt64) {
        let outcome: (withdraw: Bool, restart: (delay: TimeInterval, token: UInt64)?)? = lock.withLock {
            guard !stopped, !switchedOff, generation == attempt else { return nil }
            let withdraw = ready
            endWorkerLocked()
            let now = clock.now()
            if let lastFailure, now - lastFailure >= Self.failureWindow { failures = 0 }
            failures += 1
            lastFailure = now
            guard failures <= Self.restartDelays.count else {
                stopped = true
                monitor?.cancel()
                monitor = nil
                return (withdraw, nil)
            }
            restartToken = generation
            return (withdraw, (Self.restartDelays[failures - 1], generation))
        }
        guard let outcome else { return }
        if let restart = outcome.restart {
            clock.after(restart.delay) { [weak self] in self?.restart(restart.token) }
        } else {
            log(Self.withdrawnLine)
        }
        if outcome.withdraw { didStop() }
    }

    private func restart(_ token: UInt64) {
        let start = lock.withLock { () -> Bool in
            guard restartToken == token, !stopped, !switchedOff else { return false }
            restartToken = nil
            // The off-switch wins even before the monitor has seen it.
            if defaults.bool(forKey: Self.disabledKey) {
                switchedOff = true
                return false
            }
            return true
        }
        if start { ioQueue.async { _ = self.startWorker() } }
    }

    private func switchOff() {
        let withdraw = lock.withLock { () -> Bool in
            guard !stopped, offered, !switchedOff else { return false }
            switchedOff = true
            restartToken = nil
            let withdraw = ready
            endWorkerLocked()
            return withdraw
        }
        if withdraw { didStop() }
    }

    /// Switching on again starts clean: a fresh worker and failure count.
    private func switchOn() {
        let start = lock.withLock { () -> Bool in
            guard !stopped, switchedOff, !defaults.bool(forKey: Self.disabledKey) else { return false }
            switchedOff = false
            failures = 0
            lastFailure = nil
            return true
        }
        if start { ioQueue.async { _ = self.startWorker() } }
    }

    func stop() {
        let withdraw = lock.withLock { () -> Bool? in
            guard !stopped else { return nil }
            stopped = true
            restartToken = nil
            monitor?.cancel()
            monitor = nil
            let withdraw = ready || !offered
            endWorkerLocked()
            return withdraw
        }
        if withdraw == true { didStop() }
    }

    /// - Parameter language: `zh`, or nil when the request said `auto`.
    func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
        guard language == nil || language == "zh" else { throw AudioTranscriberError.unsupportedLanguage }
        let selector = language == nil ? Self.detect : Self.forced
        guard !pcm16le.isEmpty, pcm16le.count <= AudioTranscribeV1.maxPCMBytes, pcm16le.count.isMultiple(of: 2) else {
            throw AudioTranscriberError.modelUnavailable
        }
        let (handle, attempt, job) = try lock.withLock {
            guard ready, !stopped, process.isRunning, !defaults.bool(forKey: Self.disabledKey),
                  deadline == nil, let socket else { throw AudioTranscriberError.modelUnavailable }
            deadline = .now() + jobTimeout
            jobs += 1
            discarded = false
            return (socket, generation, jobs)
        }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                ioQueue.async {
                    let sent = self.lock.withLock { () -> Bool in
                        guard self.discarded else { return true }
                        self.deadline = nil
                        return false
                    }
                    guard sent else {
                        continuation.resume(throwing: CancellationError())
                        return
                    }
                    let reply: (text: Data, language: String)?
                    do {
                        reply = try Self.exchange(pcm16le, selector: selector, on: handle)
                    } catch {
                        self.workerLost(attempt)
                        continuation.resume(throwing: AudioTranscriberError.modelUnavailable)
                        return
                    }
                    // The channel is in step: the same worker serves the next job.
                    let discarded = self.lock.withLock { () -> Bool? in
                        guard !self.stopped, self.generation == attempt, self.healthyLocked() else { return nil }
                        self.deadline = nil
                        return self.discarded
                    }
                    guard let discarded else {
                        self.checkHealth()
                        continuation.resume(throwing: AudioTranscriberError.modelUnavailable)
                        return
                    }
                    // A cancelled job's answer is dropped here: never logged, sent or kept.
                    if discarded {
                        continuation.resume(throwing: CancellationError())
                    } else if let reply, let text = String(data: reply.text, encoding: .utf8) {
                        continuation.resume(returning: AudioTranscription(text: text, language: reply.language))
                    } else {
                        continuation.resume(throwing: QwenRequestFailed())
                    }
                }
            }
        } onCancel: { self.discard(job) }
    }

    /// A cancelled job keeps its worker: the generation finishes under the
    /// job deadline, and only then is the next job accepted.
    private func discard(_ job: UInt64) {
        lock.withLock {
            if jobs == job, deadline != nil { discarded = true }
        }
    }

    /// One request. Returns the reply text and its language code, or nil when
    /// the worker answered that this request failed or named no known code.
    /// Throws when the channel or framing broke.
    private static func exchange(_ pcm: Data, selector: UInt8, on handle: FileHandle) throws -> (text: Data, language: String)? {
        var word = (UInt32(selector) << 24 | UInt32(pcm.count)).bigEndian
        try handle.write(contentsOf: withUnsafeBytes(of: &word) { Data($0) })
        try handle.write(contentsOf: pcm)
        let header = try readExactly(5, from: handle)
        let count = header.dropFirst().reduce(0) { $0 * 256 + Int($1) }
        switch header[0] {
        case answered where selector == forced && count <= outputLimit:
            return (try readExactly(count, from: handle), "zh")
        case detected where selector == detect && count <= outputLimit:
            let code = try readExactly(3, from: handle)
            let text = try readExactly(count, from: handle)
            return detectedLanguage(code, empty: count == 0).map { (text, $0) }
        case requestFailed where count == 0: return nil
        default: throw AudioTranscriberError.modelUnavailable
        }
    }

    /// The code whose NUL-padded bytes are `field`: one of the fixed table
    /// for text, `und` for none; anything else nil.
    static func detectedLanguage(_ field: Data, empty: Bool) -> String? {
        let codes = empty ? [QwenDetectedLanguage.undetermined] : Array(QwenDetectedLanguage.codes)
        return codes.first { Data($0.utf8) + Data(count: 3 - $0.utf8.count) == field }
    }

    private static func readExactly(_ length: Int, from handle: FileHandle) throws -> Data {
        var data = Data()
        while data.count < length {
            guard let chunk = try handle.read(upToCount: length - data.count), !chunk.isEmpty else {
                throw AudioTranscriberError.modelUnavailable
            }
            data.append(chunk)
        }
        return data
    }
}
