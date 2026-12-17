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
