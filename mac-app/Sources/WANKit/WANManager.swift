import Foundation
import Network
import SharedTypes
import HardwareProfile
import ClusterKit

// MARK: - WAN State (for UI)

public struct WANState: Sendable {
    public var isEnabled: Bool
    public var connectedPeers: [WANPeerSummary]
    public var discoveredPeers: [WANPeerInfo]
    public var relayStatus: RelayStatus
    public var publicEndpoint: NATMapping?
    public var natType: NATType
    public var discoveredPeerCount: Int
    /// Diagnostic log of the last enable() attempt — each step's result.
    public var diagnostics: [String]

    public init(
        isEnabled: Bool = false,
        connectedPeers: [WANPeerSummary] = [],
        discoveredPeers: [WANPeerInfo] = [],
        relayStatus: RelayStatus = .disconnected,
        publicEndpoint: NATMapping? = nil,
        natType: NATType = .unknown,
        discoveredPeerCount: Int = 0,
        diagnostics: [String] = []
    ) {
        self.isEnabled = isEnabled
        self.connectedPeers = connectedPeers
        self.discoveredPeers = discoveredPeers
        self.relayStatus = relayStatus
        self.publicEndpoint = publicEndpoint
        self.natType = natType
        self.discoveredPeerCount = discoveredPeerCount
        self.diagnostics = diagnostics
    }

    /// Human-readable summary of connection health.
    public var statusSummary: String {
        if !isEnabled { return "Disabled" }
        switch relayStatus {
        case .connected:
            if connectedPeers.isEmpty {
                return discoveredPeerCount > 0
                    ? "Relay connected, \(discoveredPeerCount) peers discovered (connecting...)"
                    : "Relay connected, waiting for peers"
            }
            return "Connected to \(connectedPeers.count) peer(s)"
        case .connecting:
            return "Connecting to relay..."
        case .reconnecting:
            return "Reconnecting to relay..."
        case .disconnected:
            return "Relay disconnected — peers cannot discover this node"
        }
    }
}

// MARK: - WAN Peer Summary (lightweight for UI)

public struct WANPeerSummary: Sendable, Identifiable {
    public var id: String  // nodeID
    public var displayName: String
    public var hardware: HardwareCapability
    public var connectionType: WANConnectionType
    public var loadedModels: [String]
    public var latencyMs: Double?
    public var lastSeen: Date

    public init(
        id: String,
        displayName: String,
        hardware: HardwareCapability,
        connectionType: WANConnectionType,
        loadedModels: [String] = [],
        latencyMs: Double? = nil,
        lastSeen: Date = Date()
    ) {
        self.id = id
        self.displayName = displayName
        self.hardware = hardware
        self.connectionType = connectionType
        self.loadedModels = loadedModels
        self.latencyMs = latencyMs
        self.lastSeen = lastSeen
    }
}

public enum WANConnectionType: String, Sendable {
    case direct     // Direct WireGuard P2P connection
    case relayed    // Via relay server
}

// MARK: - Connected WAN Peer (internal)

struct ConnectedWANPeer: Sendable {
    var connectionID: UUID = UUID()
    var peerInfo: WANPeerInfo
    var connection: WANTransportConnection
    var connectionType: WANConnectionType
    var lastHeartbeat: Date
    var latencyMs: Double?
    var consecutiveHeartbeatFailures: Int = 0

    /// Quality score (0-100) for routing decisions. Higher is better.
    var qualityScore: Double {
        var score: Double = 50

        // Latency: lower is better (0-30 points)
        if let latency = latencyMs {
            if latency < 50 { score += 30 }
            else if latency < 150 { score += 20 }
            else if latency < 500 { score += 10 }
        }

        // Connection type: direct is better (0-20 points)
        if connectionType == .direct { score += 20 }

        // RAM: more is better (0-20 points)
        let ram = peerInfo.capabilities.hardware.totalRAMGB
        if ram >= 64 { score += 20 }
        else if ram >= 32 { score += 15 }
        else if ram >= 16 { score += 10 }
        else if ram >= 8 { score += 5 }

        // Has models loaded (0-10 points)
        if !peerInfo.capabilities.loadedModels.isEmpty { score += 10 }

        // Freshness penalty
        let staleness = Date().timeIntervalSince(lastHeartbeat)
        if staleness > 60 { score -= 20 }
        else if staleness > 30 { score -= 10 }

        return max(0, min(100, score))
    }
}

// MARK: - WAN Manager

@Observable

/// Lock-protected string-keyed table. WANManager is @unchecked Sendable and
/// its peer tables are read and written from relay callbacks, heartbeat and
/// health-check tasks, discovery handlers, and PINExitClient's dial polling -
/// unsynchronized Dictionary access is memory-unsafe (observed as a
/// main-thread EXC_BAD_ACCESS at launch once the exit-route resume path added
/// a concurrent reader).
private final class LockedTable<Value>: @unchecked Sendable {
    private var storage: [String: Value] = [:]
    private let lock = NSLock()

    subscript(key: String) -> Value? {
        get {
            lock.lock()
            defer { lock.unlock() }
            return storage[key]
        }
        set {
            lock.lock()
            defer { lock.unlock() }
            if let newValue {
                storage[key] = newValue
            } else {
                storage.removeValue(forKey: key)
            }
        }
    }

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return storage.count
    }

    /// Atomically returns the existing value for `key`, or stores and returns
    /// `make()` when absent. `make` runs under the lock - keep it trivial.
    func value(forKey key: String, orMake make: () -> Value) -> (value: Value, inserted: Bool) {
        lock.lock()
        defer { lock.unlock() }
        if let existing = storage[key] { return (existing, false) }
        let made = make()
        storage[key] = made
        return (made, true)
    }

    var values: [Value] {
        lock.lock()
        defer { lock.unlock() }
        return Array(storage.values)
    }

    /// Consistent point-in-time copy for iteration (the loop body may safely
    /// mutate the table).
    var snapshot: [(String, Value)] {
        lock.lock()
        defer { lock.unlock() }
        return Array(storage)
    }

    @discardableResult
    func removeValue(forKey key: String) -> Value? {
        lock.lock()
        defer { lock.unlock() }
        return storage.removeValue(forKey: key)
    }

    func removeAll() {
        lock.lock()
        defer { lock.unlock() }
        storage.removeAll()
    }
}

public final class WANManager: @unchecked Sendable {
    // Public state
    public private(set) var state: WANState = WANState()
    public private(set) var isEnabled: Bool = false
    /// Diagnostic log from the last enable() call
    public private(set) var enableDiagnostics: [String] = []
    private var lastPublicEndpoint: NATMapping?
    private var lastNATType: NATType = .unknown

    // Configuration
    private var config: WANConfig?
    private var localDeviceInfo: DeviceInfo?
    /// PTN memberships for this node, broadcast via discovery capabilities.
    public var localPTNIDs: [PTNIdentifier] = []

    // Components
    private var relayClient: RelayClient?
    private var stunClient: STUNClient?
    private var discoveryService: WANDiscoveryService?
    private var natTraversal: NATTraversal?
    private var listener: NWListener?

    // Connections
    private let connectedPeers = LockedTable<ConnectedWANPeer>()  // nodeID -> peer
    private let lastKnownPeersByNodeID = LockedTable<WANPeerInfo>()

