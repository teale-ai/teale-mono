import Foundation
import SharedTypes

// MARK: - Cluster Message

public enum ClusterMessage: Codable, Sendable {
    // Handshake
    case hello(HelloPayload)
    case helloAck(HelloPayload)

    // Health
    case heartbeat(HeartbeatPayload)
    case heartbeatAck(HeartbeatPayload)

    // Inference
    case inferenceRequest(InferenceRequestPayload)
    case inferenceChunk(InferenceChunkPayload)
    case inferenceComplete(InferenceCompletePayload)
    case inferenceError(InferenceErrorPayload)

    // Model sharing
    case modelQuery(ModelQueryPayload)
    case modelQueryResponse(ModelQueryResponsePayload)
    case modelTransferRequest(ModelTransferRequestPayload)
    case modelTransferChunk(ModelTransferChunkPayload)
    case modelTransferComplete(ModelTransferCompletePayload)

    // Agent protocol
    case agentMessage(AgentTransportPayload)

    // USDC transfer
    case usdcTransferRequest(USDCTransferPayload)
    case usdcTransferConfirm(USDCTransferConfirmPayload)

    // Group E2E encrypted chat
    case groupKeyExchange(GroupKeyExchangeTransportPayload)
    case groupMessage(GroupMessageTransportPayload)
    case groupSyncRequest(GroupSyncRequestTransportPayload)
    case groupSyncResponse(GroupSyncResponseTransportPayload)
    case groupConfigUpdate(GroupConfigUpdateTransportPayload)

    // PTN (Private TealeNet) membership
    case ptnJoinRequest(PTNJoinRequestTransportPayload)
    case ptnJoinResponse(PTNJoinResponseTransportPayload)

    // PIN exit-node data plane (Phase 1): SOCKS5-over-Noise byte streams.
    case socksOpen(SocksOpenPayload)
    case socksOpenResult(SocksOpenResultPayload)
    case socksData(SocksDataPayload)
    case socksClose(SocksClosePayload)

    // Speech-to-text (capability `audio.transcribe.v1`), one job per segment.
    // The associated values are LABELED, so the synthesized Codable writes
    // the fields directly under the case key, with NO `_0` wrapper (the
    // agreed audio wire format; the Rust decoder accepts either shape):
    //   {"audioHello":{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","languages":["pt","en"],"maxCost":0}}
    //   {"audioRequest":{"requestId":"<uuid>","model":"whisper-large-v3-turbo","language":"auto","pcm":"<base64>"}}
    //   {"audioResult":{"requestId":"<uuid>","text":"…","language":"pt"}}
    //   {"audioError":{"requestId":"<uuid>","code":"busy"}}
    //   {"audioCancel":{"requestId":"<uuid>"}}
    // `pcm` is base64 of mono 16 kHz signed 16-bit little-endian PCM, at most
    // `AudioTranscribeV1.maxPCMBytes` decoded bytes. Audio rides only an
    // encrypted (Noise) WAN session, and only the Whisper runner serves it.
    case audioHello(capability: String, model: String, languages: [String], maxCost: Int)
    case audioRequest(requestId: String, model: String, language: String, pcm: String)
    case audioResult(requestId: String, text: String, language: String)
    case audioError(requestId: String, code: String)
    case audioCancel(requestId: String)
}

// MARK: - Wire Decoding

extension ClusterMessage {
    /// The hello a node sends once its Whisper model is loaded, after the
    /// encrypted session is up.
    public static var audioHelloV1: ClusterMessage {
        audioHello(for: .whisper)
    }

    public static func audioHello(for profile: AudioSupplierProfile) -> ClusterMessage {
        let advert = profile.advert
        return .audioHello(capability: advert.capability, model: advert.model, languages: advert.languages, maxCost: 0)
    }

    /// True for the five audio cases.
    public var isAudio: Bool {
        switch self {
        case .audioHello, .audioRequest, .audioResult, .audioError, .audioCancel: return true
        default: return false
        }
    }

