import Foundation

// MARK: - audio.transcribe.v1

/// Constants of the `audio.transcribe.v1` capability: one speech-to-text job
/// per segment of mono 16 kHz signed 16-bit little-endian PCM.
public enum AudioTranscribeV1 {
    /// Capability name advertised next to the node's loaded models.
    public static let capability = "audio.transcribe.v1"
    /// The only model this capability serves.
    public static let model = "whisper-large-v3-turbo"
    /// Languages advertised for this capability.
    public static let languages = ["pt", "en"]
    /// Sample rate of the PCM a request carries.
    public static let sampleRate = 16_000
    /// Most decoded PCM bytes one request may carry (30 s at 16 kHz, 16-bit mono).
    public static let maxPCMBytes = 960_000
    /// `language` value asking the runner to detect the spoken language.
    public static let autoLanguage = "auto"

    /// The advertisement a node publishes while its Whisper model is loaded.
    public static var advert: AudioCapabilityAdvert {
        AudioCapabilityAdvert(capability: capability, model: model, languages: languages)
    }
}

/// One audio capability a node supplies, published in the same places as
/// `loadedModels` (relay registration `NodeCapabilities` and the WAN
/// `HeartbeatPayload`) under the optional key `audioCapabilities`.
///
/// JSON: `{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","languages":["pt","en"]}`
public struct AudioCapabilityAdvert: Codable, Sendable, Equatable, Hashable {
    public var capability: String
    public var model: String
    public var languages: [String]

    public init(capability: String, model: String, languages: [String]) {
        self.capability = capability
        self.model = model
        self.languages = languages
    }
}

/// A supplier elects one profile at startup. Both use the same envelopes and
/// PCM limits. A session never changes its model.
public enum AudioSupplierProfile: Equatable, Sendable {
    case whisper
    case qwenMandarin

    public static func configured(_ env: [String: String] = ProcessInfo.processInfo.environment) -> Self? {
        switch env["TEALE_AUDIO_PROFILE"] {
        case nil, AudioTranscribeV1.model: return .whisper
        case "qwen3-asr-1.7b-8bit": return .qwenMandarin
        default: return nil
        }
    }

    public var advert: AudioCapabilityAdvert {
        switch self {
        case .whisper: return AudioTranscribeV1.advert
        case .qwenMandarin:
            return AudioCapabilityAdvert(capability: "audio.transcribe.v2", model: "qwen3-asr-1.7b-8bit", languages: ["auto", "zh"])
        }
    }
}

/// The `language` of a Qwen `audioResult` for a request that said `auto`.
public enum QwenDetectedLanguage {
    /// The codes of the languages the pinned Qwen3-ASR names (Filipino is `fil`).
    public static let codes: Set<String> = [
        "ar", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fil", "fr", "hi", "hu", "id", "it",
        "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sv", "th", "tr", "vi", "yue", "zh",
    ]
    /// No speech: the text is empty.
    public static let undetermined = "und"
}
