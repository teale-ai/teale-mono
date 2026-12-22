import Foundation
import CryptoKit
import ClusterKit
import SharedTypes

public enum WANTransportConnection: Sendable {
    case direct(WireGuardPeerConnection)
    case relayed(RelayPeerConnection)

    public var remoteNodeID: String {
        switch self {
        case .direct(let connection):
            return connection.remoteNodeID
        case .relayed(let connection):
            return connection.remoteNodeID
        }
    }

    public func send(_ message: ClusterMessage) async throws {
        switch self {
        case .direct(let connection):
            try await connection.send(message)
        case .relayed(let connection):
            try await connection.send(message)
        }
    }

    public var incomingMessages: AsyncStream<ClusterMessage> {
        get async {
            switch self {
            case .direct(let connection):
                return await connection.incomingMessages
            case .relayed(let connection):
                return await connection.incomingMessages
            }
        }
    }

    public func cancel() async {
        switch self {
        case .direct(let connection):
            await connection.cancel()
        case .relayed(let connection):
            await connection.cancel()
        }
    }

    /// Cheap liveness probe: a direct transport must still be .connected; a
    /// relayed transport dies when its relay session is closed or dropped
    /// (the WANManager peer table can outlive the session underneath it).
    public var isLive: Bool {
        get async {
            switch self {
            case .direct(let connection):
                if case .connected = await connection.connectionState { return true }
                return false
            case .relayed(let connection):
                return await !connection.isClosed
            }
        }
    }
}