    // Tasks
    private var heartbeatTask: Task<Void, Never>?
    private var healthCheckTask: Task<Void, Never>?
    private var relayListenerTask: Task<Void, Never>?
    private var listenerTask: Task<Void, Never>?

    // Callbacks
    public var onInferenceRequest: ((InferenceRequestPayload, WANTransportConnection) async -> Void)?
    /// PIN-aware variant: also passes the requesting peer's node ID so the
    /// handler can map it to a private-network membership. When set, it is
    /// preferred over `onInferenceRequest`.
    public var onInferenceRequestFromPeer: ((InferenceRequestPayload, WANTransportConnection, String) async -> Void)?

    /// Actual UDP port the WAN listener is bound to (nil before start).
    public var listenPort: UInt16? {
        listener?.port?.rawValue
    }

    /// Hex X25519 key-agreement public key of this node's WAN identity —
    /// the static key peers authenticate on the PIN data plane.
    public var wgPublicKeyHex: String? {
        config?.identity.keyAgreementPublicKey.rawRepresentation
            .map { String(format: "%02x", $0) }.joined()
    }
    public var onPTNJoinRequest: ((PTNJoinRequestTransportPayload, WANTransportConnection) async -> Void)?

    /// PIN exit-node data plane: socksOpen/socksOpenResult/socksData/
    /// socksClose, forwarded untouched with the transport they arrived on.
    public var onSocksMessage: ((ClusterMessage, WANTransportConnection, String) async -> Void)?

    /// The loaded receiver for this supplier's elected audio profile.
    /// Guarded by `audioLock`: written from the loader task, read from the
    /// connection listeners.
    public var audioReceiver: AudioTranscribeReceiver? {
        audioLock.lock(); defer { audioLock.unlock() }
        return _audioReceiver
    }
    /// Fixed for the lifetime of this process. A nil election disables audio.
    public let audioProfile: AudioSupplierProfile?
    private let audioLock = NSLock()
    private var _audioReceiver: AudioTranscribeReceiver?
    private var localAudioCapabilities: [AudioCapabilityAdvert]? {
        guard let receiver = audioReceiver, receiver.isReady() else { return nil }
        return [receiver.profile.advert]
    }

    /// Hex X25519 static keys trusted to open an encrypted relay session and
    /// send audio jobs: the gateway's Noise key. Configuration, never code:
    /// `TEALE_RELAY_TRUSTED_WG_KEYS` (comma-separated) or the user default
    /// `teale.relay.trustedWGKeys`. Empty = no encrypted relay sessions are
    /// accepted, so no audio is served.
    public var trustedRelayStaticKeys: Set<String> {
        get { audioLock.lock(); defer { audioLock.unlock() }; return _trustedRelayStaticKeys }
        set { audioLock.lock(); _trustedRelayStaticKeys = newValue; audioLock.unlock() }
    }
    private var _trustedRelayStaticKeys: Set<String> = WANManager.configuredTrustedRelayKeys()

    public static func configuredTrustedRelayKeys(
        _ env: [String: String] = ProcessInfo.processInfo.environment,
        defaults: UserDefaults = .standard
    ) -> Set<String> {
        let raw = env["TEALE_RELAY_TRUSTED_WG_KEYS"] ?? defaults.string(forKey: "teale.relay.trustedWGKeys") ?? ""
        return Set(raw.split(whereSeparator: { $0 == "," || $0 == " " || $0 == "\n" })
            .map { $0.lowercased() }
            .filter { $0.count == 64 && $0.allSatisfy(\.isHexDigit) })
    }

    public init(audioProfile: AudioSupplierProfile? = .whisper) {
        self.audioProfile = audioProfile
    }

    // MARK: - Audio transcription

    /// Publish only the elected, ready profile in registration and heartbeats.
    /// Legacy Whisper can announce a late load. Qwen requires a fresh
    /// authenticated session with its exact first hello.
    public func setAudioReceiver(_ receiver: AudioTranscribeReceiver?) async {
        guard receiver == nil || receiver?.profile == audioProfile else { return }
        storeAudioReceiver(receiver)
        guard isEnabled else { return }
        do {
            try await discoveryService?.updateCapabilities(currentCapabilities())
        } catch {
            // Keep operating; the next heartbeat still carries the advert.
        }
        // A model that loads after sessions are up announces itself on each
        // authenticated relay session now.
        if receiver != nil, audioProfile == .whisper {
            for (_, peer) in connectedPeers.snapshot {
                guard case .relayed(let relayed) = peer.connection, await relayed.initiatorAuthenticated else { continue }
                do {
                    try await peer.connection.send(.audioHelloV1)
                    wanLog("Audio: sent audioHello to \(peer.peerInfo.nodeID.prefix(16))...")
                } catch {
                    wanLog("Audio: audioHello to \(peer.peerInfo.nodeID.prefix(16))... failed (\(type(of: error)))")
                }
            }
        }
    }

    /// Synchronous, so the lock is never held across an await.
    private func storeAudioReceiver(_ receiver: AudioTranscribeReceiver?) {
        audioLock.lock(); defer { audioLock.unlock() }
        _audioReceiver = receiver
    }

    /// The Mac authenticates the initiator of a relay Noise handshake: its
    /// static key must be one of `trustedRelayStaticKeys` (the gateway's).
    func isTrustedRelayInitiator(nodeID: String, staticKeyHex: String) -> Bool {
        trustedRelayStaticKeys.contains(staticKeyHex.lowercased())
    }

    /// Accept Noise handshakes the remote side starts on a relay session it
    /// opened (the gateway initiates). The first encrypted message is
    /// the exact audio hello when the selected runner is ready.
    func configureRelayResponder(_ connection: RelayPeerConnection) async {
        await connection.configureResponder(
            check: { [weak self] nodeID, remoteStatic in
                guard let self else { return false }
                let hex = remoteStatic.rawRepresentation.map { String(format: "%02x", $0) }.joined()
                return self.isTrustedRelayInitiator(nodeID: nodeID, staticKeyHex: hex)
            },
            firstEncryptedMessage: { [weak self] in
                guard let receiver = self?.audioReceiver, receiver.isReady() else { return nil }
                return ClusterMessage.audioHello(for: receiver.profile)
            }
        )
    }

    /// What this node advertises for audio right now (nil when not serving).
    public var advertisedAudioCapabilities: [AudioCapabilityAdvert]? { localAudioCapabilities }