    /// Audio case keys; their payload may also arrive wrapped in `_0`.
    static let audioCaseKeys: Set<String> = ["audioHello", "audioRequest", "audioResult", "audioError", "audioCancel"]

    /// Decode a message received from a peer. Same as the default decoding,
    /// plus one tolerance: an audio message whose payload is wrapped in `_0`
    /// (the Swift default for unlabeled cases, which the Rust encoder emits
    /// for the older cases) is accepted too. Only a message that fails the
    /// default decoding is re-read, so every other message costs nothing.
    public static func decodeWire(_ data: Data, decoder: JSONDecoder = JSONDecoder()) throws -> ClusterMessage {
        do {
            return try decoder.decode(ClusterMessage.self, from: data)
        } catch {
            guard
                let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                object.count == 1,
                let entry = object.first,
                audioCaseKeys.contains(entry.key),
                let wrapper = entry.value as? [String: Any],
                wrapper.count == 1,
                let payload = wrapper["_0"] as? [String: Any],
                let flat = try? JSONSerialization.data(withJSONObject: [entry.key: payload])
            else { throw error }
            return try decoder.decode(ClusterMessage.self, from: flat)
        }
    }
}

// MARK: - Audio Error Codes

/// Short codes carried by `ClusterMessage.audioError`.
public enum AudioErrorCode {
    /// `pcm` is not base64, is empty, or has an odd byte count.
    public static let invalidAudio = "invalid_audio"
    /// `pcm` decodes to more than `AudioTranscribeV1.maxPCMBytes` bytes.
    public static let tooLarge = "too_large"
    /// `model` is not `whisper-large-v3-turbo`.
    public static let unsupportedModel = "unsupported_model"
    /// `requestId` is not a UUID in canonical lower-case form.
    public static let invalidRequestId = "invalid_request_id"
    /// `language` is neither `auto` nor a language code Whisper knows.
    public static let unsupportedLanguage = "unsupported_language"
    /// The Whisper model is not loaded on this node.
    public static let modelUnavailable = "model_unavailable"
    /// Another audio job is running; this node runs one at a time.
    public static let busy = "busy"
    /// The job was stopped by `audioCancel`.
    public static let cancelled = "cancelled"
    /// The request arrived on an unencrypted (legacy plaintext) relay session.
    public static let encryptionRequired = "encryption_required"
    /// The request arrived on a session the trusted gateway did not open
    /// and authenticate (a direct link, or another peer).
    public static let notAuthorized = "not_authorized"
    /// The job ran past the receiver's time limit; the slot was freed.
    public static let timeout = "timeout"
    /// The runner failed.
    public static let `internal` = "internal"
}

// MARK: - PIN Exit-Node Stream Payloads

/// Open an exit-node byte stream (consumer → exit provider). The provider
/// validates active membership in `pinId` and its own per-pin exit opt-in,
/// then dials `destHost:destPort`. DNS resolves on the EXIT side - send
/// hostnames (SOCKS5 ATYP=3) so consumer-side DNS poisoning is irrelevant.
public struct SocksOpenPayload: Codable, Sendable {
    public var pinId: String
    public var streamID: UUID
    public var destHost: String
    public var destPort: UInt16
    public init(pinId: String, streamID: UUID, destHost: String, destPort: UInt16) {
        self.pinId = pinId
        self.streamID = streamID
        self.destHost = destHost
        self.destPort = destPort
    }
}

public struct SocksOpenResultPayload: Codable, Sendable {
    public var streamID: UUID
    public var ok: Bool
    public var error: String?
    public init(streamID: UUID, ok: Bool, error: String? = nil) {
        self.streamID = streamID
        self.ok = ok
        self.error = error
    }
}

/// Stream payload in either direction. Keep chunks small - the transport
/// fragments at ~1100 bytes of plaintext.
public struct SocksDataPayload: Codable, Sendable {
    public var streamID: UUID
    public var data: Data
    public init(streamID: UUID, data: Data) {
        self.streamID = streamID
        self.data = data
    }
}

