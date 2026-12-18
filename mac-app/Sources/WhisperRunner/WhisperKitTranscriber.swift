import CoreML
import Foundation
import SharedTypes
import WANKit
import WhisperKit

/// The `audio.transcribe.v1` runner inside the Teale app: Whisper
/// large-v3-turbo on WhisperKit (Core ML on Apple silicon). No helper process,
/// no Python: the model runs in the app's own process.
public actor WhisperKitTranscriber: AudioTranscriber {

    // MARK: Configuration

    public struct Configuration: Sendable, Equatable {
        /// argmaxinc/whisperkit-coreml folder of Whisper large-v3-turbo.
        public static let defaultVariant = "openai_whisper-large-v3-v20240930_turbo"

        /// WhisperKit model variant to load.
        public var variant: String
        /// A local folder that already holds the variant's `.mlmodelc` files.
        /// When set, nothing is downloaded for the model.
        public var modelFolder: URL?
        /// Where WhisperKit downloads the model (when `modelFolder` is nil)
        /// and the tokenizer. Defaults under the app's Application Support.
        public var downloadBase: URL
        /// Run the encoder and decoder on the Neural Engine instead of the GPU.
        /// GPU is the default: no first-load Neural Engine compile.
        public var useNeuralEngine: Bool

        public init(
            variant: String = Configuration.defaultVariant,
            modelFolder: URL? = nil,
            downloadBase: URL = Configuration.defaultDownloadBase,
            useNeuralEngine: Bool = false
        ) {
            self.variant = variant
            self.modelFolder = modelFolder
            self.downloadBase = downloadBase
            self.useNeuralEngine = useNeuralEngine
        }

        /// `~/Library/Application Support/Teale/whisperkit`
        public static var defaultDownloadBase: URL {
            ModelStorageLayout.tealeApplicationSupportDirectory()
                .appendingPathComponent("whisperkit", isDirectory: true)
        }

        /// Environment keys (all optional except the switch):
        /// - `TEALE_AUDIO_TRANSCRIBE=1` turns the runner on (or the user
        ///   default `teale.audioTranscribe.enabled` = YES).
        /// - `TEALE_WHISPER_MODEL_FOLDER`: a pre-staged model folder.
        /// - `TEALE_WHISPER_DOWNLOAD_BASE`: download base for model + tokenizer.
        /// - `TEALE_WHISPER_VARIANT`: another whisperkit-coreml variant.
        /// - `TEALE_WHISPER_COMPUTE=ane`: use the Neural Engine.
        public static let enableKey = "TEALE_AUDIO_TRANSCRIBE"
        public static let enableDefaultsKey = "teale.audioTranscribe.enabled"

        /// The configuration when audio transcription is switched on, else nil.
        public static func fromEnvironment(
            _ env: [String: String] = ProcessInfo.processInfo.environment,
            defaults: UserDefaults = .standard
        ) -> Configuration? {
            let switchedOn: Bool
            if let flag = env[enableKey] {
                switchedOn = ["1", "true", "yes", "on"].contains(flag.lowercased())
            } else {
                switchedOn = defaults.bool(forKey: enableDefaultsKey)
            }
            guard switchedOn else { return nil }

            var config = Configuration()
            if let folder = env["TEALE_WHISPER_MODEL_FOLDER"], !folder.isEmpty {
                config.modelFolder = URL(fileURLWithPath: folder, isDirectory: true)
            }
            if let base = env["TEALE_WHISPER_DOWNLOAD_BASE"], !base.isEmpty {
                config.downloadBase = URL(fileURLWithPath: base, isDirectory: true)
            }
            if let variant = env["TEALE_WHISPER_VARIANT"], !variant.isEmpty {
                config.variant = variant
            }
            config.useNeuralEngine = env["TEALE_WHISPER_COMPUTE"]?.lowercased() == "ane"
            return config
        }
    }

    // MARK: State

    public let configuration: Configuration
    private var whisperKit: WhisperKit?

    public init(configuration: Configuration) {
        self.configuration = configuration
    }

    /// True once the model is loaded and can serve requests.
    public var isReady: Bool { whisperKit?.modelState == .loaded }

    /// Download (if needed) and load the model. Throws when it cannot load.
    public func load() async throws {
        if isReady { return }
        let units: MLComputeUnits = configuration.useNeuralEngine ? .cpuAndNeuralEngine : .cpuAndGPU
        let compute = ModelComputeOptions(
            melCompute: .cpuAndGPU,
            audioEncoderCompute: units,
            textDecoderCompute: units,
            prefillCompute: .cpuOnly
        )
        try FileManager.default.createDirectory(at: configuration.downloadBase, withIntermediateDirectories: true)
        let config = WhisperKitConfig(
            model: configuration.variant,
            downloadBase: configuration.downloadBase,
            modelRepo: "argmaxinc/whisperkit-coreml",
            modelFolder: configuration.modelFolder?.path,
            tokenizerFolder: configuration.downloadBase,
            computeOptions: compute,
            verbose: false,
            logLevel: .error,
            prewarm: false,
            load: true,
            download: configuration.modelFolder == nil
        )
        let kit = try await WhisperKit(config)
        guard kit.modelState == .loaded else { throw AudioTranscriberError.modelUnavailable }
        // Warm up: the first inference after a load pays a one-time GPU
        // pipeline cost (~7 s measured on the proof Mac). Pay it here, on one
        // second of silence, before the node advertises the capability.
        let silence = [Float](repeating: 0, count: AudioTranscribeV1.sampleRate)
        let warmUp = DecodingOptions(verbose: false, task: .transcribe, language: nil, temperature: 0,
                                     usePrefillPrompt: true, detectLanguage: true,
                                     skipSpecialTokens: true, withoutTimestamps: true)
        _ = try? await kit.transcribe(audioArray: silence, decodeOptions: warmUp) as [TranscriptionResult]
        whisperKit = kit
    }

    /// Release the model (stops advertising: the caller removes the receiver).
    public func unload() async {
        await whisperKit?.unloadModels()
        whisperKit = nil
    }

    // MARK: AudioTranscriber

    public func transcribe(pcm16le: Data, language: String?) async throws -> AudioTranscription {
        guard let kit = whisperKit, kit.modelState == .loaded else {
            throw AudioTranscriberError.modelUnavailable
        }
        if let language, !Constants.languageCodes.contains(language) {
            throw AudioTranscriberError.unsupportedLanguage
        }
        let samples = Self.floatSamples(fromPCM16LE: pcm16le)
        try Task.checkCancellation()

        // language nil = detect: WhisperKit predicts the language token
        // first, then decodes the text in that language.
        let options = DecodingOptions(
            verbose: false,
            task: .transcribe,
            language: language,
            temperature: 0,
            usePrefillPrompt: true,
            detectLanguage: language == nil,
            skipSpecialTokens: true,
            withoutTimestamps: true
        )
        let results: [TranscriptionResult] = try await kit.transcribe(audioArray: samples, decodeOptions: options)
        try Task.checkCancellation()

        let text = results
            .map { $0.text.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
        let detected = results.first?.language ?? language ?? ""
        return AudioTranscription(text: text, language: language ?? detected)
    }

    // MARK: PCM

    /// Mono signed 16-bit little-endian PCM to Float samples in [-1, 1).
    public static func floatSamples(fromPCM16LE data: Data) -> [Float] {
        let count = data.count / 2
        var samples = [Float](repeating: 0, count: count)
        data.withUnsafeBytes { raw in
            for i in 0..<count {
                let lo = UInt16(raw[2 * i])
                let hi = UInt16(raw[2 * i + 1])
                samples[i] = Float(Int16(bitPattern: lo | (hi << 8))) / 32768.0
            }
        }
        return samples
    }
}