    /// An audioRequest/audioCancel that arrived on `connection`. Served only
    /// on a relay session whose Noise handshake the trusted gateway started
    /// (RelayPeerConnection already refuses audio on the plaintext path);
    /// anything else gets audioError `not_authorized`. Replies go back on the
    /// same session.
    func handleAudioMessage(_ message: ClusterMessage, on connection: WANTransportConnection, fromPeer peerNodeID: String) async {
        // An invalid v2 id cannot be correlated. Never reflect an unbounded
        // client string in an error, including on an unauthorized session.
        if audioProfile == .qwenMandarin, case .audioRequest(let id, _, _, _) = message,
           !AudioTranscribeReceiver.isCanonicalRequestId(id, profile: .qwenMandarin) { return }
        var authorized = false
        if case .relayed(let relayed) = connection {
            authorized = await relayed.initiatorAuthenticated
            if audioProfile == .qwenMandarin {
                let offered = await relayed.offeredAudioModel
                let remoteKey = await relayed.remoteStaticKeyHex
                authorized = authorized && offered == AudioSupplierProfile.qwenMandarin.advert.model
                    && remoteKey.map(trustedRelayStaticKeys.contains) == true
            }
        }
        guard authorized else {
            wanLog("Audio: refused audio message from \(peerNodeID.prefix(16))... (not an authenticated gateway session)")
            if case .audioRequest(let requestId, _, _, _) = message {
                try? await connection.send(.audioError(requestId: requestId, code: AudioErrorCode.notAuthorized))
            }
            return
        }
        await handleAudioMessage(message, fromPeer: peerNodeID, connection: Self.audioConnectionKey(connection)) { reply in
            if self.audioProfile == .qwenMandarin, case .audioResult(let id, _, _) = reply {
                guard case .relayed(let relayed) = connection, let key = await relayed.remoteStaticKeyHex,
                      self.trustedRelayStaticKeys.contains(key) else {
                    try? await connection.send(.audioError(requestId: id, code: AudioErrorCode.notAuthorized))
                    return
                }
                guard self.audioReceiver?.isReady() == true else {
                    try? await connection.send(.audioError(requestId: id, code: AudioErrorCode.modelUnavailable))
                    return
                }
            }
            try? await connection.send(reply)
        }
    }

    /// Identifies one transport connection object (a relay session or a
    /// direct link) for the audio receiver's disconnect matching.
    static func audioConnectionKey(_ connection: WANTransportConnection) -> String {
        switch connection {
        case .direct(let c): return "\(ObjectIdentifier(c))"
        case .relayed(let c): return "\(ObjectIdentifier(c))"
        }
    }

    /// Route one audio message from a peer. Audio goes ONLY to the receiver.
    func handleAudioMessage(_ message: ClusterMessage, fromPeer peerNodeID: String, connection: String? = nil, reply: @escaping AudioTranscribeReceiver.Reply) async {
        if let receiver = audioReceiver {
            await receiver.handle(message, fromPeer: peerNodeID, connection: connection, reply: reply)
            return
        }
        // No receiver is installed.
        if case .audioRequest(let requestId, _, _, _) = message {
            FileHandle.standardError.write(Data("[Audio] requestId=\(UUID(uuidString: requestId) != nil ? requestId : "<invalid>") code=model_unavailable\n".utf8))
            await reply(.audioError(requestId: requestId, code: AudioErrorCode.modelUnavailable))
        }
    }

    // MARK: - Enable / Disable

    public func enable(config: WANConfig, localDeviceInfo: DeviceInfo) async throws {
        guard !isEnabled else { return }

        self.config = config
        self.localDeviceInfo = localDeviceInfo

        // Create components
        let relay = RelayClient(config: config)
        let stun = STUNClient(stunServers: config.stunServerURLs)
        let discovery = WANDiscoveryService(relayClient: relay, config: config)
        let nat = NATTraversal(
            stunClient: stun,
            relayClient: relay,
            identity: config.identity,
            timeoutSeconds: config.connectionTimeoutSeconds
        )

        self.relayClient = relay
        self.stunClient = stun
        self.discoveryService = discovery
        self.natTraversal = nat

        // Re-latch state.relayStatus on relay socket loss/recovery. Without
        // this, a reconnect only re-registers discovery and the snapshot
        // serves the stale status indefinitely (wallet/earning views then
        // wrongly report relayConnected/earningEligible as false).
        _ = await relay.addStatusHandler { [weak self] in
            self?.updateState()
        }

        await discovery.setCallbacks(
            onPeerDiscovered: { [weak self] peer in
                Task {
                    await self?.handleDiscoveredPeer(peer)
                    await self?.refreshStateSnapshot()
                }
            },
            onPeerLeft: { [weak self] _ in
                Task { await self?.refreshStateSnapshot() }
            }
        )

        // Mark as enabled early so the UI updates
        await MainActor.run {
            self.isEnabled = true
        }
        var diag: [String] = []

        wanLog("Node ID: \(config.identity.nodeID)")
        wanLog("WG Public Key: \(config.identity.wgPublicKeyHex)")

        // Step 1: Connect to relay
        do {
            wanLog("Connecting to relay \(config.relayServerURLs.first?.absoluteString ?? "?")...")
            try await relay.connect()
            // Socket resumed only - liveness latches on the first inbound
            // frame (relayStatus reads .reconnecting until then, #209).
            let msg = "Relay: socket up, awaiting first frame"
            wanLog(msg)
            diag.append(msg)
        } catch {
            let msg = "Relay: FAILED — \(error.localizedDescription)"
            wanLog(msg)
            diag.append(msg)
        }

        // Step 2: STUN — discover public endpoint
        let mapping: NATMapping?
        do {
            wanLog("STUN: discovering public endpoint...")
            mapping = try await stun.discoverMapping()
            let msg = "STUN: \(mapping!.publicIP):\(mapping!.publicPort)"
            wanLog(msg)
            diag.append(msg)
        } catch {
            mapping = nil
            let msg = "STUN: FAILED — \(error.localizedDescription)"
            wanLog(msg)
            diag.append(msg)
        }

        // Step 3: NAT type detection
        let natType: NATType
        do {
            natType = try await stun.detectNATType()
            let msg = "NAT type: \(natType.rawValue)"
            wanLog(msg)
            diag.append(msg)
        } catch {
            natType = .unknown
            let msg = "NAT type: detection failed — \(error.localizedDescription)"
            wanLog(msg)
            diag.append(msg)
        }

        // Step 4: UDP listener for incoming WireGuard connections
        do {
            let udpListener = try WireGuardTransport.createListener(
                port: mapping.map { $0.publicPort } ?? 0,
                identity: config.identity
            )
            self.listener = udpListener
            startUDPListener(udpListener)
            let msg = "UDP listener: ready on port \(mapping?.publicPort ?? 0)"
            wanLog(msg)
            diag.append(msg)
        } catch {
            let msg = "UDP listener: FAILED — \(error.localizedDescription)"
            wanLog(msg)
            diag.append(msg)
        }

        // Step 5: Register with relay and start discovery
        let capabilities = currentCapabilities()
        do {
            try await discovery.start(capabilities: capabilities)
            let msg = "Discovery: registered with relay"
            wanLog(msg)
            diag.append(msg)
        } catch {
            let msg = "Discovery: registration FAILED — \(error.localizedDescription)"
            wanLog(msg)
            diag.append(msg)
        }

        // Check relay health endpoint for peer count
        await logRelayHealth(diag: &diag)

        // Start relay message listener for offers/answers
        startRelayListener()

        // Start heartbeat and health check loops
        startHeartbeatLoop()
        startHealthCheckLoop()

        await MainActor.run {
            self.enableDiagnostics = diag
        }
        updateState(mapping: mapping, natType: natType)
    }