public actor RelayPeerConnection {
    public let sessionID: String
    public let remoteNodeID: String

    /// Sends one relayData payload to the remote node on this session.
    public typealias RawSend = @Sendable (Data) async throws -> Void
    /// Closes the relay session (`notifyRemote`: also tell the far side).
    public typealias RawClose = @Sendable (Bool) async -> Void
    /// Decides, before the responder replies, whether the initiator's
    /// revealed Noise static key may open an encrypted session for the node
    /// it claims to be (the Mac authenticates the gateway).
    public typealias InitiatorCheck = @Sendable (_ remoteNodeID: String, _ remoteStatic: Curve25519.KeyAgreement.PublicKey) async -> Bool

    private let rawSend: RawSend
    private let rawClose: RawClose
    /// This node's identity: its key-agreement key is the responder static key.
    private let localIdentity: WANNodeIdentity?
    /// Broadcast subscribers — each call to `incomingMessages` creates a new subscription.
    /// All subscribers receive every message (fan-out, not competing consumers).
    private var subscribers: [UUID: AsyncStream<ClusterMessage>.Continuation] = [:]
    /// Messages that arrived while no one was subscribed (the window between
    /// accepting a session and its listener starting). The first subscriber
    /// receives them, so a request sent right after audioHello is never lost.
    private var undelivered: [ClusterMessage] = []
    private static let maxUndelivered = 16
    public private(set) var isClosed = false

    /// Noise session for E2E encryption over the relay (nil = plaintext fallback for legacy peers)
    private var noiseSession: NoiseSession?

    /// Responder side: the check run on an initiator's static key, the
    /// message sent first once the encrypted session is up, and a handshake
    /// initiation that arrived before `configureResponder` was called.
    private var initiatorCheck: InitiatorCheck?
    private var firstEncryptedMessage: (@Sendable () async -> ClusterMessage?)?
    private var pendingInitiation: Data?
    /// While a responder handshake runs, `send` waits (so nothing leaves in
    /// plaintext after message 2, and the first encrypted message is the one
    /// the handshake sends) and a second initiation is dropped.
    private var responderHandshakeInFlight = false
    private var handshakeWaiters: [CheckedContinuation<Void, Never>] = []

    /// True once a Noise handshake has completed on this session.
    public var isEncrypted: Bool { noiseSession != nil }
    /// True when the remote side started this session's Noise handshake and
    /// its static key passed the responder check (the gateway, authenticated).
    public private(set) var initiatorAuthenticated = false
    /// The model offered in the first encrypted hello on this connection.
    public private(set) var offeredAudioModel: String?
    /// Hex of the remote static key a responder handshake authenticated.
    public private(set) var remoteStaticKeyHex: String?

    public init(sessionID: String, remoteNodeID: String, relayClient: RelayClient, localIdentity: WANNodeIdentity? = nil) {
        self.sessionID = sessionID
        self.remoteNodeID = remoteNodeID
        self.localIdentity = localIdentity
        self.rawSend = { data in
            try await relayClient.sendRelayedClusterMessage(toNodeID: remoteNodeID, sessionID: sessionID, data: data)
        }
        self.rawClose = { notifyRemote in
            await relayClient.closeRelayedSession(sessionID: sessionID, toNodeID: remoteNodeID, notifyRemote: notifyRemote)
        }
    }

    /// A connection over an arbitrary carrier (tests drive the relay bytes).
    init(sessionID: String, remoteNodeID: String, localIdentity: WANNodeIdentity?, send: @escaping RawSend, close: @escaping RawClose) {
        self.sessionID = sessionID
        self.remoteNodeID = remoteNodeID
        self.localIdentity = localIdentity
        self.rawSend = send
        self.rawClose = close
    }

    /// Perform Noise handshake over the relay channel (initiator side).
    public func performHandshake(localIdentity: WANNodeIdentity, remoteWGPublicKey: Curve25519.KeyAgreement.PublicKey) async throws {
        // Send handshake message 1 via relay
        let (msg1, state) = try NoiseHandshake.initiatorBegin(
            localStatic: localIdentity.keyAgreementPrivateKey,
            remoteStaticPublic: remoteWGPublicKey
        )
        var packet = Data([0x01])
        packet.append(msg1)
        try await rawSend(packet)

        // Wait for message 2
        let msg2Data = try await waitForHandshakeResponse()
        guard msg2Data.first == 0x02 else {
            throw NoiseError.handshakeFailed("Expected relay handshake response (0x02)")
        }

        let keys = try NoiseHandshake.initiatorFinish(state: state, message2: Data(msg2Data.dropFirst()))
        self.noiseSession = NoiseSession(keys: keys)
    }

    /// Perform Noise handshake over the relay channel (responder side).
    public func performResponderHandshake(localIdentity: WANNodeIdentity, message1: Data) async throws {
        guard message1.first == 0x01 else {
            throw NoiseError.handshakeFailed("Expected relay handshake initiation (0x01)")
        }

        let (msg2, keys, _) = try NoiseHandshake.responderComplete(
            localStatic: localIdentity.keyAgreementPrivateKey,
            message1: Data(message1.dropFirst())
        )

        var packet = Data([0x02])
        packet.append(msg2)
        try await rawSend(packet)
        self.noiseSession = NoiseSession(keys: keys)
    }

    /// Accept Noise handshakes the remote side initiates on this session
    /// (the gateway initiates; this node is the responder). `check` runs on
    /// the initiator's revealed static key BEFORE the reply;
    /// `firstEncryptedMessage` is sent as the first encrypted message (the
    /// `audioHello` while the Whisper model is loaded; nil sends nothing).
    public func configureResponder(
        check: @escaping InitiatorCheck,
        firstEncryptedMessage: @escaping @Sendable () async -> ClusterMessage?
    ) async {
        guard !isClosed else { return }
        initiatorCheck = check
        self.firstEncryptedMessage = firstEncryptedMessage
        if let initiation = pendingInitiation {
            pendingInitiation = nil
            await respondToInitiation(initiation)
        }
    }

    /// Responder half of Noise_IK on this relay session: complete the
    /// handshake, authenticate the initiator, reply with message 2, switch
    /// the session to encrypted, send the first encrypted message.
    private func respondToInitiation(_ packet: Data) async {
        guard let identity = localIdentity, let check = initiatorCheck else {
            // Not configured yet: keep the newest initiation until it is.
            pendingInitiation = packet
            return
        }
        guard !responderHandshakeInFlight else {
            Self.log("relay handshake initiation from \(remoteNodeID.prefix(16))... while one is in progress - dropping")
            return
        }
        responderHandshakeInFlight = true
        defer { finishResponderHandshake() }
        do {
            let (msg2, keys, remoteStatic) = try NoiseHandshake.responderComplete(
                localStatic: identity.keyAgreementPrivateKey,
                message1: Data(packet.dropFirst())
            )
            guard await check(remoteNodeID, remoteStatic) else {
                // No reply: the session stays as it was (unencrypted, no audio).
                Self.log("relay handshake from \(remoteNodeID.prefix(16))... refused: initiator key not trusted; no reply on session \(sessionID.prefix(8))")
                return
            }
            guard !isClosed else { return }
            var reply = Data([0x02])
            reply.append(msg2)
            try await rawSend(reply)
            let session = NoiseSession(keys: keys)
            noiseSession = session
            initiatorAuthenticated = true
            remoteStaticKeyHex = remoteStatic.rawRepresentation.map { String(format: "%02x", $0) }.joined()
            Self.log("relay session \(sessionID.prefix(8)) with \(remoteNodeID.prefix(16))... encrypted (Noise_IK responder)")
            if let first = await firstEncryptedMessage?() {
                do {
                    let packet = try session.encrypt(try JSONEncoder().encode(first))
                    if case .audioHello(_, let model, _, _) = first { offeredAudioModel = model }
                    try await rawSend(packet)
                    Self.log("sent \(Self.caseName(first)) on session \(sessionID.prefix(8))")
                } catch {
                    offeredAudioModel = nil
                    Self.log("sending \(Self.caseName(first)) on session \(sessionID.prefix(8)) failed (\(Self.errorKind(error)))")
                }
            }
        } catch {
            Self.log("relay handshake from \(remoteNodeID.prefix(16))... failed (\(Self.errorKind(error))); session \(sessionID.prefix(8)) stays as it was")
        }
    }

    private func finishResponderHandshake() {
        responderHandshakeInFlight = false
        let waiters = handshakeWaiters
        handshakeWaiters.removeAll()
        for waiter in waiters { waiter.resume() }
    }

    /// Drop the responder hooks (they may hold references back to the owner).
    private func clearResponderHooks() {
        initiatorCheck = nil
        firstEncryptedMessage = nil
        pendingInitiation = nil
        finishResponderHandshake()
    }

    private var handshakeResponseContinuation: CheckedContinuation<Data, Error>?

    private func waitForHandshakeResponse() async throws -> Data {
        try await withCheckedThrowingContinuation { continuation in
            self.handshakeResponseContinuation = continuation
        }
    }

    /// Called by RelayClient when raw relay data arrives during handshake
    func receiveHandshakeData(_ data: Data) {
        handshakeResponseContinuation?.resume(returning: data)
        handshakeResponseContinuation = nil
    }

    /// Each caller gets a dedicated stream. All subscribers receive every message.
    public var incomingMessages: AsyncStream<ClusterMessage> {
        let id = UUID()
        let (stream, continuation) = AsyncStream<ClusterMessage>.makeStream()
        subscribers[id] = continuation
        if !undelivered.isEmpty {
            for message in undelivered { continuation.yield(message) }
            undelivered.removeAll()
        }
        continuation.onTermination = { [weak self] _ in
            Task { await self?.removeSubscriber(id) }
        }
        return stream
    }

    private func removeSubscriber(_ id: UUID) {
        subscribers.removeValue(forKey: id)
    }

    public func send(_ message: ClusterMessage) async throws {
        guard !isClosed else {
            throw WANError.peerDisconnected
        }
        // A responder handshake in progress decides plaintext vs encrypted.
        while responderHandshakeInFlight {
            await withCheckedContinuation { handshakeWaiters.append($0) }
        }
        guard !isClosed else {
            throw WANError.peerDisconnected
        }

        let jsonData = try JSONEncoder().encode(message)

        let dataToSend: Data
        if let session = noiseSession {
            // E2E encrypted: one JSON object per encrypted message, no prefix.
            dataToSend = try session.encrypt(jsonData)
        } else {
            // Audio never leaves on the plaintext path.
            guard !message.isAudio else { throw NoiseError.handshakeFailed("audio requires an encrypted relay session") }
            // Plaintext fallback (legacy peers without WG keys)
            dataToSend = jsonData
        }

        try await rawSend(dataToSend)
    }

    public func cancel() async {
        guard !isClosed else { return }
        isClosed = true
        clearResponderHooks()
        undelivered.removeAll()
        for continuation in subscribers.values {
            continuation.finish()
        }
        subscribers.removeAll()
        await rawClose(true)
    }

    func receiveRelayedClusterMessage(_ data: Data) async {
        guard !isClosed else { return }

        // During handshake phase, route raw data to the handshake continuation
        if noiseSession == nil, handshakeResponseContinuation != nil {
            receiveHandshakeData(data)
            return
        }

        // The remote side initiates a Noise handshake (plaintext JSON never
        // starts with 0x01).
        if noiseSession == nil, data.first == 0x01 {
            await respondToInitiation(data)
            return
        }

        let jsonData: Data
        let encrypted: Bool
        if let session = noiseSession {
            // E2E encrypted: decrypt before decoding. Log failures - a silent
            // drop here makes a healthy-looking lane drop all inbound data.
            // An established session never re-handshakes (a Noise_IK message 1
            // can be replayed); a peer that lost its keys redials with a fresh
            // session.
            guard let decrypted = try? session.decrypt(data) else {
                Self.log("RelayPeerConnection: failed to decrypt \(data.count) bytes for session \(sessionID.prefix(8))... - dropping")
                return
            }
            jsonData = decrypted
            encrypted = true
        } else {
            // Plaintext fallback
            jsonData = data
            encrypted = false
        }

        // The v2 gateway bounds the entire JSON request in addition to its PCM.
        if offeredAudioModel == AudioSupplierProfile.qwenMandarin.advert.model, jsonData.count > 1_281_024 { return }
        let message: ClusterMessage
        do {
            message = try ClusterMessage.decodeWire(jsonData)
        } catch {
            // Never print any part of the (decrypted) message: length and
            // error kind only.
            Self.log("RelayPeerConnection: failed to decode ClusterMessage (\(jsonData.count) bytes, \(Self.errorKind(error))) on session \(sessionID.prefix(8))... - dropping")
            return
        }

        if !encrypted, message.isAudio {
            // Audio is refused on the legacy unencrypted path: it never
            // reaches the receiver or Whisper. A request gets a content-free
            // audioError so the sender fails fast.
            Self.log("RelayPeerConnection: refused \(Self.caseName(message)) on unencrypted session \(sessionID.prefix(8))... (\(jsonData.count) bytes)")
            if case .audioRequest(let requestId, _, _, _) = message {
                let refusal = ClusterMessage.audioError(requestId: requestId, code: AudioErrorCode.encryptionRequired)
                if let json = try? JSONEncoder().encode(refusal) {
                    try? await rawSend(json)
                }
            }
            return
        }

        guard !subscribers.isEmpty else {
            if undelivered.count >= Self.maxUndelivered {
                undelivered.removeFirst()
                Self.log("RelayPeerConnection: no listener yet on session \(sessionID.prefix(8))...; oldest held message dropped")
            }
            undelivered.append(message)
            return
        }
        for continuation in subscribers.values {
            continuation.yield(message)
        }
    }

    func finishLocally() {
        guard !isClosed else { return }
        isClosed = true
        clearResponderHooks()
        undelivered.removeAll()
        for continuation in subscribers.values {
            continuation.finish()
        }
        subscribers.removeAll()
    }

    // MARK: - Logging (never message contents)

    /// Tests capture the log lines here instead of stderr.
    nonisolated(unsafe) static var logSink: (@Sendable (String) -> Void)?

    private static func log(_ line: String) {
        if let sink = logSink { sink(line); return }
        FileHandle.standardError.write(Data("[WAN] \(line)\n".utf8))
    }

    /// The kind of a decoding error, without the values or paths it may quote.
    static func errorKind(_ error: Error) -> String {
        if let decoding = error as? DecodingError {
            switch decoding {
            case .typeMismatch: return "DecodingError.typeMismatch"
            case .valueNotFound: return "DecodingError.valueNotFound"
            case .keyNotFound: return "DecodingError.keyNotFound"
            case .dataCorrupted: return "DecodingError.dataCorrupted"
            @unknown default: return "DecodingError"
            }
        }
        return String(describing: type(of: error))
    }

    private static func caseName(_ message: ClusterMessage) -> String {
        switch message {
        case .audioHello: return "audioHello"
        case .audioRequest: return "audioRequest"
        case .audioResult: return "audioResult"
        case .audioError: return "audioError"
        case .audioCancel: return "audioCancel"
        default: return "message"
        }
    }
}