public struct SocksClosePayload: Codable, Sendable {
    public var streamID: UUID
    public var reason: String?
    public init(streamID: UUID, reason: String? = nil) {
        self.streamID = streamID
        self.reason = reason
    }
}

// MARK: - Group Key Exchange Payload (transport wrapper)

public struct GroupKeyExchangeTransportPayload: Codable, Sendable {
    public var data: Data
    public var senderNodeID: String

    public init(data: Data, senderNodeID: String) {
        self.data = data
        self.senderNodeID = senderNodeID
    }
}

/// P2P group chat message (encrypted payload).
public struct GroupMessageTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded StoredMessage
    public init(data: Data) { self.data = data }
}

/// Sync request: peer sends their vector clock to catch up.
public struct GroupSyncRequestTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded GroupSyncRequestPayload
    public init(data: Data) { self.data = data }
}

/// Sync response: batch of missed messages.
public struct GroupSyncResponseTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded GroupSyncResponsePayload
    public init(data: Data) { self.data = data }
}

/// Group config update (admin-signed MD files).
public struct GroupConfigUpdateTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded GroupConfigUpdatePayload
    public init(data: Data) { self.data = data }
}

// MARK: - PTN Transport Payloads

/// PTN join request (joiner → inviter).
public struct PTNJoinRequestTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded PTNJoinRequestPayload
    public init(data: Data) { self.data = data }
}

/// PTN join response (inviter → joiner, contains signed certificate).
public struct PTNJoinResponseTransportPayload: Codable, Sendable {
    public var data: Data // JSON-encoded PTNJoinResponsePayload
    public init(data: Data) { self.data = data }
}

// MARK: - Agent Transport Payload

public struct AgentTransportPayload: Codable, Sendable {
    public var data: Data

    public init(data: Data) {
        self.data = data
    }
}

// MARK: - Handshake Payloads

public struct HelloPayload: Codable, Sendable {
    public var deviceInfo: DeviceInfo
    public var protocolVersion: Int
    public var clusterPasscodeHash: String?
    public var loadedModels: [String]
    public var ownerUserID: UUID?

    public init(
        deviceInfo: DeviceInfo,
        protocolVersion: Int = 1,
        clusterPasscodeHash: String? = nil,
        loadedModels: [String] = [],
        ownerUserID: UUID? = nil
    ) {
        self.deviceInfo = deviceInfo
        self.protocolVersion = protocolVersion
        self.clusterPasscodeHash = clusterPasscodeHash
        self.loadedModels = loadedModels
        self.ownerUserID = ownerUserID
    }
}

// MARK: - Health Payloads

public struct HeartbeatPayload: Codable, Sendable {
    public var deviceID: UUID
    public var timestamp: Date
    public var thermalLevel: ThermalLevel
    public var throttleLevel: Int  // 0-100
    public var loadedModels: [String]
    public var isGenerating: Bool
    public var queueDepth: Int
    public var organizationID: String?  // Optional for backward compat
    public var ownerUserID: UUID?
    /// Audio capabilities served right now (`audio.transcribe.v1` while the
    /// Whisper model is loaded). Additive: omitted from the JSON when nil.
    public var audioCapabilities: [AudioCapabilityAdvert]?

    public init(
        deviceID: UUID,
        timestamp: Date = Date(),
        thermalLevel: ThermalLevel = .nominal,
        throttleLevel: Int = 100,
        loadedModels: [String] = [],
        isGenerating: Bool = false,
        queueDepth: Int = 0,
        organizationID: String? = nil,
        ownerUserID: UUID? = nil,
        audioCapabilities: [AudioCapabilityAdvert]? = nil
    ) {
        self.audioCapabilities = audioCapabilities
        self.deviceID = deviceID
        self.timestamp = timestamp
        self.thermalLevel = thermalLevel
        self.throttleLevel = throttleLevel
        self.loadedModels = loadedModels
        self.isGenerating = isGenerating
        self.queueDepth = queueDepth
        self.organizationID = organizationID
        self.ownerUserID = ownerUserID
    }
}