    public func disable() async {
        guard isEnabled else { return }
        await MainActor.run {
            self.isEnabled = false
        }

        // Cancel all tasks
        heartbeatTask?.cancel()
        healthCheckTask?.cancel()
        relayListenerTask?.cancel()
        listenerTask?.cancel()

        // Disconnect all peers
        for (_, peer) in connectedPeers.snapshot {
            await peer.connection.cancel()
        }
        connectedPeers.removeAll()

        // Stop components
        await discoveryService?.stop()
        await relayClient?.disconnect()
        listener?.cancel()

        // Clear references
        relayClient = nil
        stunClient = nil
        discoveryService = nil
        natTraversal = nil
        listener = nil

        updateState(mapping: nil, natType: .unknown)
    }

    // MARK: - Peer Connection

    /// Connect to a discovered WAN peer
    public func connectToPeer(_ peerInfo: WANPeerInfo) async throws {
        guard let nat = natTraversal, let config = config else {
            throw WANError.peerConnectionFailed("WAN not enabled")
        }
        lastKnownPeersByNodeID[peerInfo.nodeID] = peerInfo

        // Check if already connected
        guard connectedPeers[peerInfo.nodeID] == nil else { return }

        // Check peer limit
        guard connectedPeers.count < config.maxWANPeers else {
            throw WANError.peerConnectionFailed("Maximum WAN peer limit reached")
        }

        let sessionID = UUID().uuidString
        let result = try await nat.connectToPeer(peerInfo: peerInfo, sessionID: sessionID)

        switch result {
        case .direct(let connection):
            let connected = ConnectedWANPeer(
                peerInfo: peerInfo,
                connection: connection,
                connectionType: .direct,
                lastHeartbeat: Date()
            )
            connectedPeers[peerInfo.nodeID] = connected
            startListening(to: connected)

        case .relayed(let connection):
            let connected = ConnectedWANPeer(
                peerInfo: peerInfo,
                connection: connection,
                connectionType: .relayed,
                lastHeartbeat: Date()
            )
            connectedPeers[peerInfo.nodeID] = connected
            startListening(to: connected)

        case .failed(let error):
            throw error
        }

        updateState()
    }

    /// Disconnect from a WAN peer
    public func disconnectPeer(_ nodeID: String) async {
        if let peer = connectedPeers.removeValue(forKey: nodeID) {
            await peer.connection.cancel()
        }
        updateState()
    }

    /// Connect to a discovered peer by node ID.
    public func connectToPeer(nodeID: String) async throws {
        guard let peerInfo = await discoveryService?.peer(byNodeID: nodeID) ?? lastKnownPeersByNodeID[nodeID] else {
            throw WANError.peerConnectionFailed("Peer \(nodeID) is no longer discoverable")
        }
        try await connectToPeer(peerInfo)
    }

    /// Get all connected peers
    public var connectedPeerSummaries: [WANPeerSummary] {
        connectedPeers.values.map { peer in
            WANPeerSummary(
                id: peer.peerInfo.nodeID,
                displayName: peer.peerInfo.displayName,
                hardware: peer.peerInfo.capabilities.hardware,
                connectionType: peer.connectionType,
                loadedModels: peer.peerInfo.capabilities.loadedModels,
                latencyMs: peer.latencyMs,
                lastSeen: peer.lastHeartbeat
            )
        }
    }

    /// Get all discovered peers (including not-yet-connected)
    public func discoveredPeers() async -> [WANPeerInfo] {
        await discoveryService?.peers ?? []
    }

    /// Find connected peer with a specific model loaded
    func connectedPeer(withModel modelID: String) -> ConnectedWANPeer? {
        connectedPeers.values.first { $0.peerInfo.hasModel(modelID) }
    }

    func connectedPeerForInference(preferredModel modelID: String?, groupID: String? = nil, ptnID: String? = nil) -> ConnectedWANPeer? {
        let peerSummary = connectedPeers.values.map { "\($0.peerInfo.displayName): models=\($0.peerInfo.capabilities.loadedModels)" }
        FileHandle.standardError.write(Data("[WAN] connectedPeerForInference: \(connectedPeers.count) peers, preferredModel=\(modelID ?? "nil") ptnID=\(ptnID ?? "nil") peers=[\(peerSummary.joined(separator: ", "))]\n".utf8))

        // PTN-first routing: prefer peers that share a PTN membership
        let effectivePTNID = ptnID ?? groupID
        if let ptnID = effectivePTNID {
            let ptnPeers = connectedPeers.values.filter { peer in
                // Check ptnIDs array first, fall back to organizationID for backward compat
                if let peerPTNs = peer.peerInfo.capabilities.ptnIDs {
                    return peerPTNs.contains { $0.ptnID == ptnID }
                }
                return peer.peerInfo.organizationID == ptnID
            }
            let ptnMatch: ConnectedWANPeer?
            if let modelID {
                ptnMatch = ptnPeers.first { $0.peerInfo.hasModel(modelID) }
            } else {
                ptnMatch = ptnPeers
                    .filter { !$0.peerInfo.capabilities.loadedModels.isEmpty }
                    .sorted { lhs, rhs in
                        if lhs.latencyMs != rhs.latencyMs {
                            return (lhs.latencyMs ?? .infinity) < (rhs.latencyMs ?? .infinity)
                        }
                        return lhs.peerInfo.capabilities.hardware.totalRAMGB > rhs.peerInfo.capabilities.hardware.totalRAMGB
                    }
                    .first
            }
            if let peer = ptnMatch { return peer }
        }

        // Fall back to any peer
        if let modelID {
            return connectedPeer(withModel: modelID)
        }

        return connectedPeers.values
            .filter { !$0.peerInfo.capabilities.loadedModels.isEmpty }
            .sorted { lhs, rhs in
                if lhs.latencyMs != rhs.latencyMs {
                    return (lhs.latencyMs ?? .infinity) < (rhs.latencyMs ?? .infinity)
                }
                return lhs.peerInfo.capabilities.hardware.totalRAMGB > rhs.peerInfo.capabilities.hardware.totalRAMGB
            }
            .first
    }

    /// Check if any connected peer has a given model
    public func hasConnectedPeer(withModel modelID: String) -> Bool {
        connectedPeers.values.contains { $0.peerInfo.hasModel(modelID) }
    }

    /// Get a connected peer's transport connection by node ID.
    public func connectedPeers(byNodeID nodeID: String) -> WANTransportConnection? {
        connectedPeers[nodeID]?.connection
    }

    /// Get the best transport connection for a connected peer with the given model
    public func connectionForPeer(withModel modelID: String) -> WANTransportConnection? {
        connectedPeers.values
            .filter { $0.peerInfo.hasModel(modelID) }
            .sorted { $0.qualityScore > $1.qualityScore }
            .first?.connection
    }

    /// Get any available connected peer's connection (best quality first)
    public func anyAvailableConnection() -> WANTransportConnection? {
        connectedPeers.values
            .filter { $0.peerInfo.capabilities.isAvailable }
            .sorted { $0.qualityScore > $1.qualityScore }
            .first?.connection
    }

    /// Get all available connections for failover (ordered by quality score, best first)
    public func allAvailableConnections() -> [WANTransportConnection] {
        connectedPeers.values
            .filter { $0.peerInfo.capabilities.isAvailable }
            .sorted { $0.qualityScore > $1.qualityScore }
            .map(\.connection)
    }

    /// Force a relay re-registration and peer discovery refresh.
    public func refreshDiscovery() async throws {
        guard isEnabled else { return }
        let capabilities = currentCapabilities()
        try await discoveryService?.updateCapabilities(capabilities)
        try await discoveryService?.refresh()
        updateState()
    }

