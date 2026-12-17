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

    private struct Job {
        let requestId: String
        let peer: String
        /// The connection the request came on; a disconnect matches on it, so
        /// the end of an older session cannot stop a newer session's job.
        let connection: String
        let byteCount: Int
        let task: Task<Void, Never>
        let reply: Reply
        /// Frees the slot if the runner never returns.
        var watchdog: Task<Void, Never>?
        /// Set when the job was stopped by audioCancel or a disconnect; its
        /// completion then sends nothing (the cancel already replied).
        var stopped: Bool = false
    }

    private let transcriber: any AudioTranscriber
    private let log: Log
    private let jobTimeoutNanos: UInt64
    private var job: Job?

    /// - Parameter jobTimeout: a job still running after this long is
    ///   cancelled, answered with audioError `timeout`, and its slot freed
    ///   (a 30 s segment takes ~6 s on an M3 Ultra).
    public init(transcriber: any AudioTranscriber, log: Log? = nil, jobTimeout: TimeInterval = 120) {
        self.transcriber = transcriber
        self.log = log ?? { line in FileHandle.standardError.write(Data("[Audio] \(line)\n".utf8)) }
        self.jobTimeoutNanos = UInt64(max(jobTimeout, 0.001) * 1_000_000_000)
    }

    /// The request id of the running job, if any.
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
            await cancelJob(requestId: requestId, peer: peer, reply: reply)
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
        job = current
        current.task.cancel()
        log("requestId=\(current.requestId) bytes=\(current.byteCount) code=cancelled reason=disconnect")
    }

    // MARK: Validation

    /// Validate a request. Returns the decoded PCM, or the audioError code.
    public static func validate(requestId: String, model: String, language: String, pcm: String) -> Result<Data, AudioRequestRefusal> {
        guard UUID(uuidString: requestId) != nil else { return .failure(.init(AudioErrorCode.invalidRequest)) }
        guard model == AudioTranscribeV1.model else { return .failure(.init(AudioErrorCode.unsupportedModel)) }
        guard isValidLanguageField(language) else { return .failure(.init(AudioErrorCode.unsupportedLanguage)) }
        // Base64 of maxPCMBytes is 4 * ceil(max/3) characters; refuse longer
        // strings before decoding them.
        let maxBase64Length = 4 * ((AudioTranscribeV1.maxPCMBytes + 2) / 3)
        guard pcm.utf8.count <= maxBase64Length else { return .failure(.init(AudioErrorCode.tooLarge)) }
        guard let data = Data(base64Encoded: pcm) else { return .failure(.init(AudioErrorCode.invalidAudio)) }
        guard data.count <= AudioTranscribeV1.maxPCMBytes else { return .failure(.init(AudioErrorCode.tooLarge)) }
        guard data.count > 0, data.count % 2 == 0 else { return .failure(.init(AudioErrorCode.invalidAudio)) }
        return .success(data)
    }

    /// `auto`, or a 2-3 letter lowercase language code (`pt`, `en`, `haw`).
    static func isValidLanguageField(_ language: String) -> Bool {
        if language == AudioTranscribeV1.autoLanguage { return true }
        let scalars = language.unicodeScalars
        return (2...3).contains(scalars.count) && scalars.allSatisfy { $0 >= "a" && $0 <= "z" }
    }

    // MARK: Jobs

    private func startJob(requestId: String, model: String, language: String, pcm: String, peer: String, connection: String, reply: @escaping Reply) async {
        let audio: Data
        switch Self.validate(requestId: requestId, model: model, language: language, pcm: pcm) {
        case .failure(let refusal):
            log("requestId=\(Self.loggable(requestId)) bytes=\(pcm.utf8.count / 4 * 3) duration_ms=0 code=\(refusal.code)")
            await reply(.audioError(requestId: requestId, code: refusal.code))
            return
        case .success(let data):
            audio = data
        }

        if let current = job {
            log("requestId=\(requestId) bytes=\(audio.count) duration_ms=0 code=busy running=\(current.requestId)")
            await reply(.audioError(requestId: requestId, code: AudioErrorCode.busy))
            return
        }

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
            await self?.finishJob(requestId: requestId, started: started, outcome: outcome, reply: reply)
        }
        job = Job(requestId: requestId, peer: peer, connection: connection, byteCount: byteCount, task: task, reply: reply)
        let timeoutNanos = jobTimeoutNanos
        job?.watchdog = Task { [weak self] in
            try? await Task.sleep(nanoseconds: timeoutNanos)
            guard !Task.isCancelled else { return }
            await self?.timeOut(requestId: requestId, task: task)
        }
    }

    /// The runner did not return in time: cancel it, answer `timeout`, and
    /// free the slot now (a runner that ignores cancellation finishes in the
    /// background; its late result is dropped).
    private func timeOut(requestId: String, task: Task<Void, Never>) async {
        guard let current = job, current.requestId == requestId, current.task == task else { return }
        job = nil
        task.cancel()
        log("requestId=\(requestId) bytes=\(current.byteCount) code=timeout")
        if !current.stopped {
            await current.reply(.audioError(requestId: requestId, code: AudioErrorCode.timeout))
        }
    }

    private func finishJob(requestId: String, started: Date, outcome: Result<AudioTranscription, Error>, reply: Reply) async {
        guard let current = job, current.requestId == requestId else { return }
        job = nil
        current.watchdog?.cancel()
        let ms = Int(Date().timeIntervalSince(started) * 1000)
        if current.stopped {
            // audioCancel already replied; a disconnect has no one to reply to.
            log("requestId=\(requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=stopped")
            return
        }
        switch outcome {
        case .success(let transcription):
            log("requestId=\(requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=ok language=\(transcription.language)")
            await reply(.audioResult(requestId: requestId, text: transcription.text, language: transcription.language))
        case .failure(let error):
            let code: String
            switch error {
            case is CancellationError: code = AudioErrorCode.cancelled
            case AudioTranscriberError.modelUnavailable: code = AudioErrorCode.modelUnavailable
            case AudioTranscriberError.unsupportedLanguage: code = AudioErrorCode.unsupportedLanguage
            default: code = AudioErrorCode.internal
            }
            // The error's type only, never its message (it could quote text).
            log("requestId=\(requestId) bytes=\(current.byteCount) duration_ms=\(ms) code=\(code) error_type=\(type(of: error))")
            await reply(.audioError(requestId: requestId, code: code))
        }
    }

    private func cancelJob(requestId: String, peer: String, reply: Reply) async {
        guard var current = job, current.requestId == requestId, current.peer == peer, !current.stopped else {
            log("requestId=\(Self.loggable(requestId)) code=cancel_ignored reason=no_running_job")
            return
        }
        current.stopped = true
        job = current
        current.task.cancel()
        log("requestId=\(requestId) bytes=\(current.byteCount) code=cancelled reason=audioCancel")
        await reply(.audioError(requestId: requestId, code: AudioErrorCode.cancelled))
    }

    /// A request id is logged only when it is a UUID (bounded, no payload).
    private static func loggable(_ requestId: String) -> String {
        UUID(uuidString: requestId) != nil ? requestId : "<invalid>"
    }
}

/// Why a request was refused before it ran: an `audioError` code.
public struct AudioRequestRefusal: Error, Equatable, Sendable {
    public let code: String
    public init(_ code: String) { self.code = code }
}
