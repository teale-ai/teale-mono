import Foundation
import IOKit
import IOKit.pwr_mgt
import SharedTypes
import HardwareProfile
import InferenceEngine
import ModelManager
import MLXInference
import LocalAPI
import ClusterKit
import PINKit
import WANKit
import CreditKit
import AgentKit
import AuthKit
import WalletKit
import LlamaCppKit
import RapidMLXKit
import CompilerKit
import ChatKit
import PrivacyFilterKit
import GatewayKit
import WhisperRunner

// MARK: - App State

@MainActor
@Observable
public final class AppState {
    struct CanonicalWANIdentityResolution: Sendable {
        let identity: WANNodeIdentity
        let previousStoredNodeID: String?

        var replacedLegacyIdentity: Bool {
            if let previousStoredNodeID {
                return previousStoredNodeID != identity.nodeID
            }
            return false
        }
    }

    private enum Preferences {
        static let maxStorageGB = "teale.maxStorageGB"
        static let installNodeID = "teale.installNodeID"
        static let lastLoadedModelID = "teale.lastLoadedModelID"
        static let supplyEnabled = "teale.supplyEnabled"
    }

    /// Master supply switch for the simplified home screen. Persisted so the
    /// user's choice survives relaunch; gates startup auto-load of the last
    /// model. Turning supply off unloads the model, and the server-truth
    /// reconciliation then clears the gateway advertisement automatically.
    public var supplyEnabled: Bool = UserDefaults.standard.object(forKey: Preferences.supplyEnabled) as? Bool ?? true {
        didSet { UserDefaults.standard.set(supplyEnabled, forKey: Preferences.supplyEnabled) }
    }

    private static let stableNodeIDKey = "teale.stable_node_id"
    private static let inferenceBackendKey = "teale.inference_backend"
    private static let exoBaseURLKey = "teale.exo_base_url"
    private static let exoPreferredModelIDKey = "teale.exo_preferred_model_id"
    private static let wanRelayURLKey = "teale.wan_relay_url"
    private static let llamaCppBinaryPathKey = "teale.llamacpp_binary_path"
    private static let ds4BinaryPathKey = "teale.ds4_binary_path"
    private static let rapidMLXBinaryPathKey = "teale.rapidmlx_binary_path"
    private static let rapidMLXPortKey = "teale.rapidmlx_port"
    private static let rapidMLXModelAliasKey = "teale.rapidmlx_model_alias"
    private static let rapidMLXManageSubprocessKey = "teale.rapidmlx_manage_subprocess"
    // Local-first gateway fallback: when the local :11435 receives a chat-
    // completion request for a model this node can't serve, the route proxies
    // it to the configured gateway. Leave `gatewayAPIKey` empty to disable.
    private static let gatewayFallbackURLKey = "teale.gateway_fallback_url"
    private static let gatewayAPIKeyKey = "teale.gateway_api_key"
    private static let companionDisplayUnitKey = "teale.companion_display_unit"

    // Hardware
    public let hardware: HardwareCapability
    public let throttler: AdaptiveThrottler

    // Engine
    public let engine: InferenceEngineManager
    public let requestScheduler: RequestScheduler

    // Local inference providers
    private let localProvider: MLXProvider
    private let exoProvider: ExoProvider
    private let llamaCppProvider: LlamaCppProvider
    private let ds4Provider: Ds4Provider
    private let rapidMLXProvider: RapidMLXProvider

    // Compiler (Mixture of Models)
    private var compiler: Compiler?

    // Models
    public let modelManager: ModelManagerService
    public let demandTracker: ModelDemandTracker

    // Cluster (LAN)
    public let clusterManager: ClusterManager
    public var clusterEnabled: Bool = false {
        didSet {
            UserDefaults.standard.set(clusterEnabled, forKey: "teale.clusterEnabled")
            toggleCluster()
        }
    }

    /// Private Inference Networks (PIN) control-plane runtime; nil only if
    /// the WAN identity could not be derived.
    public let pinService: PINService?
    /// PIN exit-node data plane: provider (SOCKS5-over-Noise egress) and
    /// consumer (local SOCKS5 listener routing through a PIN exit).
    public private(set) var pinExitServer: PINExitServer?
    public private(set) var pinExitClient: PINExitClient?

    // WAN P2P
    public let wanManager: WANManager
    public var wanEnabled: Bool = false {
        didSet {
            UserDefaults.standard.set(wanEnabled, forKey: "teale.wanEnabled")
            guard !isUpdatingWANToggle else { return }
            toggleWAN()
        }
    }
    public var isWANBusy: Bool = false
    public var wanLastError: String?

    /// Retries fleet-mode WAN enables that failed (relay unreachable at boot,
    /// transient network). Interactive toggles keep the snap-off behavior.
    private var fleetWANRetryTask: Task<Void, Never>?
    private var fleetWANRetryDelay: TimeInterval = 30

    /// Headless fleet-supply daemon marker - persisted by the --fleet-supply
    /// boot path (InferencePoolApp) so the intent survives the auto-updater's
    /// bare-binary relaunch.
    nonisolated static var isFleetSupplyMode: Bool {
        UserDefaults.standard.bool(forKey: "teale.fleetSupply")
            || CommandLine.arguments.contains("--fleet-supply")
    }

    // Credits
    public var wallet: USDCWallet

    // Solana Wallet (USDC on-chain bridge)
    public var walletBridge: WalletBridge?
    public var solanaWalletEnabled: Bool = UserDefaults.standard.bool(forKey: "teale.solanaWalletEnabled") {
        didSet {
            UserDefaults.standard.set(solanaWalletEnabled, forKey: "teale.solanaWalletEnabled")
            Task { await toggleSolanaWallet() }
        }
    }
    public var solanaNetwork: String = AppState.resolvedSolanaNetwork() {
        didSet {
            UserDefaults.standard.set(solanaNetwork, forKey: "teale.solanaNetwork")
            if solanaWalletEnabled {
                Task { await toggleSolanaWallet() }
            }
        }
    }

    /// One-time migration from devnet default to mainnet.
    /// Users who actively used devnet (wallet enabled) keep their choice.
    private static func resolvedSolanaNetwork() -> String {
        let defaults = UserDefaults.standard
        let migrationKey = "teale.solanaNetworkMigratedToMainnet"

        if defaults.bool(forKey: migrationKey) {
            return defaults.string(forKey: "teale.solanaNetwork") ?? "mainnet"
        }

        defaults.set(true, forKey: migrationKey)

        guard defaults.object(forKey: "teale.solanaNetwork") != nil else {
            defaults.set("mainnet", forKey: "teale.solanaNetwork")
            return "mainnet"
        }

        let saved = defaults.string(forKey: "teale.solanaNetwork") ?? "devnet"
        if saved == "devnet" && !defaults.bool(forKey: "teale.solanaWalletEnabled") {
            defaults.set("mainnet", forKey: "teale.solanaNetwork")
            return "mainnet"
        }

        return saved
    }

    // Auth
    public let authManager: AuthManager?

    // Agent
    public let agentManager: AgentManager
    public var agentProfile: AgentProfile?

    // Local model discovery
    public let localModelScanner = LocalModelScanner()
    public var scannedLocalModels: [LocalModelInfo] = []
    public let ggufScanner = GGUFScanner()
    public var scannedGGUFModels: [GGUFModelInfo] = []

    // Stats (all network tiers)
    public var totalRequestsServed: Int = 0
    public var totalTokensGenerated: Int = 0

    // Server & API Keys
    public var serverPort: Int = 11435
    public var isServerRunning: Bool = false
    public var allowNetworkAccess: Bool = UserDefaults.standard.bool(forKey: "teale.allowNetworkAccess") {
        didSet { UserDefaults.standard.set(allowNetworkAccess, forKey: "teale.allowNetworkAccess") }
    }
    /// Master opt-out for serving inference to other nodes. When false, this Mac acts purely as a chat client
    /// and will not respond to incoming LAN/WAN inference requests. Default true so existing nodes keep contributing.
    public var contributeCompute: Bool = UserDefaults.standard.object(forKey: "teale.contributeCompute") as? Bool ?? true {
        didSet { UserDefaults.standard.set(contributeCompute, forKey: "teale.contributeCompute") }
    }

    /// What the user picked in the welcome flow (or `.full` as fallback for
    /// pre-onboarding users migrated in-place). Drives sidebar visibility and
    /// default landing view.
    public var userMode: UserMode = UserMode(
        rawValue: UserDefaults.standard.string(forKey: "teale.userMode") ?? UserMode.full.rawValue
    ) ?? .full {
        didSet { UserDefaults.standard.set(userMode.rawValue, forKey: "teale.userMode") }
    }

    /// True once the user has completed (or been migrated past) the welcome
    /// flow. Existing installs with a stable_node_id already set are migrated
    /// silently to skip the sheet.
    public var onboardingCompleted: Bool = AppState.resolveOnboardingCompleted() {
        didSet { UserDefaults.standard.set(onboardingCompleted, forKey: "teale.onboardingCompleted") }
    }

    private static func resolveOnboardingCompleted() -> Bool {
        let defaults = UserDefaults.standard
        if defaults.object(forKey: "teale.onboardingCompleted") != nil {
            return defaults.bool(forKey: "teale.onboardingCompleted")
        }
        // Pre-existing installs: if we've ever generated a stable node ID, the
        // user has launched before and shouldn't see the welcome sheet.
        let hasPriorInstall = defaults.string(forKey: "teale.stable_node_id") != nil
        defaults.set(hasPriorInstall, forKey: "teale.onboardingCompleted")
        return hasPriorInstall
    }
    public let apiKeyStore = APIKeyStore()

    public var companionDisplayUnit: CompanionDisplayUnit = CompanionDisplayUnit(
        rawValue: UserDefaults.standard.string(forKey: AppState.companionDisplayUnitKey) ?? CompanionDisplayUnit.credits.rawValue
    ) ?? .credits {
        didSet { UserDefaults.standard.set(companionDisplayUnit.rawValue, forKey: AppState.companionDisplayUnitKey) }
    }

    // Chat (ChatKit — unified 1:1 + group storage with E2E P2P crypto)
    public let chatService: ChatService
    public let currentUserID: UUID
    public let toolRegistry = ToolRegistry()
    public private(set) var heartbeatScheduler: HeartbeatScheduler?
    public private(set) var autoTopUpScheduler: AutoTopUpScheduler?

    // UI State
    public var selectedModel: ModelDescriptor?
    public var engineStatus: EngineStatus = .idle
    private var serverTruthTask: Task<Void, Never>?
    public var downloadedModelIDs: Set<String> = []
    /// Models currently being downloaded (modelID -> progress 0..1)
    public var activeDownloads: [String: Double] = [:]
    /// Models that just finished downloading — prompt user to load
    public var justDownloadedModel: ModelDescriptor?
    public var currentView: AppView = AppState.initialLandingView()

    /// Chat is only offered in `.full` mode, so supply-only installs land on
    /// Dashboard instead. Computed once at init from the persisted UserMode.
    private static func initialLandingView() -> AppView {
        let raw = UserDefaults.standard.string(forKey: "teale.userMode") ?? UserMode.full.rawValue
        let mode = UserMode(rawValue: raw) ?? .full
        return mode.chatEnabled ? .chat : .dashboard
    }
    public var showSignIn: Bool = false
    public var loadingPhase: String = ""
    public var loadingProgress: Double?
    public var pendingWalletTransferPeerID: UUID?