    /// Update the relay/discovery view of which models this node currently has loaded.
    public func updateLocalLoadedModels(_ loadedModels: [String]) async {
        guard isEnabled else { return }

        localDeviceInfo?.loadedModels = loadedModels

        do {
            try await discoveryService?.updateCapabilities(currentCapabilities())
        } catch {
            // Keep operating with the last advertised capabilities if the relay refresh fails.
        }
    }

    // MARK: - Message Handling

    /// One listener loop per (node, connection object). The crossed
    /// relay-fallback dial (offer handler + incoming relayOpen sharing one
    /// sessionID) can register the same connection twice; WAN transport
    /// connections broadcast to every subscriber, so a second loop would
    /// double-dispatch every inbound message.
    private var listeningConnections = LockedTable<ObjectIdentifier>()

    /// - Parameter messages: a subscription made before the session could
    ///   carry traffic (a gateway session subscribes before its handshake can
    ///   send audioHello); nil subscribes here.
    private func startListening(to peer: ConnectedWANPeer, messages subscribed: AsyncStream<ClusterMessage>? = nil) {
        let objectID: ObjectIdentifier
        switch peer.connection {
        case .direct(let connection): objectID = ObjectIdentifier(connection)
        case .relayed(let connection): objectID = ObjectIdentifier(connection)
        }
        let nodeID = peer.peerInfo.nodeID
        let (marked, inserted) = listeningConnections.value(forKey: nodeID) { objectID }
        if !inserted {
            // A listener is already recorded for this node. Same connection
            // object: it is already listening - skip. Different object: the
            // old loop exits when its (cancelled) connection's stream ends.
            guard marked != objectID else { return }
            listeningConnections[nodeID] = objectID
        }
        Task { [weak self] in
            let messages: AsyncStream<ClusterMessage>
            if let subscribed {
                messages = subscribed
            } else {
                messages = await peer.connection.incomingMessages
            }
            for await message in messages {
                guard let self else { return }
                await self.handleMessage(message, from: peer)
            }
            // Connection ended — attempt reconnect after a delay
            guard let self else { return }
            // Stop the audio job that came on this connection: no one is left
            // to answer.
            await self.audioReceiver?.peerDisconnected(nodeID, connection: Self.audioConnectionKey(peer.connection))
            if self.listeningConnections[nodeID] == objectID {
                self.listeningConnections[nodeID] = nil
            }
            guard self.connectedPeers[nodeID]?.connectionID == peer.connectionID else { return }
            self.lastKnownPeersByNodeID[nodeID] = peer.peerInfo
            self.connectedPeers.removeValue(forKey: nodeID)
            self.updateState()

            // Try to reconnect if WAN is still enabled
            guard self.isEnabled else { return }
            self.attemptReconnect(nodeID: nodeID)
        }
    }

    /// Tracks which peers are being reconnected to prevent duplicate attempts.
    private var reconnectingNodeIDs: Set<String> = []

    private func attemptReconnect(nodeID: String, maxAttempts: Int = 20) {
        // Prevent duplicate reconnect tasks for the same peer
        guard !reconnectingNodeIDs.contains(nodeID) else { return }
        reconnectingNodeIDs.insert(nodeID)

        Task { [weak self] in
            defer { self?.reconnectingNodeIDs.remove(nodeID) }

            var delay: TimeInterval = 3
            for attempt in 1...maxAttempts {
                guard let self else { return }
                guard self.isEnabled, self.connectedPeers[nodeID] == nil else { return }

                self.wanLog("Reconnect attempt \(attempt)/\(maxAttempts) for \(nodeID.prefix(16))... (delay: \(delay)s)")
                try? await Task.sleep(nanoseconds: UInt64(delay) * 1_000_000_000)
                guard self.isEnabled, self.connectedPeers[nodeID] == nil else { return }

                if let peerInfo = await self.discoveryService?.peer(byNodeID: nodeID) ?? self.lastKnownPeersByNodeID[nodeID] {
                    // Use tiebreaker: only the higher nodeID initiates to avoid both sides racing
                    if let config = self.config, config.identity.nodeID < peerInfo.nodeID {
                        self.wanLog("Reconnect: \(peerInfo.displayName) has higher nodeID, waiting for them to initiate")
                        // Still retry — if the other side doesn't initiate within backoff, we try
                    }

                    do {
                        try await self.connectToPeer(peerInfo)
                        self.wanLog("Reconnected to \(peerInfo.displayName) on attempt \(attempt)")
                        return
                    } catch {
                        self.wanLog("Reconnect attempt \(attempt) failed for \(peerInfo.displayName): \(error.localizedDescription)")
                    }
                } else {
                    if attempt == 1 || attempt % 4 == 0 {
                        self.wanLog("Reconnect attempt \(attempt): peer \(nodeID.prefix(16))... not in discovery, refreshing")
                        try? await self.discoveryService?.refresh()
                    } else {
                        self.wanLog("Reconnect attempt \(attempt): peer \(nodeID.prefix(16))... not in discovery, waiting")
                    }
                }

                delay = min(delay * 1.5, 30)
            }
            self?.wanLog("All reconnect attempts exhausted for \(nodeID.prefix(16))...")
        }
    }

    private func handleMessage(_ message: ClusterMessage, from peer: ConnectedWANPeer) async {
        switch message {
        case .heartbeat(let payload):
            connectedPeers[peer.peerInfo.nodeID]?.lastHeartbeat = Date()
            connectedPeers[peer.peerInfo.nodeID]?.peerInfo.capabilities.loadedModels = payload.loadedModels
            if let updatedPeer = connectedPeers[peer.peerInfo.nodeID]?.peerInfo {
                lastKnownPeersByNodeID[peer.peerInfo.nodeID] = updatedPeer
            }
            FileHandle.standardError.write(Data("[WAN] Heartbeat from \(peer.peerInfo.displayName): loadedModels=\(payload.loadedModels)\n".utf8))

            // Send ack
            let ack = HeartbeatPayload(
                deviceID: localDeviceInfo?.id ?? UUID(),
                timestamp: Date()
            )
            try? await peer.connection.send(.heartbeatAck(ack))
            updateState()

        case .heartbeatAck:
            connectedPeers[peer.peerInfo.nodeID]?.lastHeartbeat = Date()

        case .inferenceRequest(let payload):
            if let handler = onInferenceRequestFromPeer {
                await handler(payload, peer.connection, peer.peerInfo.nodeID)
            } else {
                await onInferenceRequest?(payload, peer.connection)
            }

        case .inferenceChunk, .inferenceComplete, .inferenceError:
            // Handled by WANProvider
            break

        case .socksOpen, .socksOpenResult, .socksData, .socksClose:
            await onSocksMessage?(message, peer.connection, peer.peerInfo.nodeID)

        case .ptnJoinRequest(let payload):
            await onPTNJoinRequest?(payload, peer.connection)

        case .ptnJoinResponse:
            // Handled by the joiner's PTNManager
            break

        case .audioRequest, .audioCancel:
            await handleAudioMessage(message, on: peer.connection, fromPeer: peer.peerInfo.nodeID)

        case .audioHello, .audioResult, .audioError:
            // Hello and replies travel to the requester; this node only serves.
            break

        default:
            break
        }
    }

