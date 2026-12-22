import Foundation
import SharedTypes
import ClusterKit

// MARK: - Audio Transcriber

/// The text a transcriber returns for one segment.
public struct AudioTranscription: Sendable, Equatable {
    public var text: String
    /// Language code of the speech (detected when the request said `auto`).
    public var language: String

    public init(text: String, language: String) {
        self.text = text
        self.language = language
    }
}

/// Errors a transcriber throws that map to a specific `audioError` code.
public enum AudioTranscriberError: Error, Sendable, Equatable {
    case modelUnavailable
    case unsupportedLanguage
}

/// Speech-to-text runner behind `audio.transcribe.v1` (WhisperKit in the app).
public protocol AudioTranscriber: Sendable {
    /// Transcribe mono 16 kHz signed 16-bit little-endian PCM.
    /// - Parameter language: a language code, or nil to detect it.
    /// Must honor Task cancellation.
    func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription
}

// MARK: - Audio Transcribe Receiver

/// Serves `audioRequest` / `audioCancel` messages arriving on the WAN
/// connection: validates each request, runs ONE job at a time on the
/// transcriber, and replies with `audioResult` or `audioError`.
///
/// Logs carry only the request id, byte count, duration and result code:
/// never the audio, its base64, or the transcript.
public actor AudioTranscribeReceiver {
    public typealias Reply = @Sendable (ClusterMessage) async -> Void
    public typealias Log = @Sendable (String) -> Void

    /// One accepted request. The runner belongs to it from start until the
    /// runner has really returned (also after a cancel, a disconnect or a
    /// timeout), so two runs never overlap. Every completion is matched by
    /// `attempt`, never by the external request id, and each attempt gets at
    /// most one terminal reply.
    private struct Job {
        let attempt: UInt64
        let requestId: String
        let peer: String
        /// The connection the request came on; a disconnect matches on it, so
        /// the end of an older session cannot stop a newer session's job.
        let connection: String
        let byteCount: Int
        /// The transcriber's language: nil when the request said `auto`.
        let language: String?
        let task: Task<Void, Never>
        let reply: Reply
        /// Cancels the runner if it has not returned in time.
        var watchdog: Task<Void, Never>?
        /// Stopped by audioCancel, a disconnect or the timeout: the runner is
        /// cancelled and its outcome, when it comes, is not sent.
        var stopped: Bool = false
        /// The attempt's one terminal reply has been sent (or, after a
        /// disconnect, will never be).
        var replied: Bool = false
    }

    public nonisolated let profile: AudioSupplierProfile
    public nonisolated let isReady: @Sendable () -> Bool
    private let transcriber: any AudioTranscriber
    private let log: Log
    private let jobTimeoutNanos: UInt64
    private var job: Job?
    private var nextAttempt: UInt64 = 0

    /// - Parameter jobTimeout: a job still running after this long is
    ///   cancelled and answered with audioError `timeout` (a 30 s segment
    ///   takes ~6 s on an M3 Ultra). Its slot frees when the runner returns.
    public init(transcriber: any AudioTranscriber, log: Log? = nil, jobTimeout: TimeInterval = 120,
                profile: AudioSupplierProfile = .whisper, isReady: @escaping @Sendable () -> Bool = { true }) {
        self.profile = profile
        self.isReady = isReady
        self.transcriber = transcriber
        self.log = log ?? { line in FileHandle.standardError.write(Data("[Audio] \(line)\n".utf8)) }
        self.jobTimeoutNanos = UInt64(max(jobTimeout, 0.001) * 1_000_000_000)
    }

    /// The request id of the job that owns the runner, if any (also while a
    /// stopped job's runner is still winding down).
    public var runningRequestId: String? { job?.requestId }

    // MARK: Entry points

    /// Handle one audio message from `peer`. Returns as soon as the job is
    /// started (or refused): the transcription runs in its own task, so the
    /// caller's message loop keeps reading (and can deliver an audioCancel).
    public func handle(_ message: ClusterMessage, fromPeer peer: String, connection: String? = nil, reply: @escaping Reply) async {
        switch message {
        case .audioRequest(let requestId, let model, let language, let pcm):
            await startJob(requestId: requestId, model: model, language: language, pcm: pcm, peer: peer, connection: connection ?? peer, reply: reply)
        case .audioCancel(let requestId):
            await cancelJob(requestId: requestId, peer: peer, connection: connection ?? peer)
        default:
            // audioHello / audioResult / audioError travel the other way.
            break
        }
    }

    /// A connection ended: stop the job that came on it (no reply: the
    /// connection is gone). `connection` defaults to the peer id, matching
    /// `handle(_:fromPeer:)` calls made without one.
    public func peerDisconnected(_ peer: String, connection: String? = nil) {
        guard var current = job, current.peer == peer, current.connection == (connection ?? peer), !current.stopped else { return }
        current.stopped = true
        current.replied = true
        job = current
        current.task.cancel()
        log("requestId=\(current.requestId) bytes=\(current.byteCount) code=cancelled reason=disconnect")
    }

    // MARK: Validation

    /// Validate a request. Returns the decoded PCM, or the audioError code.
    /// The request id must be a canonical lower-case UUID.
    public static func validate(requestId: String, model: String, language: String, pcm: String,
                                profile: AudioSupplierProfile = .whisper) -> Result<Data, AudioRequestRefusal> {
        guard isCanonicalRequestId(requestId, profile: profile) else { return .failure(.init(AudioErrorCode.invalidRequestId)) }
        guard model == profile.advert.model else { return .failure(.init(AudioErrorCode.unsupportedModel)) }
        let supported = profile == .whisper ? isValidLanguageField(language) : profile.advert.languages.contains(language)
        guard supported else { return .failure(.init(AudioErrorCode.unsupportedLanguage)) }
        // Base64 of maxPCMBytes is 4 * ceil(max/3) characters; refuse longer
        // strings before decoding them.
        let maxBase64Length = 4 * ((AudioTranscribeV1.maxPCMBytes + 2) / 3)
        guard pcm.utf8.count <= maxBase64Length else { return .failure(.init(AudioErrorCode.tooLarge)) }
        guard let data = Data(base64Encoded: pcm) else { return .failure(.init(AudioErrorCode.invalidAudio)) }
        guard data.count <= AudioTranscribeV1.maxPCMBytes else { return .failure(.init(AudioErrorCode.tooLarge)) }
        guard data.count > 0, data.count % 2 == 0 else { return .failure(.init(AudioErrorCode.invalidAudio)) }
        return .success(data)
    }

    /// A UUID in its canonical lower-case text form.
    static func isCanonicalRequestId(_ requestId: String, profile: AudioSupplierProfile = .whisper) -> Bool {
        guard requestId.utf8.count == 36, let uuid = UUID(uuidString: requestId),
              uuid.uuidString.lowercased() == requestId else { return false }
        return profile == .whisper || (uuid.uuid.6 >> 4 == 4 && uuid.uuid.8 >> 6 == 2)
    }

    /// A Qwen result is labelled with the request's language; for `auto`,
    /// with a detected code, or `und` when the text is empty.
    static func isQwenLabel(_ transcription: AudioTranscription, request language: String?) -> Bool {
        guard language == nil else { return transcription.language == language }
        return transcription.text.isEmpty ? transcription.language == QwenDetectedLanguage.undetermined
            : QwenDetectedLanguage.codes.contains(transcription.language)
    }

    /// `auto`, or a 2-3 letter lowercase language code (`pt`, `en`, `haw`).
    static func isValidLanguageField(_ language: String) -> Bool {
        if language == AudioTranscribeV1.autoLanguage { return true }
        let scalars = language.unicodeScalars
        return (2...3).contains(scalars.count) && scalars.allSatisfy { $0 >= "a" && $0 <= "z" }
    }

    // MARK: Jobs

    private func startJob(requestId: String, model: String, language: String, pcm: String, peer: String, connection: String, reply: @escaping Reply) async {
        guard isReady() else {
            await reply(.audioError(requestId: requestId, code: AudioErrorCode.modelUnavailable))
            return
        }
        let audio: Data
        switch Self.validate(requestId: requestId, model: model, language: language, pcm: pcm, profile: profile) {
        case .failure(let refusal):
            log("requestId=\(Self.loggable(requestId)) bytes=\(pcm.utf8.count / 4 * 3) duration_ms=0 code=\(refusal.code)")
            // Everything the Mac sends carries a lower-case request id.
            await reply(.audioError(requestId: requestId.lowercased(), code: refusal.code))
            return
        case .success(let data):
            audio = data
        }

        if let current = job {
            log("requestId=\(requestId) bytes=\(audio.count) duration_ms=0 code=busy running=\(current.requestId)")
            await reply(.audioError(requestId: requestId, code: AudioErrorCode.busy))
            return
        }

        nextAttempt += 1
        let attempt = nextAttempt
        let languageHint: String? = language == AudioTranscribeV1.autoLanguage ? nil : language
        let transcriber = self.transcriber
        let byteCount = audio.count
        let started = Date()
        log("requestId=\(requestId) bytes=\(byteCount) code=started")

        let task = Task { [weak self] in
            let outcome: Result<AudioTranscription, Error>
            do {
                let result = try await transcriber.transcribe(pcm16le: audio, language: languageHint)
                try Task.checkCancellation()
                outcome = .success(result)
            } catch {
                outcome = .failure(error)
            }
            await self?.finishJob(attempt: attempt, started: started, outcome: outcome)
        }
        job = Job(attempt: attempt, requestId: requestId, peer: peer, connection: connection, byteCount: byteCount,
                  language: languageHint, task: task, reply: reply)
        let timeoutNanos = jobTimeoutNanos
        job?.watchdog = Task { [weak self] in
            try? await Task.sleep(nanoseconds: timeoutNanos)
            guard !Task.isCancelled else { return }
            await self?.timeOut(attempt: attempt)
        }
    }

    /// Send this attempt's one terminal reply, if it has none yet.
    private func replyOnce(attempt: UInt64, _ message: ClusterMessage) async {
        guard var current = job, current.attempt == attempt, !current.replied else { return }
        current.replied = true
        job = current
        await current.reply(message)
    }

    /// The runner did not return in time: cancel it and answer `timeout`.
    /// The slot stays owned until the runner has really returned.
    private func timeOut(attempt: UInt64) async {
        guard var current = job, current.attempt == attempt, !current.stopped else { return }
        current.stopped = true
        job = current
        current.task.cancel()
        log("requestId=\(current.requestId) bytes=\(current.byteCount) code=timeout")
        await replyOnce(attempt: attempt, .audioError(requestId: current.requestId, code: AudioErrorCode.timeout))
    }

    /// The runner of `attempt` returned: free the slot; send the outcome only
    /// if the attempt was not stopped and has not replied.
    private func finishJob(attempt: UInt64, started: Date, outcome: Result<AudioTranscription, Error>) async {
        guard let current = job, current.attempt == attempt else { return }
        job = nil
        current.watchdog?.cancel()
        let ms = Int(Date().timeIntervalSince(started) * 1000)
        if current.stopped || current.replied {
            log("requestId=\(current.requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=stopped")
            return
        }
        let message: ClusterMessage
        switch outcome {
        case .success(let transcription):
            let result = ClusterMessage.audioResult(requestId: current.requestId, text: transcription.text, language: transcription.language)
            if profile == .qwenMandarin {
                guard isReady(), Self.isQwenLabel(transcription, request: current.language), transcription.text.utf8.count <= 8192,
                      let encoded = try? JSONEncoder().encode(result), encoded.count <= 16_768 else {
                    await current.reply(.audioError(requestId: current.requestId, code: AudioErrorCode.modelUnavailable))
                    return
                }
            }
            log("requestId=\(current.requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=ok language=\(transcription.language)")
            message = result
        case .failure(let error):
            let code: String
            switch error {
            case is CancellationError: code = AudioErrorCode.cancelled
            case AudioTranscriberError.modelUnavailable: code = AudioErrorCode.modelUnavailable
            case AudioTranscriberError.unsupportedLanguage: code = AudioErrorCode.unsupportedLanguage
            default: code = AudioErrorCode.internal
            }
            // The error's type only, never its message (it could quote text).
            log("requestId=\(current.requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=\(code) error_type=\(type(of: error))")
            message = .audioError(requestId: current.requestId, code: code)
        }
        // The slot is already free; this attempt had no reply yet.
        await current.reply(message)
    }

    private func cancelJob(requestId: String, peer: String, connection: String) async {
        guard var current = job, current.requestId == requestId, current.peer == peer, current.connection == connection, !current.stopped else {
            log("requestId=\(Self.loggable(requestId)) code=cancel_ignored reason=no_running_job")
            return
        }
        current.stopped = true
        job = current
        current.task.cancel()
        log("requestId=\(requestId) bytes=\(current.byteCount) code=cancelled reason=audioCancel")
        await replyOnce(attempt: current.attempt, .audioError(requestId: requestId, code: AudioErrorCode.cancelled))
    }

    /// A request id is logged only when it is a UUID (bounded, no payload).
    private static func loggable(_ requestId: String) -> String {
        UUID(uuidString: requestId) != nil ? requestId.lowercased() : "<invalid>"
    }
}

/// Why a request was refused before it ran: an `audioError` code.
public struct AudioRequestRefusal: Error, Equatable, Sendable {
    public let code: String
    public init(_ code: String) { self.code = code }
}