    // Auto-updater
    public let updateChecker = UpdateChecker()

    // Settings
    public var launchAtLogin: Bool = false
    public var inferenceBackend: InferenceBackend = InferenceBackend(
        rawValue: UserDefaults.standard.string(forKey: inferenceBackendKey) ?? InferenceBackend.localMLX.rawValue
    ) ?? .localMLX {
        didSet {
            UserDefaults.standard.set(inferenceBackend.rawValue, forKey: Self.inferenceBackendKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var exoBaseURL: String = UserDefaults.standard.string(forKey: exoBaseURLKey) ?? "http://localhost:52415" {
        didSet {
            UserDefaults.standard.set(exoBaseURL, forKey: Self.exoBaseURLKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var exoPreferredModelID: String = UserDefaults.standard.string(forKey: exoPreferredModelIDKey) ?? "" {
        didSet {
            UserDefaults.standard.set(exoPreferredModelID, forKey: Self.exoPreferredModelIDKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var exoAvailableModels: [String] = []
    public var exoRunningModels: [String] = []
    public var exoStatusMessage: String = "Exo not configured"
    public var llamaCppBinaryPath: String = UserDefaults.standard.string(forKey: llamaCppBinaryPathKey) ?? "llama-server" {
        didSet {
            UserDefaults.standard.set(llamaCppBinaryPath, forKey: Self.llamaCppBinaryPathKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var ds4BinaryPath: String = UserDefaults.standard.string(forKey: ds4BinaryPathKey) ?? "ds4-server" {
        didSet {
            UserDefaults.standard.set(ds4BinaryPath, forKey: Self.ds4BinaryPathKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var rapidMLXBinaryPath: String = UserDefaults.standard.string(forKey: rapidMLXBinaryPathKey) ?? "rapid-mlx" {
        didSet {
            UserDefaults.standard.set(rapidMLXBinaryPath, forKey: Self.rapidMLXBinaryPathKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var rapidMLXPort: Int = (UserDefaults.standard.object(forKey: rapidMLXPortKey) as? Int) ?? 8000 {
        didSet {
            UserDefaults.standard.set(rapidMLXPort, forKey: Self.rapidMLXPortKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var rapidMLXModelAlias: String = UserDefaults.standard.string(forKey: rapidMLXModelAliasKey) ?? "" {
        didSet {
            UserDefaults.standard.set(rapidMLXModelAlias, forKey: Self.rapidMLXModelAliasKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    public var rapidMLXManageSubprocess: Bool = UserDefaults.standard.bool(forKey: rapidMLXManageSubprocessKey) {
        didSet {
            UserDefaults.standard.set(rapidMLXManageSubprocess, forKey: Self.rapidMLXManageSubprocessKey)
            Task { await applyInferenceBackendSelection() }
        }
    }
    /// Where the local :11435 route forwards requests whose model this node
    /// can't serve locally. Default is the production Teale gateway.
    public var gatewayFallbackURL: String = UserDefaults.standard.string(forKey: gatewayFallbackURLKey) ?? "https://gateway.teale.com" {
        didSet { UserDefaults.standard.set(gatewayFallbackURL, forKey: Self.gatewayFallbackURLKey) }
    }
    /// Bearer token sent on gateway-fallback requests. Empty disables the
    /// fallback — the local route will error out as before for unservable
    /// models. Stored in UserDefaults; for production deployments consider
    /// migrating to the Keychain.
    public var gatewayAPIKey: String = UserDefaults.standard.string(forKey: gatewayAPIKeyKey) ?? "" {
        didSet { UserDefaults.standard.set(gatewayAPIKey, forKey: Self.gatewayAPIKeyKey) }
    }
    public var privacyFilterMode: PrivacyFilterMode = .storedDefault() {
        didSet { privacyFilterMode.persist() }
    }
    public var maxStorageGB: Double = UserDefaults.standard.object(forKey: Preferences.maxStorageGB) as? Double ?? 50.0 {
        didSet {
            UserDefaults.standard.set(maxStorageGB, forKey: Preferences.maxStorageGB)
            Task { await modelManager.cache.setMaxStorage(maxStorageGB) }
        }
    }
    public var wanRelayURL: String = UserDefaults.standard.string(forKey: AppState.wanRelayURLKey) ?? "wss://relay.teale.com/ws" {
        didSet { UserDefaults.standard.set(wanRelayURL, forKey: AppState.wanRelayURLKey) }
    }
    public var autoManageModels: Bool = false {
        didSet {
            UserDefaults.standard.set(autoManageModels, forKey: "teale.autoManageModels")
            demandTracker.autoManageEnabled = autoManageModels
        }
    }
    public var electricityCostPerKWh: Double = UserDefaults.standard.object(forKey: "teale.electricityCostPerKWh") as? Double ?? 0.12 {
        didSet { UserDefaults.standard.set(electricityCostPerKWh, forKey: "teale.electricityCostPerKWh") }
    }
    public var electricityCurrency: String = UserDefaults.standard.string(forKey: "teale.electricityCurrency") ?? "USD" {
        didSet { UserDefaults.standard.set(electricityCurrency, forKey: "teale.electricityCurrency") }
    }
    /// Margin multiplier over electricity cost. 1.0 = break even, 1.3 = 30% profit, <1.0 = willing to subsidize.
    public var electricityMarginMultiplier: Double = UserDefaults.standard.object(forKey: "teale.electricityMarginMultiplier") as? Double ?? 1.2 {
        didSet { UserDefaults.standard.set(electricityMarginMultiplier, forKey: "teale.electricityMarginMultiplier") }
    }

    private var isUpdatingWANToggle: Bool = false

    /// Prevent system sleep so the node stays online for the inference pool.
    /// Display can still turn off — only system/idle sleep is inhibited.
    public var keepAwake: Bool = UserDefaults.standard.bool(forKey: "teale.keepAwake") {
        didSet {
            UserDefaults.standard.set(keepAwake, forKey: "teale.keepAwake")
            updatePowerAssertion()
        }
    }
    private var powerAssertionID: IOPMAssertionID = 0

    private func updatePowerAssertion() {
        if keepAwake {
            if powerAssertionID == 0 {
                let reason = "Teale inference node staying online for the network" as CFString
                IOPMAssertionCreateWithName(
                    kIOPMAssertPreventUserIdleSystemSleep as CFString,
                    IOPMAssertionLevel(kIOPMAssertionLevelOn),
                    reason,
                    &powerAssertionID
                )
            }
        } else {
            if powerAssertionID != 0 {
                IOPMAssertionRelease(powerAssertionID)
                powerAssertionID = 0
            }
        }
    }

    public var language: AppLanguage = {
        if let stored = UserDefaults.standard.string(forKey: "teale.language"),
           let lang = AppLanguage(rawValue: stored) {
            return lang
        }
        return AppLanguage.systemPreferred
    }() {
        didSet { UserDefaults.standard.set(language.rawValue, forKey: "teale.language") }
    }

    /// User-chosen UI appearance: follow system, force light, or force dark.
    public var appearance: AppAppearance = AppAppearance(
        rawValue: UserDefaults.standard.string(forKey: "teale.appearance") ?? "system"
    ) ?? .system {
        didSet { UserDefaults.standard.set(appearance.rawValue, forKey: "teale.appearance") }
    }

    public var inferenceEngineName: String {
        switch inferenceBackend {
        case .localMLX:
            return "MLX"
        case .llamaCpp:
            return "llama.cpp"
        case .ds4:
            return "DS4"
        case .exo:
            return "Exo"
        case .rapidMLX:
            return "Rapid-MLX"
        }
    }

    public var hasAvailableInferenceTarget: Bool {
        if case .ready = engineStatus {
            return true
        }

        if clusterEnabled,
           clusterManager.topology.connectedPeers.contains(where: {
               !$0.isGenerating && $0.throttleLevel > 0 && !$0.loadedModels.isEmpty
           }) {
            return true
        }

        if wanEnabled {
            return wanManager.state.connectedPeers.contains { !$0.loadedModels.isEmpty }
        }

        return false
    }

    public init(autoStart: Bool = true) {
        let detector = HardwareDetector()
        let hw = detector.detect()
        let initialBackend = InferenceBackend(
            rawValue: UserDefaults.standard.string(forKey: Self.inferenceBackendKey) ?? InferenceBackend.localMLX.rawValue
        ) ?? .localMLX
        self.hardware = hw
        self.throttler = AdaptiveThrottler()

        let mlxProvider = MLXProvider()
        self.localProvider = mlxProvider
        let persistedMaxStorage = UserDefaults.standard.object(forKey: Preferences.maxStorageGB) as? Double ?? 50.0
        let exoProvider = ExoProvider(
            baseURLString: UserDefaults.standard.string(forKey: Self.exoBaseURLKey) ?? "http://localhost:52415",
            preferredModelID: UserDefaults.standard.string(forKey: Self.exoPreferredModelIDKey)
        )
        self.exoProvider = exoProvider
        let defaultProfile = DeviceModelProfileResolver.resolve(
            hardware: hw,
            userOverrides: UserProfileOverrides.load()
        )
        let llamaCppProvider = LlamaCppProvider(
            binaryPath: UserDefaults.standard.string(forKey: Self.llamaCppBinaryPathKey) ?? "llama-server",
            gpuLayers: defaultProfile.gpuLayers ?? 999,
            contextSize: defaultProfile.contextSize ?? 32768,
            parallelSlots: defaultProfile.parallelSlots ?? 1,
            batchSize: defaultProfile.batchSize ?? 4096,
            kvCacheType: defaultProfile.kvCacheType ?? "q8_0",
            flashAttn: defaultProfile.flashAttn ?? false,
            mmap: defaultProfile.mmap ?? false,
            host: "0.0.0.0"
        )
        self.llamaCppProvider = llamaCppProvider
        let ds4Provider = Ds4Provider(
            binaryPath: UserDefaults.standard.string(forKey: Self.ds4BinaryPathKey) ?? "ds4-server",
            host: "0.0.0.0",
            kvDiskDir: "\(FileManager.default.homeDirectoryForCurrentUser.path)/.context/ds4-kv",
            kvDiskSpaceMB: 8192
        )
        self.ds4Provider = ds4Provider
        let rapidMLXProvider = RapidMLXProvider(
            binaryPath: UserDefaults.standard.string(forKey: Self.rapidMLXBinaryPathKey) ?? "rapid-mlx",
            port: (UserDefaults.standard.object(forKey: Self.rapidMLXPortKey) as? Int) ?? 8000,
            host: "0.0.0.0",
            modelAlias: {
                let s = UserDefaults.standard.string(forKey: Self.rapidMLXModelAliasKey) ?? ""
                return s.isEmpty ? nil : s
            }(),
            manageSubprocess: UserDefaults.standard.bool(forKey: Self.rapidMLXManageSubprocessKey)
        )
        self.rapidMLXProvider = rapidMLXProvider
        let initialProvider: any InferenceProvider
        switch initialBackend {
        case .exo:
            initialProvider = exoProvider
        case .llamaCpp:
            initialProvider = llamaCppProvider
        case .ds4:
            initialProvider = ds4Provider
        case .localMLX:
            initialProvider = mlxProvider
        case .rapidMLX:
            initialProvider = rapidMLXProvider
        }
        self.engine = InferenceEngineManager(provider: initialProvider, throttler: throttler)
        self.requestScheduler = RequestScheduler()
        self.modelManager = ModelManagerService(hardware: hw, maxStorageGB: persistedMaxStorage)
        self.demandTracker = ModelDemandTracker(catalog: modelManager.catalog, hardware: hw)

        let hostname = ProcessInfo.processInfo.hostName
        let deviceInfo = DeviceInfo(name: hostname, hardware: hw)
        self.clusterManager = ClusterManager(localDeviceInfo: deviceInfo)
        self.wanManager = WANManager(audioProfile: AudioSupplierProfile.configured())
        self.pinService = try? PINService(
            gatewayBaseURL: URL(string: "https://gateway.teale.com")!)
        self.authManager = AuthManager()
        self.agentManager = AgentManager()

        // Chat — stable local user ID for ChatKit messaging.
        // Upgraded to the authenticated user ID once gateway auth resolves.
        let chatUserID: UUID
        if let raw = UserDefaults.standard.string(forKey: "teale.chatUserID"),
           let uuid = UUID(uuidString: raw) {
            chatUserID = uuid
        } else {
            chatUserID = UUID()
            UserDefaults.standard.set(chatUserID.uuidString, forKey: "teale.chatUserID")
        }
        self.currentUserID = chatUserID
        self.chatService = ChatService(currentUserID: chatUserID, localNodeID: Self.stableNodeID())

        // Wallet placeholder — replaced async on launch
        self.wallet = USDCWallet.placeholder()
        self.maxStorageGB = persistedMaxStorage
        self.wanRelayURL = UserDefaults.standard.string(forKey: Self.wanRelayURLKey) ?? "wss://relay.teale.com/ws"
        // Start server eagerly so it's available even if the MenuBarExtra is never clicked.
        // CLI callers pass autoStart: false and call startServer()/initializeAsync() manually.
        if autoStart {
            let appState = self
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 1) {
                Task { @MainActor in
                    await appState.startServer()
                    await appState.initializeAsync()
                }
            }
        }

        self.clusterManager.onInferenceRequest = { [weak self, clusterManager] payload, peer in
            guard let self else { return }

            // Honor the master "Contribute compute" opt-out.
            if !self.contributeCompute {
                let response = InferenceErrorPayload(
                    requestID: payload.requestID,
                    errorMessage: "This node is not contributing compute."
                )
                try? await peer.connection.send(.inferenceError(response))
                return
            }

            clusterManager.beginServingInference()
            defer { clusterManager.endServingInference() }

            var tokenCount = 0
            do {
                let provider = self.currentServingProvider()
                let stream = provider.generate(request: payload.request)
                for try await chunk in stream {
                    tokenCount += 1
                    let response = InferenceChunkPayload(requestID: payload.requestID, chunk: chunk)
                    try await peer.connection.send(.inferenceChunk(response))
                }

                let complete = InferenceCompletePayload(requestID: payload.requestID)
                try await peer.connection.send(.inferenceComplete(complete))

                await MainActor.run {
                    self.totalRequestsServed += 1
                    self.totalTokensGenerated += tokenCount
                }
            } catch {
                let response = InferenceErrorPayload(
                    requestID: payload.requestID,
                    errorMessage: error.localizedDescription
                )
                try? await peer.connection.send(.inferenceError(response))
            }
        }

        self.wanManager.onInferenceRequestFromPeer = { [weak self] payload, connection, peerNodeID in
            guard let self else { return }

            // Private-network membership: requests from PIN members ride the
            // weighted-fair PIN lane, bypass the public contribute toggle
            // (network membership is its own consent), and count usage.
            let pinMembership = await self.pinService?.manager.memberForNodePubkey(peerNodeID)

            // Honor the master "Contribute compute" opt-out for PUBLIC work.
            if pinMembership == nil && !self.contributeCompute {
                let response = InferenceErrorPayload(
                    requestID: payload.requestID,
                    errorMessage: "This node is not contributing compute."
                )
                try? await connection.send(.inferenceError(response))
                return
            }

            // Determine request source for WFQ scheduling.
            let source: RequestScheduler.RequestSource
            if let (pinId, _) = pinMembership {
                source = .ptn(pinId)
                Self.wanLog("PIN inference request \(payload.requestID) from \(peerNodeID.prefix(12)) model=\(payload.request.model ?? "unknown")")
            } else {
                source = .wwtn
            }

            var tokenCount = 0
            do {
                // Queue the request — suspends until the scheduler grants a slot
                try await self.requestScheduler.enqueue(
                    request: payload.request,
                    source: source,
                    bidAmount: nil  // TODO: extract bid from request metadata
                )

                let provider = self.currentServingProvider()
                let stream = provider.generate(request: payload.request)
                for try await chunk in stream {
                    tokenCount += 1
                    let response = InferenceChunkPayload(requestID: payload.requestID, chunk: chunk)
                    try await connection.send(.inferenceChunk(response))
                }

                let complete = InferenceCompletePayload(requestID: payload.requestID)
                try await connection.send(.inferenceComplete(complete))
                if pinMembership != nil {
                    Self.wanLog("PIN inference complete \(payload.requestID) tokens=\(tokenCount)")
                }

                // Release the scheduler slot
                await self.requestScheduler.complete()

                await MainActor.run {
                    self.totalRequestsServed += 1
                    self.totalTokensGenerated += tokenCount
                }

                // Token accounting (counts only — PINs have no credits).
                if let (pinId, member) = pinMembership, let pinService = self.pinService {
                    let promptChars = (try? JSONEncoder().encode(payload.request))?.count ?? 0
                    await pinService.manager.recordUsage(
                        PINManager.UsageRecord(
                            pinId: pinId,
                            day: PINManager.todayUTC(),
                            consumerDeviceId: member.deviceId,
                            modelId: payload.request.model ?? "unknown",
                            tokensIn: Int64(promptChars / 4),
                            tokensOut: Int64(tokenCount)
                        ))
                }
            } catch {
                await self.requestScheduler.complete()
                let response = InferenceErrorPayload(
                    requestID: payload.requestID,
                    errorMessage: error.localizedDescription
                )
                if pinMembership != nil {
                    Self.wanLog("PIN inference error \(payload.requestID): \(error.localizedDescription)")
                }
                try? await connection.send(.inferenceError(response))
            }
        }

        // Route AI agent inference through the shared engine (local + LAN + WAN).
        let inferenceStream: @Sendable (ChatCompletionRequest) -> AsyncThrowingStream<String, Error> = { [weak self] request in
            AsyncThrowingStream { continuation in
                Task { @MainActor [weak self] in
                    guard let self else {
                        continuation.finish()
                        return
                    }
                    do {
                        let stream = self.engine.generate(request: request)
                        for try await chunk in stream {
                            if let content = chunk.choices.first?.delta.content {
                                continuation.yield(content)
                            }
                        }
                        continuation.finish()
                    } catch {
                        continuation.finish(throwing: error)
                    }
                }
            }
        }

        // Register orchestrator tools.
        self.toolRegistry.register(CalendarToolHandler())
        self.toolRegistry.register(SubAgentDispatchHandler(inferenceStream: inferenceStream))
        self.toolRegistry.register(RememberTool(memoryStore: self.chatService.memoryStore, context: self.chatService))
        self.toolRegistry.register(RecallTool(memoryStore: self.chatService.memoryStore, context: self.chatService))
        self.toolRegistry.register(SearchHistoryTool(context: self.chatService))
        self.toolRegistry.register(SetPreferenceTool(preferenceStore: self.chatService.preferenceStore))
        self.toolRegistry.register(GetPreferencesTool(preferenceStore: self.chatService.preferenceStore))
        self.chatService.aiParticipant.toolRegistry = self.toolRegistry
        self.chatService.aiParticipant.memoryStore = self.chatService.memoryStore
        self.chatService.aiParticipant.preferenceStore = self.chatService.preferenceStore
        self.chatService.aiParticipant.onInferenceRequest = inferenceStream

        // Wire personal-wallet → group-wallet debits.
        self.chatService.onPersonalWalletDebit = { [weak self] amount, _, memo in
            guard let self else { return false }
            // Peer ID is the "group wallet" — we tag with the conversation-scoped memo.
            await self.wallet.recordTransferDebit(
                amount: USDCAmount(amount),
                toPeer: "group-wallet",
                description: memo
            )
            return true
        }

        // Start proactive heartbeat scheduler.
        let scheduler = HeartbeatScheduler(chatService: self.chatService)
        self.heartbeatScheduler = scheduler
        scheduler.start()

        // Start auto-top-up scheduler.
        let topUp = AutoTopUpScheduler(chatService: self.chatService)
        self.autoTopUpScheduler = topUp
        topUp.start()
    }

    /// Call once at app launch to initialize async components (auth, credit ledger, agent)
    public func initializeAsync() async {

        // audio.transcribe.v1: load Whisper inside the app when switched on.
        startAudioTranscribeIfConfigured()

        // Load saved chat conversations; ensure a default DM with the AI exists
        // so the user always has a conversation to open.
        await chatService.loadConversations()
        if chatService.conversations.isEmpty {
            _ = await chatService.createDM(
                with: UUID(),
                title: "Teale",
                agentConfig: AgentConfig(
                    autoRespond: true,
                    mentionOnly: false,
                    persona: "assistant"
                )
            )
        }

        // Seed the X-ready agent-to-agent reservation demo if it doesn't exist.
        _ = await DemoReservationDriver.ensureConversationExists(
            chatService: chatService,
            currentUserID: currentUserID
        )

        // Restore power assertion if keep-awake was enabled
        if keepAwake { updatePowerAssertion() }

        // Scan which models are already downloaded
        await refreshDownloadedModels()

        // Reload the last loaded model (skip on first-ever launch)
        if supplyEnabled, let lastModelID = UserDefaults.standard.string(forKey: Preferences.lastLoadedModelID) {
            if inferenceBackend == .llamaCpp,
               lastModelID.hasPrefix("gguf-") {
                // Scan for GGUF models and try to auto-load the last one
                scanLocalModels()
                if let ggufModel = scannedGGUFModels.first(where: { "gguf-\($0.filename)" == lastModelID }) {
                    // Load directly on the provider (before engine wrapping)
                    let descriptor = ggufModel.toDescriptor()
                    selectedModel = descriptor
                    engineStatus = .loadingModel(descriptor)
                    loadingPhase = "Starting llama-server..."
                    do {
                        // Apply the model-specific profile so auto-loaded GGUFs get
                        // the same tuned args (ctx-size, parallel slots, KV cache
                        // type, flash-attn, etc.) that manual loadModel() gets.
                        // Before this, auto-load used only the device-class default
                        // baked in at AppState.init — which meant e.g. GLM-5.1 was
                        // running with a 65K shared ctx across 4 slots (16K per
                        // request) regardless of its family-specific profile.
                        let profile = DeviceModelProfileResolver.resolve(
                            hardware: hardware, model: descriptor,
                            userOverrides: UserProfileOverrides.load()
                        )
                        await llamaCppProvider.updateConfiguration(
                            gpuLayers: profile.gpuLayers,
                            contextSize: profile.contextSize,
                            parallelSlots: profile.parallelSlots,
                            batchSize: profile.batchSize,
                            reasoningOff: profile.reasoningOff,
                            kvCacheType: profile.kvCacheType,
                            threads: profile.threads,
                            flashAttn: profile.flashAttn,
                            mmap: profile.mmap
                        )
                        try await llamaCppProvider.loadModel(descriptor)
                        engineStatus = .ready(descriptor)
                        loadingPhase = ""
                        // Advertise to cluster + WAN so the gateway sees this
                        // auto-loaded model in its registry; otherwise the
                        // device looks idle until the user picks a model
                        // manually.
                        syncAdvertisedLoadedModels()
                    } catch {
                        let msg = "[GGUF] Auto-load failed: \(error.localizedDescription)"
                        FileHandle.standardError.write(Data((msg + "\n").utf8))
                        engineStatus = .error(error.localizedDescription)
                        loadingPhase = ""
                    }
                }
            } else if inferenceBackend == .rapidMLX,
                      let descriptor = ModelCatalog.allModels.first(where: { $0.id == lastModelID }) {
                // Rapid-MLX manages weights externally (HuggingFace cache,
                // not Teale's ModelManager), so skip the downloadedModelIDs
                // check — the rapid-mlx server handles its own provisioning.
                await loadModel(descriptor)
            } else if let descriptor = ModelCatalog.allModels.first(where: { $0.id == lastModelID }),
                      downloadedModelIDs.contains(lastModelID) {
                await loadModel(descriptor)
            }
        }

        let nodeID = Self.stableNodeID()

        // Check auth session (skip if Supabase not configured)
        if let authManager {
            authManager.deviceHardware = (chipName: hardware.chipName, ramGB: Int(hardware.totalRAMGB))
            authManager.wanNodeID = nodeID
            await authManager.checkSession()
            clusterManager.updateAuthenticatedUserID(authManager.currentUser?.id)
        }

        await applyInferenceBackendSelection()

        // Initialize credit wallet
        let ledger = await USDCLedger()
        await ledger.applyWelcomeBonusIfNeeded()
        let realWallet = USDCWallet(ledger: ledger)
        await realWallet.refreshBalance()
        self.wallet = realWallet

        // Initialize agent profile with a stable local node ID.
        // WANNodeIdentity is created lazily when WAN is actually enabled.
        let hostname = ProcessInfo.processInfo.hostName
        // Link WAN identity to auth device record
        if let authManager {
            if authManager.authState.isAuthenticated {
                await authManager.fetchDevices()
            }
        }

        let profile = AgentProfile(
            nodeID: nodeID,
            agentType: .personal,
            displayName: hostname,
            bio: "Personal AI agent on \(hardware.chipName)",
            capabilities: [.generalChat, .inference, .taskExecution],
            preferences: AgentPreferences(
                tone: .casual,
                autoNegotiate: false,
                maxBudgetPerTransaction: 50.0,
                delegationRules: [
                    DelegationRule(capability: "inference", maxSpend: 10.0),
                    DelegationRule(capability: "general-chat", maxSpend: 5.0),
                ]
            )
        )
        self.agentProfile = profile
        await agentManager.setup(profile: profile, creditBalance: realWallet.balance.value)

        // Fleet auto-setup: first-launch, no model picked — auto-download the
        // largest catalog model that fits this Mac's RAM so a fresh fleet node
        // boots straight into "serving". No-op if a model is already present.
        await FleetAutoSetup.runIfNeeded(self)

        // Wire auto model management — download in-demand models when enabled
        demandTracker.onAutoDownloadRequested = { [weak self] model in
            guard let self else { return }
            // Only auto-download if not already downloaded or downloading
            guard !self.downloadedModelIDs.contains(model.id),
                  self.activeDownloads[model.id] == nil else { return }
            Task { @MainActor in
                await self.downloadModel(model)
            }
        }

        // Restore persisted toggle states
        autoManageModels = UserDefaults.standard.bool(forKey: "teale.autoManageModels")
        if UserDefaults.standard.bool(forKey: "teale.clusterEnabled") {
            clusterEnabled = true
        }
        if UserDefaults.standard.bool(forKey: "teale.wanEnabled") {
            wanEnabled = true
        }

        // Initialize Solana wallet bridge if enabled
        if solanaWalletEnabled {
            await initializeSolanaWallet(usdcWallet: realWallet)
        }

        // Wire credit transfer handling
        clusterManager.onCreditTransferReceived = { [weak self] payload, peer in
            guard let self = self else { return }
            let amount = USDCAmount(payload.amount)
            let senderName = payload.senderDeviceName ?? peer.deviceInfo.name
            let modelID = payload.modelID
            let tokenCount = payload.tokenCount

            let description: String
            if let tokenCount, let modelName = self.resolveModelDescriptor(for: modelID)?.name {
                description = "Received \(amount.description) from \(senderName) for \(tokenCount) tokens of \(modelName)"
            } else if let memo = payload.memo {
                description = "Received \(amount.description) from \(senderName): \(memo)"
            } else {
                description = "Received \(amount.description) from \(senderName)"
            }

            await self.wallet.recordTransferCredit(
                amount: amount,
                fromPeer: payload.senderNodeID,
                description: description,
                modelID: modelID,
                tokenCount: tokenCount
            )

            if self.isInferenceSettlement(payload) && self.isSameOwner(peer: peer) {
                let refundDescription = "Refunded internal LAN inference receipt for \(senderName) (same account)"
                await self.wallet.recordAdjustmentDebit(
                    amount: amount,
                    description: refundDescription,
                    peerNodeID: payload.senderNodeID,
                    modelID: modelID,
                    tokenCount: tokenCount
                )
            }

            let confirm = USDCTransferConfirmPayload(
                transferID: payload.transferID,
                receiverNodeID: self.clusterManager.localDeviceInfo.id.uuidString
            )
            try? await peer.connection.send(.usdcTransferConfirm(confirm))
        }
    }

    private static func stableNodeID() -> String {
        if let existing = UserDefaults.standard.string(forKey: stableNodeIDKey), !existing.isEmpty {
            return existing
        }

        let nodeID = UUID().uuidString
        UserDefaults.standard.set(nodeID, forKey: stableNodeIDKey)
        return nodeID
    }

    // MARK: - Solana Wallet

    private func initializeSolanaWallet(usdcWallet: USDCWallet) async {
        do {
            let solanaIdentity = try SolanaIdentity.loadOrCreate()
            let config: WalletKitConfig = solanaNetwork == "mainnet" ? .mainnet : .devnet
            let bridge = WalletBridge(identity: solanaIdentity, creditWallet: usdcWallet, config: config)
            await bridge.startMonitoring()
            self.walletBridge = bridge
        } catch {
            print("[WalletKit] Failed to initialize Solana wallet: \(error)")
        }
    }

    private func toggleSolanaWallet() async {
        if solanaWalletEnabled {
            await initializeSolanaWallet(usdcWallet: wallet)
        } else {
            if let bridge = walletBridge {
                await bridge.stopMonitoring()
            }
            walletBridge = nil
        }
    }

    // MARK: - Actions

    /// Download model files only — does not load into memory.
    /// Multiple downloads can run concurrently.
    public func downloadModel(_ descriptor: ModelDescriptor) async {
        activeDownloads[descriptor.id] = 0.0

        // Sync progress from modelManager → activeDownloads so the UI updates
        let progressTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                if let progress = self?.modelManager.downloadingModels[descriptor.id] {
                    self?.activeDownloads[descriptor.id] = progress
                }
                try await Task.sleep(for: .milliseconds(200))
            }
        }

        do {
            try await modelManager.downloadModel(descriptor)
            progressTask.cancel()
            activeDownloads.removeValue(forKey: descriptor.id)
            downloadedModelIDs.insert(descriptor.id)
            // Prompt user to load if another model is currently active
            if case .ready = engineStatus {
                justDownloadedModel = descriptor
            } else if case .idle = engineStatus {
                // No model loaded — auto-load
                await loadModel(descriptor)
            }
        } catch {
            progressTask.cancel()
            activeDownloads.removeValue(forKey: descriptor.id)
        }
    }

    /// Load a model into GPU memory for inference.
    public func loadModel(_ descriptor: ModelDescriptor) async {
        if inferenceBackend == .exo {
            exoPreferredModelID = descriptor.huggingFaceRepo
            return
        }

        // GGUF catalog entries are served by llama.cpp / ds4, never MLX.
        if descriptor.format == .gguf, inferenceBackend == .localMLX {
            let target: InferenceBackend = descriptor.servingBackend == .ds4 ? .ds4 : .llamaCpp
            UserDefaults.standard.set(target.rawValue, forKey: Self.inferenceBackendKey)
            inferenceBackend = target
            await applyInferenceBackendSelection()
        }

        do {
            // Unload any currently loaded model first
            if case .ready = engineStatus {
                await engine.unloadModel()
            }

            selectedModel = descriptor
            engineStatus = .loadingModel(descriptor)
            loadingPhase = "Preparing…"
            loadingProgress = 0

            try await engine.loadModel(descriptor) { [weak self] progress in
                // Avoid creating unstructured Task per progress update — the rapid fire-and-forget
                // Task { @MainActor } pattern can trigger swift_task_dealloc crashes when the
                // parent async context completes while orphaned tasks are still queued.
                DispatchQueue.main.async { [weak self] in
                    self?.loadingPhase = progress.phase.rawValue
                    self?.loadingProgress = progress.fractionCompleted
                }
            }

            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .ready(descriptor)
            Self.wanLog("Model loaded successfully: \(descriptor.huggingFaceRepo), calling syncAdvertised...")
            UserDefaults.standard.set(descriptor.id, forKey: Preferences.lastLoadedModelID)
            syncAdvertisedLoadedModels()
            await refreshDownloadedModels()
        } catch {
            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .error(error.localizedDescription)
            syncAdvertisedLoadedModels()
        }
    }

    /// Load a model from a local directory (no download needed).
    public func loadLocalModel(_ localModel: LocalModelInfo) async {
        let descriptor = localModel.toDescriptor()
        do {
            // Local filesystem safetensors should always run through the MLX backend.
            // If the user previously persisted Exo or llama.cpp, switch the serving
            // engine back before loading so the local API and model listing reflect
            // the model we just loaded.
            if inferenceBackend != .localMLX {
                UserDefaults.standard.set(InferenceBackend.localMLX.rawValue, forKey: Self.inferenceBackendKey)
                inferenceBackend = .localMLX
                await applyInferenceBackendSelection()
            }

            if case .ready = engineStatus {
                await engine.unloadModel()
            }

            selectedModel = descriptor
            engineStatus = .loadingModel(descriptor)
            loadingPhase = "Loading weights into memory…"
            loadingProgress = 0

            try await localProvider.loadLocalModel(from: localModel.path, descriptor: descriptor) { [weak self] progress in
                Task { @MainActor in
                    self?.loadingPhase = progress.phase.rawValue
                    self?.loadingProgress = progress.fractionCompleted
                }
            }

            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .ready(descriptor)
            UserDefaults.standard.set(descriptor.id, forKey: Preferences.lastLoadedModelID)
            syncAdvertisedLoadedModels()
        } catch {
            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .error(error.localizedDescription)
            syncAdvertisedLoadedModels()
        }
    }

    /// Load a GGUF model via llama.cpp backend.
    public func loadGGUFModel(_ ggufModel: GGUFModelInfo) async {
        let descriptor = ggufModel.toDescriptor()

        // Switch backend without triggering the didSet's async applyInferenceBackendSelection
        // by checking first. If already llamaCpp, no didSet fires.
        if inferenceBackend != .llamaCpp {
            // Temporarily set the raw UserDefaults value to avoid double-apply
            UserDefaults.standard.set(InferenceBackend.llamaCpp.rawValue, forKey: Self.inferenceBackendKey)
            inferenceBackend = .llamaCpp
        }

        do {
            if case .ready = engineStatus {
                await engine.unloadModel()
            }

            selectedModel = descriptor
            engineStatus = .loadingModel(descriptor)
            loadingPhase = "Starting llama-server..."
            loadingProgress = nil

            // Apply model-specific profile before loading
            let profile = DeviceModelProfileResolver.resolve(
                hardware: hardware, model: descriptor,
                userOverrides: UserProfileOverrides.load()
            )
            await llamaCppProvider.updateConfiguration(
                gpuLayers: profile.gpuLayers,
                contextSize: profile.contextSize,
                parallelSlots: profile.parallelSlots,
                batchSize: profile.batchSize,
                reasoningOff: profile.reasoningOff,
                kvCacheType: profile.kvCacheType,
                threads: profile.threads,
                flashAttn: profile.flashAttn,
                mmap: profile.mmap
            )

            // Load directly on the llama.cpp provider, then update the engine's provider chain
            try await llamaCppProvider.loadModel(descriptor)
            let provider = buildActiveInferenceProvider()
            await engine.setProvider(provider)

            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .ready(descriptor)
            UserDefaults.standard.set(descriptor.id, forKey: Preferences.lastLoadedModelID)
            syncAdvertisedLoadedModels()
            if wanEnabled {
                await wanManager.updateLocalLoadedModels(descriptor.advertisedId.map { [$0] } ?? [])
            }
        } catch {
            loadingPhase = ""
            loadingProgress = nil
            engineStatus = .error(error.localizedDescription)
        }
    }

    /// Scan for MLX-compatible models in known local directories.
    public func scanLocalModels() {
        scannedLocalModels = localModelScanner.scanAll()
        scannedGGUFModels = ggufScanner.scanAll()
    }

    public func refreshDownloadedModels() async {
        var ids = Set<String>()
        for model in modelManager.compatibleModels {
            if await modelManager.isDownloaded(model) {
                ids.insert(model.id)
            }
        }
        downloadedModelIDs = ids
    }

    public func unloadModel() async {
        if inferenceBackend == .exo {
            exoPreferredModelID = ""
            return
        }

        await engine.unloadModel()
        selectedModel = nil
        engineStatus = .idle
        UserDefaults.standard.removeObject(forKey: Preferences.lastLoadedModelID)
        syncAdvertisedLoadedModels()
    }

    /// Master supply switch used by the simplified home screen. Turning supply
    /// off unloads the model (which also clears the gateway advertisement via
    /// server-truth sync) and suppresses startup auto-load. Turning it on only
    /// re-arms the flag; the caller loads a model when enabling.
    public func setSupplyEnabled(_ enabled: Bool) async {
        supplyEnabled = enabled
        contributeCompute = enabled
        if !enabled {
            await unloadModel()
        }
    }

    /// Load the best supply model for this machine. Prefers the
    /// highest-demand model, then the largest model that fits; uses an
    /// already-downloaded copy when one exists, otherwise downloads the pick
    /// (which auto-loads on completion).
    public func resumePreferredSupplyModel() async {
        switch engineStatus {
        case .ready, .generating, .loadingModel:
            return
        default:
            break
        }
        let preferred = demandTracker.modelsByDemand.first?.model
            ?? modelManager.catalog.topModels(for: hardware, limit: 1).first
        if let model = preferred, downloadedModelIDs.contains(model.id) {
            await loadModel(model)
            return
        }
        if let fallback = modelManager.catalog.availableModels(for: hardware)
            .filter({ downloadedModelIDs.contains($0.id) })
            .max(by: { lhs, rhs in
                if lhs.requiredRAMGB != rhs.requiredRAMGB {
                    return lhs.requiredRAMGB < rhs.requiredRAMGB
                }
                return lhs.popularityRank > rhs.popularityRank
            }) {
            await loadModel(fallback)
            return
        }
        if let model = preferred {
            await downloadModel(model)
        }
    }

    public func startServer() async {
        guard !isServerRunning else { return }
        isServerRunning = true
        let wanMgr = self.wanManager
        if let pinService {
            // Exit-node data plane: serve streams for PINs this device
            // opted into (LocalPinSettings.exitNodePins), route local
            // traffic when an exit route is configured.
            let exitServer = PINExitServer(pinService: pinService)
            self.pinExitServer = exitServer
            self.pinExitClient = PINExitClient(
                pinService: pinService, selfDeviceId: GatewayIdentity.shared.deviceID)
            wanMgr.onSocksMessage = { [weak exitServer] message, transport, peerNodeID in
                await exitServer?.handle(message, on: transport, from: peerNodeID)
            }
            // Resume a persisted consumer route after netmaps load. Retries:
            // the first signed-netmap sync can lag launch by tens of
            // seconds, and a single shot left the route silently off.
            Task { [weak self] in
                for attempt in 1...20 {
                    try? await Task.sleep(nanoseconds: 15 * 1_000_000_000)
                    guard let self else { return }
                    let settings = await pinService.manager.settings()
                    guard let pinId = settings.exitRoutePinId else { return }
                    do {
                        try await self.pinExitClient?.start(
                            pinId: pinId, deviceId: settings.exitRouteDeviceId,
                            listenPort: 17890, wanManager: wanMgr)
                        return
                    } catch {
                        PINExitServer.log("exit route resume attempt \(attempt) failed: \(error.localizedDescription)")
                    }
                }
            }
            let engineStatusProvider = { @Sendable [weak self] () async -> [String] in
                await MainActor.run { [weak self] in
                    guard let self else { return [] }
                    return self.advertisedLoadedModels(for: self.engineStatus)
                }
            }
            pinService.start(
                endpoints: { [weak wanMgr] in
                    guard let port = wanMgr?.listenPort else { return [] }
                    // Advertise every private IPv4 (physical LAN + Tailscale),
                    // so peers on any reachable subnet can dial us.
                    return Self.localPrivateIPv4s().map {
                        PinEndpoint(kind: "lan", addr: "\($0):\(port)")
                    }
                },
                loadedModels: engineStatusProvider,
                reconcile: { [weak self] in
                    guard let self else { return }
                    await self.pinService?.reconcilePolicy(
                        loadedModels: engineStatusProvider,
                        downloadedModels: { [weak self] in
                            await MainActor.run {
                                Array(self?.downloadedModelIDs ?? []).sorted()
                            }
                        },
                        ensureDownload: { [weak self] modelId in
                            guard let self else {
                                return .failure(RemoteControlError.unsupported)
                            }
                            guard let descriptor = await MainActor.run(body: {
                                self.resolveModelDescriptor(for: modelId)
                            }) else {
                                return .failure(
                                    RemoteControlError.invalidSetting(
                                        "Unknown model '\(modelId)'"))
                            }
                            await self.downloadModel(descriptor)
                            return await MainActor.run {
                                self.downloadedModelIDs.contains(descriptor.id)
                                    ? .success(())
                                    : .failure(
                                        RemoteControlError.invalidSetting(
                                            "Model '\(modelId)' did not finish downloading"))
                            }
                        },
                        ensureLoaded: { [weak self] modelId in
                            guard let self else {
                                return .failure(RemoteControlError.unsupported)
                            }
                            guard let descriptor = await MainActor.run(body: {
                                self.resolveModelDescriptor(for: modelId)
                            }) else {
                                return .failure(
                                    RemoteControlError.invalidSetting(
                                        "Unknown model '\(modelId)'"))
                            }
                            await self.loadModel(descriptor)
                            return await MainActor.run {
                                switch self.engineStatus {
                                case .ready(let loaded) where loaded.id == descriptor.id:
                                    return .success(())
                                case .error(let message):
                                    return .failure(RemoteControlError.invalidSetting(message))
                                default:
                                    return .failure(
                                        RemoteControlError.invalidSetting(
                                            "Model '\(modelId)' did not finish loading"))
                                }
                            }
                        }
                    )
                }
            )
        }
        let clusterMgr = self.clusterManager
        let controlBridge = RemoteControlBridge(appState: self)
        let server = LocalHTTPServer(
            engine: engine,
            port: serverPort,
            apiKeyStore: apiKeyStore,
            allowNetworkAccess: allowNetworkAccess,
            controller: controlBridge,
            desktopController: controlBridge,
            pinController: controlBridge,
            peerModelProvider: {
                var models: [(id: String, ownedBy: String)] = []
                for peer in wanMgr.state.connectedPeers {
                    for model in peer.loadedModels {
                        models.append((id: model, ownedBy: "wan:\(peer.displayName)"))
                    }
                }
                for peer in wanMgr.state.discoveredPeers {
                    for model in peer.capabilities.loadedModels {
                        models.append((id: model, ownedBy: "wan:\(peer.displayName)"))
                    }
                }
                for peer in await clusterMgr.topology.connectedPeers {
                    for model in peer.loadedModels {
                        models.append((id: model, ownedBy: "lan:\(peer.deviceInfo.name)"))
                    }
                }
                return models
            },
            onRequestCompleted: { [weak self] tokenCount in
                await MainActor.run {
                    self?.totalRequestsServed += 1
                    self?.totalTokensGenerated += tokenCount
                }
            }
        )
        // Retry the bind instead of giving up silently: after an update
        // the pre-swap process can still hold :11435 while it drains
        // (#335), and a single failed bind otherwise leaves this build
        // listenerless for the life of the process while isServerRunning
        // claims otherwise. The window must exceed the stale-image
        // watchdog's worst-case drain (30s poll + 20s terminate ladder =
        // 50s): 16 x 5s = 80s. The 0950 rollout proved the shorter 40s
        // window real - air's old GUI held :11435 past it and the
        // replacement went listenerless until restarted.
        Task.detached { [weak self] in
            for attempt in 1...16 {
                do {
                    try await server.start()
                    return
                } catch {
                    FileHandle.standardError.write(Data(
                        "local API server start attempt \(attempt) failed: \(error.localizedDescription)\n".utf8))
                    try? await Task.sleep(nanoseconds: 5_000_000_000)
                }
            }
            await MainActor.run { self?.isServerRunning = false }
        }

        startServerTruthReconciliation()
    }

    /// Starts the 60s server-truth reconciliation loop. Only meaningful for
    /// connect-only rapid-mlx (the inference server is managed outside the
    /// app - brew services, launchd, hand-rolled nohup - so app state can
    /// drift from what the server is actually serving). Idempotent.
    private func startServerTruthReconciliation() {
        serverTruthTask?.cancel()
        serverTruthTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 60 * 1_000_000_000)
                guard let self, !Task.isCancelled else { return }
                self.reconcileRapidMLXServerTruth()
                self.reconcileLlamaCppServerTruth()
            }
        }
    }

    /// One reconciliation tick: probe the externally managed rapid-mlx
    /// server and make advertised state follow server truth.
    ///
    /// - Server serving a model: adopt the provider's fresh status and
    ///   re-advertise when the advertised model set changed (covers the
    ///   operator swapping models out-of-band).
    /// - Server unreachable: clear the advertisement so the gateway stops
    ///   routing inference to a dead backend. The advertisement stays
    ///   cleared until a later tick finds the server healthy again.
    private func reconcileRapidMLXServerTruth() {
        guard inferenceBackend == .rapidMLX, !rapidMLXManageSubprocess else { return }
        // Never clobber a load in flight (same transient-state rule as
        // syncAdvertisedLoadedModels).
        if case .loadingModel = engineStatus { return }
        Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                try await self.rapidMLXProvider.refreshFromServer()
                let serverStatus = await self.rapidMLXProvider.status
                let serverAdvertised = self.advertisedLoadedModels(for: serverStatus)
                guard serverAdvertised != self.advertisedLoadedModels(for: self.engineStatus) else { return }
                Self.wanLog("server-truth: rapid-mlx serving \(serverAdvertised); updating engine status and re-advertising")
                self.engineStatus = serverStatus
                self.syncAdvertisedLoadedModels()
            } catch {
                if self.advertisedLoadedModels(for: self.engineStatus).isEmpty {
                    Self.wanLog("server-truth: rapid-mlx server unreachable (\(error.localizedDescription)); advertisement already empty")
                    return
                }
                Self.wanLog("server-truth: rapid-mlx server unreachable (\(error.localizedDescription)); clearing advertisement")
                self.engineStatus = .idle
                self.syncAdvertisedLoadedModels()
            }
        }
    }

    /// One reconciliation tick for the llama.cpp lane: probe the local
    /// llama-server and make advertised state follow server truth,
    /// mirroring reconcileRapidMLXServerTruth. The app spawns this
    /// server itself, but it can still die out from under us (fleet
    /// operators boot out launchd jobs, OOM killer, manual pkill).
    /// Without a probe the provider reports .ready forever and every
    /// WAN sync re-advertises a model whose backend is dead - the
    /// gateway then flaps the model's supply band as it re-adds and
    /// prunes the ghost (#338).
    private func reconcileLlamaCppServerTruth() {
        guard inferenceBackend == .llamaCpp else { return }
        // Never clobber a load in flight (same transient-state rule as
        // syncAdvertisedLoadedModels).
        if case .loadingModel = engineStatus { return }
        Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                try await self.llamaCppProvider.refreshFromServer()
                let serverStatus = await self.llamaCppProvider.status
                let serverAdvertised = self.advertisedLoadedModels(for: serverStatus)
                guard serverAdvertised != self.advertisedLoadedModels(for: self.engineStatus) else { return }
                Self.wanLog("server-truth: llama.cpp serving \(serverAdvertised); updating engine status and re-advertising")
                self.engineStatus = serverStatus
                self.syncAdvertisedLoadedModels()
            } catch {
                if self.advertisedLoadedModels(for: self.engineStatus).isEmpty {
                    return
                }
                Self.wanLog("server-truth: llama-server unreachable (\(error.localizedDescription)); clearing advertisement")
                self.engineStatus = .idle
                self.syncAdvertisedLoadedModels()
            }
        }
    }

    public func refreshStatus() async {
        if inferenceBackend == .exo {
            try? await exoProvider.refreshSelection()
        }

        engineStatus = await engine.status
        selectedModel = await engine.loadedModel

        if inferenceBackend == .exo {
            exoAvailableModels = await exoProvider.availableModelIDs
            exoRunningModels = await exoProvider.runningModelIDs
            exoStatusMessage = await exoProvider.connectionSummary
        } else {
            exoAvailableModels = []
            exoRunningModels = []
            exoStatusMessage = "Exo not in use"
        }

        syncAdvertisedLoadedModels()
    }

    /// Send credits to a connected peer
    public func sendCredits(amount: Double, to peerID: UUID, memo: String? = nil) async -> Bool {
        let peerNodeID = peerID.uuidString
        let success = await wallet.sendTransfer(amount: amount, toPeer: peerNodeID, memo: memo)
        guard success else { return false }

        let payload = USDCTransferPayload(
            senderNodeID: Self.stableNodeID(),
            senderDeviceName: ProcessInfo.processInfo.hostName,
            amount: amount,
            memo: memo
        )
        do {
            try await clusterManager.sendCreditTransfer(to: peerID, payload: payload)
            return true
        } catch {
            return false
        }
    }

    // MARK: - Cluster (LAN)

    private func toggleCluster() {
        if clusterEnabled {
            enableCluster()
        } else {
            disableCluster()
        }
    }

    private func enableCluster() {
        modelManager.peerModelSource = clusterManager
        clusterManager.throttleLevelProvider = { [throttler = self.throttler] in throttler.throttleLevel.rawValue }
        clusterManager.updateAuthenticatedUserID(authManager?.currentUser?.id)
        clusterManager.enable()
        syncLANPeersToWAN()
        Task { await applyInferenceBackendSelection() }
        clusterManager.scanForPeers()
    }

    private func disableCluster() {
        clusterManager.disable()
        modelManager.peerModelSource = nil
        wanManager.lanPeerNodeIDs = []
        Task { await applyInferenceBackendSelection() }
    }

    private func syncAdvertisedLoadedModels() {
        let loadedModels = advertisedLoadedModels(for: engineStatus)

        // A model load/reload in progress is a transient state: the previous
        // advertisement must stand until a stable state (.ready, or .idle
        // from an explicit unload) replaces it. Pushing [] here erases the
        // node from the gateway catalog, and because the gateway's discover
        // upsert overwrites capabilities wholesale, the periodic relay
        // re-register then keeps advertising [] until the next positive
        // sync — the fleet-wide catalog flap.
        if loadedModels.isEmpty, case .loadingModel = engineStatus {
            Self.wanLog("syncAdvertised: skipping empty advertisement while a model load is in progress")
            return
        }

        // On the exo backend, a Teale instance is a thin proxy to a cluster
        // that may be hosting multiple models simultaneously. Advertise ALL
        // of them to the gateway, not just the one ExoProvider happens to
        // have selected via exo_preferred_model_id — otherwise the fleet
        // sees only one supplier even when two or more are available.
        if inferenceBackend == .exo {
            Task {
                let runningSlugs = await self.exoAdvertisedRunningModelSlugs()
                let merged = Array(Set(loadedModels + runningSlugs)).sorted()
                self.clusterManager.updateLocalLoadedModels(merged)
                if self.wanEnabled {
                    Self.wanLog("syncAdvertised: exo merged models to WAN: \(merged) (engine=\(loadedModels), exo_running=\(runningSlugs))")
                    await self.wanManager.updateLocalLoadedModels(merged)
                } else {
                    Self.wanLog("syncAdvertised: exo merged but WAN disabled (models=\(merged))")
                }
                await self.refreshCompilerModels()
            }
            return
        }

        clusterManager.updateLocalLoadedModels(loadedModels)
        if wanEnabled {
            let models = loadedModels
            Task {
                Self.wanLog("syncAdvertised: updating WAN loaded models to \(models)")
                await wanManager.updateLocalLoadedModels(models)
            }
        } else {
            Self.wanLog("syncAdvertised: WAN not enabled, skipping (models=\(loadedModels))")
        }

        // Refresh compiler's available models whenever local/peer models change
        Task { await refreshCompilerModels() }
    }

    /// Returns canonical OpenRouter slugs for every model the local exo is
    /// currently running, dropping models that don't resolve to a catalog
    /// entry (because advertising a non-canonical slug would mismatch
    /// gateway-side per_model_floor matching). Used by syncAdvertisedLoadedModels
    /// in exo mode to advertise the full set.
    private func exoAdvertisedRunningModelSlugs() async -> [String] {
        let runningIDs = await exoProvider.runningModelIDs
        return runningIDs.compactMap { modelID in
            modelDescriptorForExternalID(modelID).openrouterId
        }
    }

    private func recordRemoteInferenceSettlement(_ record: ClusterProvider.RemoteGenerationRecord) async {
        guard let model = resolveModelDescriptor(for: record.modelID) else {
            return
        }

        let amount = InferencePricing.cost(tokenCount: record.tokenCount, model: model)
        let peerNodeID = record.peer.id.uuidString
        let sameOwner = isSameOwner(peer: record.peer)
        let requesterNodeID = Self.stableNodeID()
        let requesterName = ProcessInfo.processInfo.hostName
        let memo = "LAN inference settlement for \(record.tokenCount) tokens of \(model.name)"
        let payload = USDCTransferPayload(
            senderNodeID: requesterNodeID,
            senderDeviceName: requesterName,
            amount: amount.value,
            memo: memo,
            modelID: model.id,
            tokenCount: record.tokenCount
        )

        do {
            try await clusterManager.sendCreditTransfer(to: record.peer.id, payload: payload)
        } catch {
            return
        }

        let transferDescription = "Sent \(amount.description) to \(record.peer.deviceInfo.name) for \(record.tokenCount) tokens of \(model.name)"
        await wallet.recordTransferDebit(
            amount: amount,
            toPeer: peerNodeID,
            description: transferDescription,
            modelID: model.id,
            tokenCount: record.tokenCount
        )

        if sameOwner {
            let refundDescription = "Refunded internal LAN inference settlement with \(record.peer.deviceInfo.name) (same account)"
            await wallet.recordAdjustmentCredit(
                amount: amount,
                description: refundDescription,
                peerNodeID: peerNodeID,
                modelID: model.id,
                tokenCount: record.tokenCount
            )
        }
    }

    private func resolveModelDescriptor(for modelID: String?) -> ModelDescriptor? {
        guard let modelID, !modelID.isEmpty else {
            return nil
        }

        return modelDescriptorForExternalID(modelID)
    }

    private func isInferenceSettlement(_ payload: USDCTransferPayload) -> Bool {
        payload.modelID != nil || payload.tokenCount != nil
    }

    private func isSameOwner(peer: PeerInfo) -> Bool {
        guard let authManager, let currentUser = authManager.currentUser else {
            return false
        }

        if let ownerUserID = peer.ownerUserID {
            return ownerUserID == currentUser.id
        }

        return authManager.devices.contains { device in
            guard device.userID == currentUser.id else { return false }
            guard device.deviceName == peer.deviceInfo.name else { return false }

            if let chipName = device.chipName,
               chipName != peer.deviceInfo.hardware.chipName {
                return false
            }

            if let ramGB = device.ramGB,
               ramGB != Int(peer.deviceInfo.hardware.totalRAMGB) {
                return false
            }

            return true
        }
    }

    /// Tell WANManager which peers are reachable on LAN so it skips them for WAN auto-connect.
    private func syncLANPeersToWAN() {
        let lanIDs = Set(clusterManager.peerIDs().map(\.uuidString))
        wanManager.lanPeerNodeIDs = lanIDs
    }

    private func canonicalAdvertisedID(for descriptor: ModelDescriptor) -> String? {
        if let advertised = descriptor.advertisedId?.trimmingCharacters(in: .whitespacesAndNewlines),
           !advertised.isEmpty {
            return advertised
        }

        // Catalog entries carry their slug explicitly; nil means local-only.
        // Never recover one by fuzzy matching (two entries can share a repo).
        if ModelCatalog.allModels.contains(where: { $0.id == descriptor.id }) {
            return nil
        }

        let candidates = [
            descriptor.huggingFaceRepo,
            URL(fileURLWithPath: descriptor.huggingFaceRepo).lastPathComponent,
            descriptor.id,
            descriptor.name,
        ]

        for candidate in candidates {
            let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }

            if let known = ModelCatalog.allModels.first(where: { $0.matchesIdentifier(trimmed) }),
               let advertised = known.openrouterId?.trimmingCharacters(in: .whitespacesAndNewlines),
               !advertised.isEmpty {
                return advertised
            }

            if let advertised = ModelCatalog.openrouterIdForFilename(trimmed)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !advertised.isEmpty {
                return advertised
            }

            if let advertised = OpenRouterIdResolver.resolve(filename: trimmed)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !advertised.isEmpty {
                return advertised
            }
        }

        return nil
    }

    /// True when this device currently advertises `model` as servable (engine
    /// or adopted server-truth). Used by PIN chat to short-circuit
    /// self-provision locally instead of Noise-dialing its own endpoints.
    /// Descriptor of the currently loaded model, if the engine has one.
    private var loadedModelDescriptor: ModelDescriptor? {
        switch engineStatus {
        case .ready(let model), .generating(let model, _):
            return model
        default:
            return nil
        }
    }

    public func servesModelLocally(_ model: String) -> Bool {
        // Match against EVERY identifier of the loaded descriptor (canonical
        // slug, raw GGUF id, HF repo, display name) via the shared
        // identifier matcher. The PIN path used to exact-match only the
        // single canonical advertised id, which silently WAN-routed
        // requests for a locally loaded model under any of its other
        // aliases (e.g. the raw "gguf-…" id).
        guard let descriptor = loadedModelDescriptor else { return false }
        return descriptor.matchesIdentifier(model)
    }

    /// One-line routing context for [PINLocal] decision logs.
    public func servingDecisionContext() -> String {
        guard let descriptor = loadedModelDescriptor else { return "engine: no model loaded" }
        return "engine: loaded \(descriptor.id) identifiers=\(descriptor.identifiers.joined(separator: "|"))"
    }

    /// Stream a completion from this device's own serving provider (the same
    /// path the WAN inference lane uses, including externally-managed
    /// rapid-mlx stacks adopted via server-truth).
    public func generateLocalCompletionStream(
        request: ChatCompletionRequest
    ) -> AsyncThrowingStream<ChatCompletionChunk, Error> {
        currentServingProvider().generate(request: request)
    }

    private func advertisedLoadedModels(for status: EngineStatus) -> [String] {
        let descriptor: ModelDescriptor?
        switch status {
        case .ready(let model), .generating(let model, _):
            descriptor = model
        default:
            descriptor = nil
        }

        guard let descriptor else { return [] }
        if let advertised = canonicalAdvertisedID(for: descriptor) {
            if descriptor.openrouterId != advertised {
                Self.wanLog("Recovered WAN advertised id \(advertised) for descriptor \(descriptor.id)")
            }
            return [advertised]
        }

        Self.wanLog("syncAdvertised: descriptor \(descriptor.id) has no recoverable openrouterId; skipping advertisement")
        return []
    }

    // MARK: - WAN P2P

    private func toggleWAN() {
        if wanEnabled {
            enableWAN()
        } else {
            disableWAN()
        }
    }

    private func enableWAN() {
        fleetWANRetryTask?.cancel()
        fleetWANRetryTask = nil
        let relayURLString = wanRelayURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let relayURL = validatedWANRelayURL(from: relayURLString) else {
            wanLastError = "Enter a valid relay WebSocket URL before enabling WAN."
            setWANEnabled(false)
            return
        }

        wanLastError = nil
        isWANBusy = true

        // Capture values needed off the main actor to avoid blocking it during network ops.
        let hw = hardware
        let hostName = ProcessInfo.processInfo.hostName
        let loadedModels = selectedModel.flatMap { descriptor in
            canonicalAdvertisedID(for: descriptor).map { [$0] }
        } ?? []

        // Run network-heavy work off the main actor so API endpoints remain responsive.
        Task.detached { [weak self] in
            do {
                let identityResolution = try Self.resolveCanonicalWANIdentity()
                let config = WANConfig(
                    relayServerURLs: [relayURL],
                    identity: identityResolution.identity,
                    displayName: hostName
                )
                let deviceInfo = DeviceInfo(
                    name: hostName,
                    hardware: hw,
                    loadedModels: loadedModels
                )

                guard let self else { return }
                try Self.acquireWANProcessLock()
                try await self.wanManager.enable(config: config, localDeviceInfo: deviceInfo)

                // Check if relay actually connected — enable() doesn't throw on relay failure
                let relayStatus = self.wanManager.state.relayStatus
                let diagnostics = self.wanManager.enableDiagnostics

                await MainActor.run {
                    self.isWANBusy = false
                    self.fleetWANRetryDelay = 30
                    if relayStatus == .connected {
                        if identityResolution.replacedLegacyIdentity,
                           let previousStoredNodeID = identityResolution.previousStoredNodeID {
                            self.wanLastError = "Migrated WAN identity from \(previousStoredNodeID.prefix(12))... to gateway wallet \(identityResolution.identity.nodeID.prefix(12))...."
                        } else {
                            self.wanLastError = nil
                        }
                    } else {
                        // Only surface relay failures — STUN failures are non-fatal (relay fallback works)
                        let relayFailures = diagnostics.filter { $0.contains("FAILED") && $0.contains("Relay") }
                        if !relayFailures.isEmpty {
                            self.wanLastError = relayFailures.joined(separator: "; ")
                        } else {
                            self.wanLastError = "Relay not connected (\(relayStatus.rawValue))"
                        }
                    }
                }
                await self.applyInferenceBackendSelection()

                // Sync loaded models to WAN now that it's enabled
                // (model may have loaded before WAN was turned on)
                let currentEngineStatus = await MainActor.run(body: { String(describing: self.engineStatus) })
                let loadedModels = await MainActor.run {
                    self.advertisedLoadedModels(for: self.engineStatus)
                }
                AppState.wanLog("Syncing loaded models after WAN enable: engineStatus=\(currentEngineStatus) loadedModels=\(loadedModels)")
                await self.wanManager.updateLocalLoadedModels(loadedModels)
            } catch {
                let msg = error.localizedDescription
                guard let self else { return }
                let fleetMode = Self.isFleetSupplyMode
                await MainActor.run {
                    self.wanLastError = msg
                    self.isWANBusy = false
                    if !fleetMode {
                        // Interactive toggle: snap off to signal the failure.
                        // Fleet keeps the intent persisted instead - see
                        // scheduleFleetWANEnableRetry.
                        self.setWANEnabled(false)
                    }
                }
                await self.wanManager.disable()
                if fleetMode {
                    await MainActor.run { self.scheduleFleetWANEnableRetry(reason: msg) }
                } else {
                    await self.applyInferenceBackendSelection()
                }
            }
        }
    }

    /// Fleet supply must not go silently dark: a failed enableWAN (relay
    /// unreachable at boot, transient network, identity hiccup) previously
    /// erased teale.wanEnabled and left the box off the network until a
    /// human noticed - the failure class behind the Sep 5 64/96 outage.
    /// In fleet mode keep the intent and retry with backoff (30s doubling
    /// to a 10m cap, unbounded) while it stays on; an explicit toggle-off
    /// (toggleWAN -> disableWAN) cancels the retry.
    private func scheduleFleetWANEnableRetry(reason: String) {
        fleetWANRetryTask?.cancel()
        guard wanEnabled else { return }
        let delay = fleetWANRetryDelay
        fleetWANRetryDelay = min(fleetWANRetryDelay * 2, 600)
        Self.wanLog("fleet WAN enable failed (\(reason)); retrying in \(Int(delay))s")
        fleetWANRetryTask = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
            guard !Task.isCancelled else { return }
            guard let self, self.wanEnabled else { return }
            guard self.wanManager.state.relayStatus != .connected else { return }
            Self.wanLog("retrying fleet WAN enable...")
            self.enableWAN()
        }
    }

    /// Primary non-loopback IPv4 for PIN endpoint advertisement.
    nonisolated static func primaryLANAddress() -> String? {
        localPrivateIPv4s().first
    }

    /// All non-loopback private IPv4 addresses, most-preferred first. Peers
    /// dial these in order, so a Mac reachable on both a physical LAN and a
    /// Tailscale overlay advertises both — same-subnet peers use the LAN
    /// address, cross-subnet/remote peers use the Tailscale (CGNAT) one.
    /// Mirrors the node's endpoint gathering so cross-subnet PIN dial works.
    nonisolated static func localPrivateIPv4s() -> [String] {
        var lan: [String] = []       // RFC1918 physical LAN
        var tailscale: [String] = [] // 100.64.0.0/10 CGNAT (Tailscale)
        var interfaceList: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&interfaceList) == 0 else { return [] }
        defer { freeifaddrs(interfaceList) }
        var cursor = interfaceList
        while let interface = cursor {
            defer { cursor = interface.pointee.ifa_next }
            guard let addr = interface.pointee.ifa_addr,
                addr.pointee.sa_family == UInt8(AF_INET),
                (interface.pointee.ifa_flags & UInt32(IFF_LOOPBACK)) == 0
            else { continue }
            var host = [CChar](repeating: 0, count: Int(NI_MAXHOST))
            guard getnameinfo(
                addr, socklen_t(addr.pointee.sa_len), &host, socklen_t(host.count),
                nil, 0, NI_NUMERICHOST) == 0
            else { continue }
            let ip = String(cString: host)
            let octets = ip.split(separator: ".").compactMap { Int($0) }
            guard octets.count == 4 else { continue }
            if ip.hasPrefix("10.") || ip.hasPrefix("192.168.")
                || (octets[0] == 172 && (16...31).contains(octets[1])) {
                lan.append(ip)
            } else if octets[0] == 100 && (64...127).contains(octets[1]) {
                tailscale.append(ip)
            }
        }
        // Physical LAN first (fast, same-subnet), then Tailscale overlay.
        return lan + tailscale
    }

    /// File descriptor holding the WAN single-instance lock, -1 when not held.
    nonisolated(unsafe) private static var wanProcessLockFD: Int32 = -1

    /// GUI and fleet-supply share one WAN identity (GatewayIdentity) and
    /// therefore one relay nodeID. Two live processes on one machine fight
    /// over the relay registration (the relay replaces the old socket per
    /// nodeID with a 1012 close): every flap routes inbound replies to
    /// whichever socket registered last, blackholing the other process's
    /// sessions - the exit-lane half-duplex wedge. Take an exclusive flock
    /// in the shared data dir; the loser refuses WAN with a clear error.
    /// flock releases automatically on process death, so there is no
    /// stale-lock state to clean up.
    nonisolated static func acquireWANProcessLock() throws {
        if wanProcessLockFD >= 0 { return }
        let dir = FileManager.default.urls(
            for: .applicationSupportDirectory, in: .userDomainMask
        )[0].appendingPathComponent("Teale", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let path = dir.appendingPathComponent("wan-process.lock").path
        let fd = open(path, O_CREAT | O_RDWR, 0o644)
        guard fd >= 0 else { return }  // no filesystem, no lock - don't block WAN on that
        if flock(fd, LOCK_EX | LOCK_NB) != 0 {
            let holder = (try? String(contentsOfFile: path, encoding: .utf8))?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? "unknown"
            close(fd)
            throw WANError.relayConnectionFailed(
                "another Teale process on this Mac already serves this identity (pid \(holder)) - quit the Teale app or the fleet-supply process before enabling supply here")
        }
        ftruncate(fd, 0)
        let holder = "\(ProcessInfo.processInfo.processIdentifier)"
        _ = holder.withCString { write(fd, $0, strlen($0)) }
        wanProcessLockFD = fd
    }

    nonisolated static func canonicalWANIdentity() throws -> WANNodeIdentity {
        try WANNodeIdentity(privateKeyData: GatewayIdentity.shared.privateKeyRawRepresentation)
    }

    nonisolated static func resolveCanonicalWANIdentity(
        gatewayIdentity: GatewayIdentity = .shared,
        identityFileURL: URL = WANNodeIdentity.identityFileURL
    ) throws -> CanonicalWANIdentityResolution {
        let canonicalIdentity = try WANNodeIdentity(privateKeyData: gatewayIdentity.privateKeyRawRepresentation)
        let previousStoredNodeID = try? WANNodeIdentity.loadFromFile(at: identityFileURL).nodeID
        if previousStoredNodeID != canonicalIdentity.nodeID {
            try WANNodeIdentity.saveToFile(canonicalIdentity, at: identityFileURL)
        }
        return CanonicalWANIdentityResolution(
            identity: canonicalIdentity,
            previousStoredNodeID: previousStoredNodeID
        )
    }

    private func disableWAN(clearError: Bool = true) {
        fleetWANRetryTask?.cancel()
        fleetWANRetryTask = nil
        isWANBusy = false
        if clearError {
            wanLastError = nil
        }
        Task {
            await wanManager.disable()
            await applyInferenceBackendSelection()
        }
    }

    private func validatedWANRelayURL(from string: String) -> URL? {
        guard let url = URL(string: string),
              let scheme = url.scheme?.lowercased(),
              ["ws", "wss"].contains(scheme),
              url.host != nil
        else {
            return nil
        }
        return url
    }

    private func setWANEnabled(_ enabled: Bool) {
        isUpdatingWANToggle = true
        wanEnabled = enabled
        isUpdatingWANToggle = false
    }

    @ObservationIgnored private var audioTranscribeStarted = false

    /// The existing audio switch enables the elected supplier profile. Qwen
    /// requires an explicit profile and owns the endpoint even if loading fails.
    private func startAudioTranscribeIfConfigured() {
        // initializeAsync runs more than once (app start and each window
        // open); load the model once.
        guard !audioTranscribeStarted else { return }
        guard let config = WhisperKitTranscriber.Configuration.fromEnvironment() else { return }
        audioTranscribeStarted = true
        let wan = wanManager
        guard let profile = wan.audioProfile else { return }
        if profile == .qwenMandarin {
            // Offered after the first start and after each supervised restart;
            // withdrawn at once when a worker fails or is switched off.
            let runner = QwenASRTranscriber(didStart: { runner in
                let receiver = AudioTranscribeReceiver(transcriber: runner, jobTimeout: 28, profile: profile,
                                                       isReady: { runner.isReady })
                Task { await wan.setAudioReceiver(receiver) }
            }, didStop: {
                Task { await wan.setAudioReceiver(nil) }
            })
            Task.detached(priority: .utility) {
                do {
                    try await runner.load()
                } catch {
                    Self.wanLog("Audio: Qwen unavailable")
                }
            }
            return
        }
        Task.detached(priority: .utility) {
            let runner = WhisperKitTranscriber(configuration: config)
            let started = Date()
            do {
                try await runner.load()
                await wan.setAudioReceiver(AudioTranscribeReceiver(transcriber: runner))
                Self.wanLog("Audio: Whisper model loaded in \(Int(Date().timeIntervalSince(started) * 1000)) ms; advertising \(AudioTranscribeV1.capability)")
            } catch {
                await wan.setAudioReceiver(nil)
                Self.wanLog("Audio: Whisper model failed to load (\(type(of: error))); \(AudioTranscribeV1.capability) not advertised")
            }
        }
    }

    /// Unbuffered stderr log for WAN diagnostics (visible even when stdout is redirected to a file).
    nonisolated static func wanLog(_ message: String) {
        let line = "[WAN] \(message)\n"
        FileHandle.standardError.write(Data(line.utf8))
    }

    private func stableInstallNodeID() -> String {
        if let existing = UserDefaults.standard.string(forKey: Preferences.installNodeID) {
            return existing
        }

        let generated = UUID().uuidString
        UserDefaults.standard.set(generated, forKey: Preferences.installNodeID)
        return generated
    }

    private func currentServingProvider() -> any InferenceProvider {
        currentBaseProvider
    }

    private var normalizedExoPreferredModelID: String? {
        let trimmed = exoPreferredModelID.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private var currentBaseProvider: any InferenceProvider {
        switch inferenceBackend {
        case .localMLX:
            return localProvider
        case .exo:
            return exoProvider
        case .llamaCpp:
            return llamaCppProvider
        case .ds4:
            return ds4Provider
        case .rapidMLX:
            return rapidMLXProvider
        }
    }

    private func buildActiveInferenceProvider() -> any InferenceProvider {
        var provider: any InferenceProvider = currentBaseProvider

        var clusterProvider: ClusterProvider?
        if clusterEnabled {
            let cp = ClusterProvider(
                localProvider: provider,
                clusterManager: clusterManager,
                onRemoteGenerationCompleted: { [weak self] record in
                    await self?.recordRemoteInferenceSettlement(record)
                }
            )
            clusterProvider = cp
            provider = cp
        }

        var wanProvider: WANProvider?
        if wanEnabled {
            let wp = WANProvider(localProvider: provider, wanManager: wanManager)
            wanProvider = wp
            provider = wp
        }

        // Wrap in Compiler for model-agnostic inference
        let localBase = currentBaseProvider
        let capturedClusterProvider = clusterProvider
        let capturedWANProvider = wanProvider
        let capturedWANManager = wanManager

        let dispatchFn: TargetedDispatchFn = { request, model in
            if model.deviceID == nil {
                // Local device
                return try await localBase.generateFull(request: request)
            }

            // Try LAN peer
            if let cp = capturedClusterProvider,
               let peer = await cp.peer(byID: model.deviceID!) {
                return try await cp.generateFull(onPeer: peer, request: request)
            }

            // Try WAN peer
            if let wp = capturedWANProvider {
                let nodeID = model.deviceID!.uuidString.lowercased()
                if capturedWANManager.connectedPeers(byNodeID: nodeID) != nil {
                    return try await wp.generateFull(onPeerNodeID: nodeID, request: request)
                }
            }

            // Peer not found — let the chain handle it
            throw CompilationError.subTaskFailed(subTaskID: UUID(), error: "Device \(model.deviceID?.uuidString ?? "unknown") not reachable")
        }

        let comp = Compiler(
            compilerProvider: localBase,
            fallbackProvider: provider,
            synthesisProvider: provider,
            dispatchFn: dispatchFn,
            onCompilationCompleted: { [weak self] contributions in
                await self?.recordCompilationContributions(contributions)
            }
        )
        self.compiler = comp
        provider = comp

        // Refresh available models for the compiler
        Task { [weak self] in
            await self?.refreshCompilerModels()
        }

        return provider
    }

    // MARK: - Compiler Model Refresh

    private func refreshCompilerModels() async {
        guard let compiler else { return }

        let localModel = await engine.loadedModel
        let lanPeers = Array(clusterManager.topology.connectedPeers)
        let wanPeers = wanManager.state.connectedPeers

        let models = NetworkModelCollector.collect(
            localModel: localModel,
            localHardware: hardware,
            lanPeers: lanPeers,
            wanPeers: wanPeers
        )

        await compiler.updateAvailableModels(models)
    }

    private func recordCompilationContributions(_ contributions: [ContributionRecord]) {
        // Log compilation contributions for future credit settlement
        for contribution in contributions {
            totalTokensGenerated += contribution.tokenCount
        }
    }

    private func applyInferenceBackendSelection() async {
        await exoProvider.updateConfiguration(
            baseURLString: exoBaseURL,
            preferredModelID: normalizedExoPreferredModelID
        )
        await llamaCppProvider.updateConfiguration(
            binaryPath: llamaCppBinaryPath
        )
        await ds4Provider.updateConfiguration(
            binaryPath: ds4BinaryPath
        )
        await rapidMLXProvider.updateConfiguration(
            binaryPath: rapidMLXBinaryPath,
            port: rapidMLXPort,
            host: "0.0.0.0",
            modelAlias: rapidMLXModelAlias.isEmpty ? nil : rapidMLXModelAlias,
            manageSubprocess: rapidMLXManageSubprocess
        )
        let provider = buildActiveInferenceProvider()
        await engine.setProvider(provider)
        await refreshStatus()
    }
}

// MARK: - App View

public enum AppView: Hashable {
    case dashboard
    case chat
    case models
    case cluster
    case wan
    case wallet
    case agents
    case devices
    case settings
}

// MARK: - User Mode

/// How the user wants to engage with Teale. Picked in the welcome flow on first
/// launch; determines whether the chat UI is shown and whether this Mac
/// contributes compute back to the network.
public enum UserMode: String, CaseIterable, Hashable, Sendable, Codable {
    /// Earn-only. This Mac supplies compute; chat UI is hidden. Default for
    /// someone who installed Teale because they want to sell idle cycles.
    case supplyOnly
    /// Supply + local OpenAI-compatible API on port 11435. Chat UI hidden —
    /// for developers using their Mac as a backend without needing the chat
    /// surface.
    case supplyAndAPI
    /// The full experience: supply + chat + API. What pre-onboarding users had.
    case full

    public var chatEnabled: Bool { self == .full }
    public var suppliesCompute: Bool { true }   // all three modes supply by default
}

public enum AppAppearance: String, CaseIterable, Hashable, Identifiable, Sendable {
    case system
    case light
    case dark

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .system: return "System"
        case .light: return "Light"
        case .dark: return "Dark"
        }
    }
}

public enum InferenceBackend: String, CaseIterable, Hashable, Identifiable {
    case localMLX = "local_mlx"
    case llamaCpp = "llama_cpp"
    case exo = "exo"
    case ds4 = "ds4"
    case rapidMLX = "rapid_mlx"

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .localMLX:
            return "Local MLX"
        case .llamaCpp:
            return "llama.cpp"
        case .exo:
            return "Exo Gateway"
        case .ds4:
            return "DS4"
        case .rapidMLX:
            return "Rapid-MLX"
        }
    }
}