    /// Peers known to be reachable on LAN (set by AppState when cluster is enabled).
    /// WAN auto-connect skips these to prefer the faster LAN path.
    public var lanPeerNodeIDs: Set<String> = []

    private func handleDiscoveredPeer(_ peer: WANPeerInfo) async {
        wanLog("Discovered peer: \(peer.displayName) nodeID=\(peer.nodeID.prefix(16))... wgKey=\(peer.wgPublicKey?.prefix(16) ?? "nil") models=\(peer.capabilities.loadedModels) available=\(peer.capabilities.isAvailable)")
        lastKnownPeersByNodeID[peer.nodeID] = peer
        guard let config else { wanLog("  -> skip: no config"); return }
        guard peer.nodeID != config.identity.nodeID else { wanLog("  -> skip: self"); return }
        if let existing = connectedPeers[peer.nodeID] {
            let staleness = Date().timeIntervalSince(existing.lastHeartbeat)
            if staleness < 60 {
                // Update peer info if it was a placeholder from a race condition
                // (connection arrived before discovery response)
                let hasPlaceholderName = existing.peerInfo.displayName == "Unknown Peer"
                let hasPlaceholderHardware = existing.peerInfo.capabilities.hardware.totalRAMGB == 0
                if hasPlaceholderName || hasPlaceholderHardware {
                    wanLog("  -> updating placeholder peer info for \(peer.displayName)")
                    connectedPeers[peer.nodeID]?.peerInfo.displayName = peer.displayName
                    connectedPeers[peer.nodeID]?.peerInfo.capabilities.hardware = peer.capabilities.hardware
                    connectedPeers[peer.nodeID]?.peerInfo.capabilities.isAvailable = peer.capabilities.isAvailable
                    connectedPeers[peer.nodeID]?.peerInfo.wgPublicKey = peer.wgPublicKey
                    connectedPeers[peer.nodeID]?.peerInfo.organizationID = peer.organizationID
                    updateState()
                } else {
                    wanLog("  -> skip: already connected (heartbeat \(Int(staleness))s ago)")
                }
                return
            }
            wanLog("  -> existing connection stale (\(Int(staleness))s), replacing")
            await existing.connection.cancel()
            connectedPeers.removeValue(forKey: peer.nodeID)
        }
        guard peer.wgPublicKey != nil else { wanLog("  -> skip: no wgPublicKey"); return }
        guard peer.capabilities.isAvailable else { wanLog("  -> skip: not available"); return }
        guard !lanPeerNodeIDs.contains(peer.nodeID) else { wanLog("  -> skip: on LAN"); return }

        // Tiebreaker: only the node with the higher nodeID initiates the connection.
        // This prevents simultaneous offers where both nodes send offers and neither
        // listens for answers, causing mutual timeouts.
        guard config.identity.nodeID > peer.nodeID else {
            wanLog("  -> waiting for \(peer.displayName) to initiate (lower nodeID)")
            return
        }

        wanLog("  -> connecting to \(peer.displayName)...")
        do {
            try await connectToPeer(peer)
            wanLog("  -> connected to \(peer.displayName)!")
        } catch {
            wanLog("  -> connection failed: \(error.localizedDescription)")
        }
    }

    // MARK: - Relay Listener (handles incoming offers)

    private func startRelayListener() {
        relayListenerTask = Task { [weak self] in
            // Re-subscribe in a loop: when the WebSocket reconnects,
            // the old stream ends (continuations are cleared) and we
            // need a fresh subscription.
            while !Task.isCancelled {
                guard let self = self, let relay = self.relayClient else { return }
                let messages = await relay.incomingMessages

                for await message in messages {
                    guard !Task.isCancelled else { break }

                    switch message {
                    case .offer(let offer):
                        self.wanLog("Received incoming offer from \(offer.fromNodeID.prefix(16))...")
                        // Don't block the listener — offer handling involves long timeouts
                        Task { await self.handleIncomingOffer(offer) }
                    case .relayOpen(let payload):
                        self.wanLog("Received relay open from \(payload.fromNodeID.prefix(16))...")
                        await self.handleIncomingRelayOpen(payload)
                    default:
                        break
                    }
                }
                // Stream ended (WebSocket reconnected) — re-subscribe
                FileHandle.standardError.write(Data("[WAN] Relay listener stream ended, re-subscribing...\n".utf8))
                try? await Task.sleep(for: .milliseconds(500))
            }
        }
    }

    private func handleIncomingOffer(_ offer: RelayMessage.OfferPayload) async {
        guard let nat = natTraversal, let config = config else { return }
        guard connectedPeers.count < config.maxWANPeers else { return }
        guard connectedPeers[offer.fromNodeID] == nil else { return }
        let peerInfo = await discoveryService?.peers.first(where: { $0.nodeID == offer.fromNodeID })
            ?? lastKnownPeersByNodeID[offer.fromNodeID]
            ?? WANPeerInfo.unknown(nodeID: offer.fromNodeID)
        do {
            // Try direct P2P first
            let connection = try await nat.handleIncomingOffer(offer: offer)
            let connected = ConnectedWANPeer(
                peerInfo: peerInfo,
                connection: .direct(connection),
                connectionType: .direct,
                lastHeartbeat: Date()
            )
            connectedPeers[offer.fromNodeID] = connected
            startListening(to: connected)
        } catch {
            // Direct P2P failed — fall back to relay
            FileHandle.standardError.write(Data("[WAN] Direct connection from \(offer.fromNodeID.prefix(16)) failed: \(error). Trying relay fallback...\n".utf8))
            do {
                let relayConn = try await relayClient!.openRelayedSession(
                    toNodeID: offer.fromNodeID,
                    sessionID: offer.sessionID,
                    timeoutSeconds: config.connectionTimeoutSeconds
                )
                let connected = ConnectedWANPeer(
                    peerInfo: peerInfo,
                    connection: .relayed(relayConn),
                    connectionType: .relayed,
                    lastHeartbeat: Date()
                )
                connectedPeers[offer.fromNodeID] = connected
                startListening(to: connected)
                FileHandle.standardError.write(Data("[WAN] Relay fallback succeeded for \(offer.fromNodeID.prefix(16))!\n".utf8))
            } catch {
                FileHandle.standardError.write(Data("[WAN] Relay fallback also failed for \(offer.fromNodeID.prefix(16)): \(error)\n".utf8))
            }
        }
        updateState()
    }