// MARK: - Inference Payloads

public struct InferenceRequestPayload: Codable, Sendable {
    public var requestID: UUID
    public var request: ChatCompletionRequest
    public var streaming: Bool

    public init(requestID: UUID = UUID(), request: ChatCompletionRequest, streaming: Bool = true) {
        self.requestID = requestID
        self.request = request
        self.streaming = streaming
    }
}

public struct InferenceChunkPayload: Codable, Sendable {
    public var requestID: UUID
    public var chunk: ChatCompletionChunk

    public init(requestID: UUID, chunk: ChatCompletionChunk) {
        self.requestID = requestID
        self.chunk = chunk
    }
}

public struct InferenceCompletePayload: Codable, Sendable {
    public var requestID: UUID

    public init(requestID: UUID) {
        self.requestID = requestID
    }
}

public struct InferenceErrorPayload: Codable, Sendable {
    public var requestID: UUID
    public var errorMessage: String

    public init(requestID: UUID, errorMessage: String) {
        self.requestID = requestID
        self.errorMessage = errorMessage
    }
}

// MARK: - Model Sharing Payloads

public struct ModelQueryPayload: Codable, Sendable {
    public var modelID: String

    public init(modelID: String) {
        self.modelID = modelID
    }
}

public struct ModelQueryResponsePayload: Codable, Sendable {
    public var modelID: String
    public var available: Bool
    public var totalSizeBytes: UInt64?

    public init(modelID: String, available: Bool, totalSizeBytes: UInt64? = nil) {
        self.modelID = modelID
        self.available = available
        self.totalSizeBytes = totalSizeBytes
    }
}

public struct ModelTransferRequestPayload: Codable, Sendable {
    public var transferID: UUID
    public var modelID: String

    public init(transferID: UUID = UUID(), modelID: String) {
        self.transferID = transferID
        self.modelID = modelID
    }
}

public struct ModelTransferChunkPayload: Codable, Sendable {
    public var transferID: UUID
    public var fileName: String
    public var offset: UInt64
    public var data: Data
    public var isLastChunk: Bool

    public init(transferID: UUID, fileName: String, offset: UInt64, data: Data, isLastChunk: Bool) {
        self.transferID = transferID
        self.fileName = fileName
        self.offset = offset
        self.data = data
        self.isLastChunk = isLastChunk
    }
}

public struct ModelTransferCompletePayload: Codable, Sendable {
    public var transferID: UUID
    public var modelID: String

    public init(transferID: UUID, modelID: String) {
        self.transferID = transferID
        self.modelID = modelID
    }
}

// MARK: - USDC Transfer Payloads

public struct USDCTransferPayload: Codable, Sendable {
    public var transferID: UUID
    public var senderNodeID: String
    public var senderDeviceName: String?
    public var amount: Double
    public var memo: String?
    public var modelID: String?
    public var tokenCount: Int?

    public init(
        transferID: UUID = UUID(),
        senderNodeID: String,
        senderDeviceName: String? = nil,
        amount: Double,
        memo: String? = nil,
        modelID: String? = nil,
        tokenCount: Int? = nil
    ) {
        self.transferID = transferID
        self.senderNodeID = senderNodeID
        self.senderDeviceName = senderDeviceName
        self.amount = amount
        self.memo = memo
        self.modelID = modelID
        self.tokenCount = tokenCount
    }
}

public struct USDCTransferConfirmPayload: Codable, Sendable {
    public var transferID: UUID
    public var receiverNodeID: String
    public var accepted: Bool

    public init(transferID: UUID, receiverNodeID: String, accepted: Bool = true) {
        self.transferID = transferID
        self.receiverNodeID = receiverNodeID
        self.accepted = accepted
    }
}