    private func handleIncomingRelayOpen(_ payload: RelayMessage.RelaySessionPayload) async {
        // Gateway relay sessions are opened per request. If a prior relayed
        // session is still recorded for the same node, replace it so the new
        // request gets a relayReady instead of timing out behind stale state.
        if let existing = connectedPeers[payload.fromNodeID] {
            // Resume, not a new dial: RelayClient.resumeRelaySessions re-sends
            // relayOpen with the SAME sessionID after the far side's relay
            // WebSocket reconnects. Cancelling the existing connection here
            // kills every in-flight stream on it (exit-lane EgressStreams,
            // heartbeat transport) while the far side keeps its own connection
            // object - the lane then dies one-way: our sends throw
            // peerDisconnected into a swallowed try?, heartbeats fail 3x, and
            // we drop the peer. Accept idempotently instead: relayConnection()
            // returns the existing object, relayReady is re-sent, and the
            // session (and its streams) survive the flap.
            if case .relayed(let relayConn) = existing.connection,
               relayConn.sessionID == payload.sessionID,
               await !relayConn.isClosed {
                do {
                    let connection = try await relayClient!.acceptRelayedSession(
                        fromNodeID: payload.fromNodeID,
                        sessionID: payload.sessionID
                    )
                    if connection === relayConn {
                        // True duplicate/resume: RelayClient still holds the
                        // same connection object. Keep it only while the lane
                        // provably carries inbound traffic: lastHeartbeat is
                        // fed by the peer's 15s heartbeats, so a stale value
                        // means the return direction of this lane is dead
                        // (the half-duplex wedge from the exit-node
                        // blackhole). Keeping a wedged session immortalizes
                        // it - close it so the peer redials with a fresh
                        // sessionID and Noise handshake.
                        let staleness = Date().timeIntervalSince(existing.lastHeartbeat)
                        if staleness < 60 {
                            // Do NOT refresh lastHeartbeat here: a relayOpen
                            // is relay-level traffic, not session traffic -
                            // refreshing would mask a demux-dead session
                            // (relayData undeliverable) behind healthy-
                            // looking resume churn.
                            wanLog("Duplicate relayOpen for live relay session \(payload.sessionID.prefix(8)) from \(payload.fromNodeID.prefix(16))...; re-acking, keeping existing connection")
                            return
                        }
                        wanLog("Duplicate relayOpen for STALE relay session \(payload.sessionID.prefix(8)) from \(payload.fromNodeID.prefix(16))... (no inbound for \(Int(staleness))s); closing so the peer redials fresh")
                        await relayConn.cancel()
                        connectedPeers.removeValue(forKey: payload.fromNodeID)
                        updateState()
                        return
                    }
                    // RelayClient recreated the connection object under the
                    // same sessionID (local suspend window). The new object
                    // has NO Noise session while the far side keeps the old
                    // keys - re-pointing to it desyncs encryption
                    // permanently. The session is unrecoverable: close it
                    // both ways and let the far side redial with a fresh
                    // sessionID and handshake. finishLocally the old object
                    // first so a pending resumeRelaySessions skips it.
                    wanLog("relayOpen for session \(payload.sessionID.prefix(8)) from \(payload.fromNodeID.prefix(16))... arrived after local suspend; Noise keys unrecoverable, closing session for fresh redial")
                    await relayConn.finishLocally()
                    await relayClient!.closeRelayedSession(
                        sessionID: payload.sessionID,
                        toNodeID: payload.fromNodeID,
                        notifyRemote: true
                    )
                    connectedPeers.removeValue(forKey: payload.fromNodeID)
                    updateState()
                    return
                } catch {
                    FileHandle.standardError.write(Data("[WAN] Failed to re-ack relayOpen from \(payload.fromNodeID.prefix(16)): \(error)\n".utf8))
                    return
                }
            }
            let staleness = Date().timeIntervalSince(existing.lastHeartbeat)
            if existing.connectionType == .direct && staleness < 10 && !reconnectingNodeIDs.contains(payload.fromNodeID) {
                wanLog("Ignoring relayOpen from \(payload.fromNodeID.prefix(16))...; healthy direct connection exists")
                return
            }
            wanLog("Replacing existing \(existing.connectionType.rawValue) session for \(payload.fromNodeID.prefix(16))... with relay session \(payload.sessionID.prefix(8))")
            lastKnownPeersByNodeID[payload.fromNodeID] = existing.peerInfo
            await existing.connection.cancel()
            connectedPeers.removeValue(forKey: payload.fromNodeID)
        }

        do {
            let connection = try await relayClient!.acceptRelayedSession(
                fromNodeID: payload.fromNodeID,
                sessionID: payload.sessionID
            )
            // Subscribe the listener FIRST: the responder can send audioHello
            // as soon as it is configured, and the gateway's first request may
            // follow at once.
            let messages = await connection.incomingMessages
            // The far side (the gateway) may start a Noise handshake on this
            // session: authenticate it, reply, then announce audio.
            await configureRelayResponder(connection)
            let peerInfo = await discoveryService?.peers.first(where: { $0.nodeID == payload.fromNodeID })
                ?? lastKnownPeersByNodeID[payload.fromNodeID]
                ?? WANPeerInfo.unknown(nodeID: payload.fromNodeID)
            lastKnownPeersByNodeID[payload.fromNodeID] = peerInfo
            reconnectingNodeIDs.remove(payload.fromNodeID)
            let connected = ConnectedWANPeer(
                peerInfo: peerInfo,
                connection: .relayed(connection),
                connectionType: .relayed,
                lastHeartbeat: Date()
            )
            connectedPeers[payload.fromNodeID] = connected
            startListening(to: connected, messages: messages)
            updateState()
        } catch {
            FileHandle.standardError.write(Data("[WAN] Failed to accept relayOpen from \(payload.fromNodeID.prefix(16)): \(error)\n".utf8))
        }
    }

    // MARK: - UDP Listener

    private func startUDPListener(_ listener: NWListener) {
        listenerTask = Task { [weak self] in
            listener.newConnectionHandler = { [weak self] connection in
                Task { await self?.handleIncomingWireGuardConnection(connection) }
            }
            listener.start(queue: .global(qos: .userInitiated))
        }
    }

    private func handleIncomingWireGuardConnection(_ nwConnection: NWConnection) async {
        guard let config = config else { return }
        guard connectedPeers.count < config.maxWANPeers else {
            nwConnection.cancel()
            return
        }

        // Create a responder connection — remote identity is unknown until the Noise
        // handshake completes, at which point the initiator's static public key is revealed.
        let peerConn = WireGuardPeerConnection(
            connection: nwConnection,
            localIdentity: config.identity
        )

        await peerConn.start()

        let isReady = await peerConn.isReady
        guard isReady else {
            await peerConn.cancel()
            return
        }

        // The handshake revealed the remote peer's WG public key.
        // Try to match it to a known peer from discovery.
        let revealedWGKeyHex: String? = await {
            guard let key = await peerConn.remoteWGPublicKeyRevealed else { return nil }
            return key.rawRepresentation.map { String(format: "%02x", $0) }.joined()
        }()

        guard let wgKeyHex = revealedWGKeyHex else {
            await peerConn.cancel()
            return
        }

        // Look up the peer by WG public key in the discovery service
        let discoveredPeers = await discoveryService?.peers ?? []
        let peerInfo = discoveredPeers.first { $0.wgPublicKey == wgKeyHex }
            ?? WANPeerInfo(
                nodeID: wgKeyHex,  // Use WG key hex as provisional nodeID
                publicKey: wgKeyHex,
                wgPublicKey: wgKeyHex,
                displayName: "Unknown Peer",
                capabilities: NodeCapabilities(
                    hardware: HardwareCapability(
                        chipFamily: .unknown,
                        chipName: "Unknown",
                        totalRAMGB: 0,
                        gpuCoreCount: 0,
                        memoryBandwidthGBs: 0,
                        tier: .tier4
                    )
                )
            )

        // Don't accept if already connected to this peer
        guard connectedPeers[peerInfo.nodeID] == nil else {
            await peerConn.cancel()
            return
        }

        let connected = ConnectedWANPeer(
            peerInfo: peerInfo,
            connection: .direct(peerConn),
            connectionType: .direct,
            lastHeartbeat: Date()
        )
        connectedPeers[peerInfo.nodeID] = connected
        startListening(to: connected)
        updateState()
    }

    // MARK: - Heartbeat Loop

    private func startHeartbeatLoop() {
        heartbeatTask = Task { [weak self] in
            while !Task.isCancelled {
                let interval = self?.config?.heartbeatIntervalSeconds ?? 15
                // See ClusterManager.startHeartbeatLoop: Task.sleep(for:)
                // crashes in swift_task_dealloc under Swift 6.3 on long-
                // running loops. This loop must stay alive to keep the
                // gateway's per-device "loaded" flag fresh; without it
                // the heartbeat-stale check strips supplier eligibility.
                try? await Task.sleep(nanoseconds: UInt64(interval) * 1_000_000_000)
                guard let self = self else { return }

                let heartbeat = HeartbeatPayload(
                    deviceID: self.localDeviceInfo?.id ?? UUID(),
                    timestamp: Date(),
                    loadedModels: self.localDeviceInfo?.loadedModels ?? [],
                    isGenerating: false,
                    audioCapabilities: self.localAudioCapabilities
                )

                for (nodeID, peer) in self.connectedPeers.snapshot {
                    do {
                        try await peer.connection.send(.heartbeat(heartbeat))
                        self.connectedPeers[nodeID]?.consecutiveHeartbeatFailures = 0
                    } catch {
                        let failures = (self.connectedPeers[nodeID]?.consecutiveHeartbeatFailures ?? 0) + 1
                        self.connectedPeers[nodeID]?.consecutiveHeartbeatFailures = failures
                        self.wanLog("Heartbeat send failed to \(peer.peerInfo.displayName) (\(failures) consecutive): \(error.localizedDescription)")

                        // Be more tolerant during relay reconnection — the relay may be
                        // re-establishing and heartbeat sends will fail temporarily.
                        let relayReconnecting = await self.relayClient?.relayStatus == .reconnecting
                        let maxFailures = relayReconnecting ? 12 : 3
                        if failures >= maxFailures {
                            self.wanLog("Dropping \(peer.peerInfo.displayName) after \(failures) consecutive heartbeat failures")
                            self.lastKnownPeersByNodeID[nodeID] = peer.peerInfo
                            await peer.connection.cancel()
                            self.connectedPeers.removeValue(forKey: nodeID)
                            self.attemptReconnect(nodeID: nodeID)
                        }
                    }
                }
            }
        }
    }

    // MARK: - Health Check Loop

    private func startHealthCheckLoop() {
        healthCheckTask = Task { [weak self] in
            while !Task.isCancelled {
                // See ClusterManager.startHeartbeatLoop for why we route
                // through Task.sleep(nanoseconds:) rather than the newer
                // Task.sleep(for:) — the latter crashes in swift_task_dealloc
                // under Swift 6.3 on long-running loops.
                try? await Task.sleep(nanoseconds: 30 * 1_000_000_000)
                guard let self = self else { return }

                let now = Date()
                var disconnected: [String] = []

                for (nodeID, peer) in self.connectedPeers.snapshot {
                    let secondsSinceHeartbeat = now.timeIntervalSince(peer.lastHeartbeat)
                    if secondsSinceHeartbeat > 90 {
                        // Peer is dead
                        await peer.connection.cancel()
                        disconnected.append(nodeID)
                    }
                }

                for nodeID in disconnected {
                    if let peer = self.connectedPeers[nodeID] {
                        self.lastKnownPeersByNodeID[nodeID] = peer.peerInfo
                    }
                    self.connectedPeers.removeValue(forKey: nodeID)
                    self.wanLog("Health check: pruned peer \(nodeID.prefix(16))..., attempting reconnect")
                    self.attemptReconnect(nodeID: nodeID)
                }

                if !disconnected.isEmpty {
                    self.updateState()
                }

                // Prune stale discovered peers
                await self.discoveryService?.pruneStale()
            }
        }
    }

    // MARK: - State Updates

    private func updateState() {
        updateState(mapping: lastPublicEndpoint, natType: lastNATType)
    }

    private func updateState(mapping: NATMapping?, natType: NATType) {
        lastPublicEndpoint = mapping
        lastNATType = natType
        let summaries = connectedPeerSummaries
        let connectedPeerIDs = Set(summaries.map(\.id))
        let enabled = isEnabled
        let diagnostics = enableDiagnostics

        // All @Observable state mutation must be serialized onto the main actor.
        // WAN callbacks arrive from background cooperative tasks and Network
        // queues; mutating `state` directly from there causes Observation/
        // refcount crashes while WANPeerInfo arrays are being replaced.
        Task { @MainActor [weak self] in
            guard let self = self else { return }
            let relayStatus = await self.relayClient?.relayStatus ?? .disconnected
            let allDiscoveredPeers = await self.discoveryService?.peers ?? []
            let discoveredPeers = allDiscoveredPeers
                .filter { !connectedPeerIDs.contains($0.nodeID) }
                .sorted { lhs, rhs in
                    lhs.displayName.localizedCaseInsensitiveCompare(rhs.displayName) == .orderedAscending
                }
            self.state = WANState(
                isEnabled: enabled,
                connectedPeers: summaries,
                discoveredPeers: discoveredPeers,
                relayStatus: relayStatus,
                publicEndpoint: mapping,
                natType: natType,
                discoveredPeerCount: allDiscoveredPeers.count,
                diagnostics: diagnostics
            )
        }
    }

    private func currentCapabilities() -> NodeCapabilities {
        let hardware = localDeviceInfo?.hardware ?? HardwareCapability(
            chipFamily: .unknown,
            chipName: "Unknown",
            totalRAMGB: 0,
            gpuCoreCount: 0,
            memoryBandwidthGBs: 0,
            tier: .tier4
        )

        return NodeCapabilities(
            hardware: hardware,
            loadedModels: localDeviceInfo?.loadedModels ?? [],
            maxModelSizeGB: hardware.availableRAMForModelsGB,
            isAvailable: true,
            audioCapabilities: localAudioCapabilities
        )
    }

    private func refreshStateSnapshot() {
        updateState()
    }

    // MARK: - Diagnostics

    private func wanLog(_ message: String) {
        let line = "[WAN] \(message)\n"
        FileHandle.standardError.write(Data(line.utf8))
    }

    private func logRelayHealth(diag: inout [String]) async {
        guard let relayURL = config?.relayServerURLs.first else { return }
        // Convert wss://host/ws to https://host/health
        var components = URLComponents(url: relayURL, resolvingAgainstBaseURL: false)
        components?.scheme = relayURL.scheme == "wss" ? "https" : "http"
        components?.path = "/health"
        guard let healthURL = components?.url else { return }

        do {
            let (data, _) = try await URLSession.shared.data(from: healthURL)
            if let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let peers = json["peers"] as? Int {
                let msg = "Relay health: \(peers) peer(s) registered on relay"
                wanLog(msg)
                diag.append(msg)
            }
        } catch {
            let msg = "Relay health: could not reach \(healthURL.absoluteString)"
            wanLog(msg)
            diag.append(msg)
        }
    }
}
