import Combine
import Foundation
import KitharaFFI

#if canImport(AVFoundation) && (os(iOS) || os(tvOS) || os(watchOS) || targetEnvironment(macCatalyst))
import AVFoundation
#endif

/// A queue-based audio player with Combine-driven observation.
///
/// Thin wrapper over the Rust `AudioPlayer`. All state lives in Rust —
/// Swift queries it on demand via ``snapshot`` or receives push
/// updates through ``eventPublisher``.
///
/// ```swift
/// let player = KitharaPlayer()
/// let item = KitharaPlayerItem(url: "https://example.com/song.mp3")
/// try player.insert(item)
/// player.play()
/// ```
///
/// `open` for additive subclassing (extra state, methods, protocol
/// conformances). Methods stay `public`, not `open`, so transport behavior
/// cannot be overridden. Subclasses must preserve the `@unchecked Sendable`
/// contract: do not add non-`Sendable` mutable state.
open class KitharaPlayer: KitharaPlayerProtocol, @unchecked Sendable {
    /// Convenience alias for the queue's item type, ``KitharaPlayerItem``.
    public typealias Item = KitharaPlayerItem

    private let _inner: AudioPlayer
    private let _eventSubject = PassthroughSubject<FfiPlayerEvent, Never>()
    private let _commandErrorSubject = PassthroughSubject<KitharaPlayerError, Never>()
    private let _currentItemSubject = CurrentValueSubject<KitharaPlayerItem?, Never>(nil)
    private var _eventCancellable: AnyCancellable?
#if canImport(AVFoundation) && (os(iOS) || os(tvOS) || os(watchOS) || targetEnvironment(macCatalyst))
    private var _audioSessionCancellables = Set<AnyCancellable>()
    private let _pausedByInterruption = LockedValue(false)
#endif

    // MARK: - Event stream

    /// Single stream of all player events from Rust.
    public var eventPublisher: AnyPublisher<PlayerEvent, Never> {
        _eventSubject
            .compactMap { [weak self] event in self?.playerEvent(from: event) }
            .eraseToAnyPublisher()
    }

    private func playerEvent(from event: FfiPlayerEvent) -> PlayerEvent? {
        switch event {
        case .synchronizationChanged(let state):
            return .synchronizationChanged(synchronization(from: state))
        case .sessionTempoChanged(let beatsPerMinute):
            return .sessionTempoChanged(beatsPerMinute: beatsPerMinute)
        case .timeChanged(let seconds):
            return .timeChanged(seconds: seconds)
        case .rateChanged(let rate):
            return .rateChanged(rate: rate)
        case .currentItemChanged(let itemId):
            return .currentItemChanged(itemId: itemId.flatMap(audioId(for:)))
        case .statusChanged(let status):
            return .statusChanged(status: PlayerStatus(ffi: status))
        case .timeControlStatusChanged(let status):
            return .timeControlStatusChanged(status: TimeControlStatus(ffi: status))
        case .error(let error):
            return .error(error)
        case .durationChanged(let seconds):
            return .durationChanged(seconds: seconds)
        case .bufferedDurationChanged(let seconds):
            return .bufferedDurationChanged(seconds: seconds)
        case .volumeChanged(let volume):
            return .volumeChanged(volume: volume)
        case .muteChanged(let muted):
            return .muteChanged(muted: muted)
        case .itemDidPlayToEnd:
            return .itemDidPlayToEnd
        case .itemDidFail(let itemId):
            return .itemDidFail(itemId: itemId.flatMap(audioId(for:)))
        case .trackStatusChanged(let itemId, let status):
            guard let audioId = audioId(for: itemId) else { return nil }
            return .trackStatusChanged(itemId: audioId, status: status)
        case .queueEnded:
            return .queueEnded
        case .crossfadeStarted(let settings):
            return .crossfadeStarted(settings: CrossfadeSettings(ffi: settings))
        case .crossfadeSettingsChanged(let settings):
            return .crossfadeSettingsChanged(settings: CrossfadeSettings(ffi: settings))
        case .playbackOrderChanged(let order):
            return .playbackOrderChanged(order: PlaybackOrder(ffi: order))
        case .actionAtItemEndChanged(let action):
            return .actionAtItemEndChanged(action: ActionAtItemEnd(ffi: action))
        case .trackAdded,
             .trackRemoved,
             .trackLoadFailed,
             .nextTrackReady,
             .currentItemAdvanced,
             .engineStarted,
             .engineStopped,
             .crossfadeCompleted,
             .crossfadeCancelled,
             .masterVolumeChanged,
             .audioRouteChanged,
             .djBpmDetected,
             .djKeylockChanged,
             .djStretchBackendChanged,
             .assetCommitted,
             .assetFailed,
             .assetEvicted,
             .repeatModeChanged:
            return nil
        }
    }

    private func audioId(for ffiTrackId: KitharaFFI.TrackId) -> TrackId? {
        _knownItems.withLock { $0.items[ffiTrackId]?.audioId }
    }

    private func synchronization(from state: FfiSyncSnapshot) -> PlayerSynchronization {
        let items = _knownItems.withLock { $0.items }
        return PlayerSynchronization(requested: state.requested, keyLock: state.keyLock, tracks: state.tracks.compactMap { track in
            guard let item = items[track.item] else { return nil }
            return TrackSynchronization(audioId: item.audioId, uuid: item.uuid, status: track.status, reason: track.reason)
        })
    }

    /// Applied per-occurrence alignment from the native linked owner.
    public var synchronization: PlayerSynchronization { synchronization(from: _inner.syncSnapshot()) }

    /// Requests alignment on this queue. Ordinary SDK players start with synchronization off.
    public func setSync(_ enabled: Bool) throws { try _inner.setSync(enabled: enabled) }

    /// Reads the Host's confirmed tempo target in BPM.
    public func sessionTempo() throws -> Double { try _inner.sessionTempo() }

    /// Changes the process Host tempo; selecting a track never changes this value.
    public func setSessionTempo(_ beatsPerMinute: Double) throws { try _inner.setSessionTempo(beatsPerMinute: beatsPerMinute) }

    /// Applied pitch-holding setting of this queue's renderer.
    public var keyLock: Bool { _inner.syncSnapshot().keyLock ?? false }

    /// Changes pitch holding for current and later items.
    public func setKeyLock(_ enabled: Bool) throws { try _inner.setKeyLock(enabled: enabled) }

    /// Samples the accepted crossfade profile using the renderer's own law.
    public func crossfadeGains(at progress: Float) throws -> CrossfadeGains { try _inner.crossfadeGains(progress: progress) }

    // MARK: - Discrete publishers (KitharaPlayerProtocol)

    /// Current item publisher. Emits the first queued item before playback
    /// starts, then follows Rust-side playback-current changes. Combine
    /// equivalent of an Rx `rxCurrentAudioItem` bridge.
    public var currentItem: AnyPublisher<KitharaPlayerItem?, Never> {
        _currentItemSubject.eraseToAnyPublisher()
    }

    /// Current playback rate publisher. `0.0` while paused, otherwise
    /// equal to ``playingRate``. Combine equivalent of the iOS
    /// an Rx `rxRate` bridge.
    public var rate: AnyPublisher<Float, Never> {
        _eventSubject
            .compactMap { event -> Float? in
                if case let .rateChanged(rate) = event { return rate }
                return nil
            }
            .eraseToAnyPublisher()
    }

    /// Live playback-time tick publisher (seconds). Mirrors the iOS
    /// reactive current-time shape so consumers
    /// can drive a slider without polling. The sync ``currentTime``
    /// getter remains for one-shot reads.
    public var currentTimePublisher: AnyPublisher<TimeInterval, Never> {
        _eventSubject
            .compactMap { event -> TimeInterval? in
                if case let .timeChanged(seconds) = event { return seconds }
                return nil
            }
            .eraseToAnyPublisher()
    }

    /// Typed error publisher. Emits runtime playback failures and errors
    /// thrown by imperative queue commands with queue-item attribution when
    /// Kithara can identify the affected item.
    public var contextualError: AnyPublisher<KitharaPlayerError, Never> {
        let playbackErrors = _eventSubject
            .compactMap { [weak self] event in self?.playerError(from: event) }

        return Publishers.Merge(playbackErrors, _commandErrorSubject)
            .eraseToAnyPublisher()
    }

    /// Error publisher. Emits runtime playback failures and errors thrown by
    /// imperative queue commands. Combine equivalent of an Rx `rxError` bridge.
    public var error: AnyPublisher<Error, Never> {
        contextualError
            .map { $0 as Error }
            .eraseToAnyPublisher()
    }

    func playerError(from event: FfiPlayerEvent) -> KitharaPlayerError? {
        switch event {
        case let .error(message):
            return .playback(.playerError(message), itemId: currentAudioItem?.audioId)
        case let .itemDidFail(itemId):
            return .playback(
                .itemFailed(itemId.map(String.init) ?? "<unknown>"),
                itemId: itemId.flatMap(audioId(for:))
            )
        case let .trackLoadFailed(itemId, reason, _):
            return .playback(.itemFailed(reason), itemId: audioId(for: itemId))
        default:
            return nil
        }
    }

    // MARK: - State (queried from Rust on demand)

    /// Snapshot of the player's current state.
    public var snapshot: PlayerSnapshot {
        _inner.snapshot()
    }

    /// Current player status.
    public var status: PlayerStatus {
        PlayerStatus(ffi: _inner.snapshot().status)
    }

    /// Current playback time in seconds. `0.0` when no item is loaded.
    /// Mirrors a player `currentTime` sync getter,
    /// resets to `0` on item removal).
    public var currentTime: TimeInterval {
        _inner.currentTime()
    }

    /// Current item duration in seconds, or `nil` if unknown.
    public var duration: TimeInterval? {
        _inner.snapshot().duration
    }

    /// Current queue item visible to iOS-style clients, or `nil` when
    /// the queue is empty.
    public var currentAudioItem: KitharaPlayerItem? {
        _knownItems.withLock { registry in
            if let current = _inner.currentItem() {
                registry.initialCurrent = nil
                return registry.items[current.queueId()]
            }
            return registry.initialCurrent.flatMap { registry.items[$0] }
        }
    }

    // MARK: - Ducking

    /// Lower or restore the whole session output under a competing sound,
    /// such as a call or a navigation prompt. Failures arrive as `.error`
    /// events.
    public func setDuckingMode(_ mode: DuckingMode) {
        do {
            try _inner.setDuckingMode(mode: mode.ffi)
        } catch {
            _eventSubject.send(.error(error: String(describing: error)))
        }
    }

    // MARK: - Rate

    /// Synchronous one-shot read of the live playback rate (`0.0` while
    /// paused). Counterpart of the publisher ``rate``.
    public var currentRate: Float {
        _inner.rate()
    }

    /// Target playback speed used by ``play()``. Mirrors the iOS
    /// `playingRate`: while playing, ``rate`` equals
    /// this value; on pause, ``rate`` falls to `0`. A refused rate, such as
    /// one that is not a finite number, leaves the value as it was and
    /// arrives as an `.error` event.
    public var playingRate: Float {
        get { _inner.playingRate() }
        set {
            do {
                try _inner.setPlayingRate(rate: newValue)
            } catch {
                _eventSubject.send(.error(error: String(describing: error)))
            }
        }
    }

    // MARK: - Volume & Mute

    /// Playback volume (0.0–1.0, clamped). A refused change leaves the
    /// value as it was and arrives as an `.error` event.
    public var volume: Float {
        get { _inner.volume() }
        set {
            do {
                try _inner.setVolume(volume: newValue)
            } catch {
                _eventSubject.send(.error(error: String(describing: error)))
            }
        }
    }

    /// Whether the player is muted. A refused change leaves the value as it
    /// was and arrives as an `.error` event.
    public var isMuted: Bool {
        get { _inner.isMuted() }
        set {
            do {
                try _inner.setMuted(muted: newValue)
            } catch {
                _eventSubject.send(.error(error: String(describing: error)))
            }
        }
    }

    /// Opens a reader of this player's output peaks, after its volume and mute.
    ///
    /// Metering is a capability of the concrete player, so
    /// ``KitharaPlayerProtocol`` conformers need not provide it.
    public func openOutputMeter() throws -> OutputMeter {
        do {
            return OutputMeter(try _inner.openOutputMeter())
        } catch let error as FfiError {
            throw KitharaError(ffi: error)
        }
    }

    // MARK: - EQ

    /// Number of EQ bands (fixed at creation).
    public var eqBandCount: Int {
        Int(_inner.eqBandCount())
    }

    /// Get the current gain for a band in dB.
    public func eqGain(band: Int) -> Float {
        _inner.eqGain(band: UInt32(band))
    }

    /// Set the gain for a band in dB (-24..+6).
    public func setEqGain(band: Int, gainDb: Float) {
        try? _inner.setEqGain(band: UInt32(band), gainDb: gainDb)
    }

    /// Reset all EQ bands to 0 dB.
    public func resetEq() {
        try? _inner.resetEq()
    }

    /// Change ABR mode at runtime.
    public func setAbrMode(_ mode: AbrMode) {
        let ffiMode: FfiAbrMode = switch mode {
        case .auto:
            .auto
        case .manual(let index):
            .manual(variantIndex: UInt32(index))
        }
        _inner.setAbrMode(mode: ffiMode)
    }

    // MARK: - Init

    /// A single DRM rule: a key processor bound to one or more domain
    /// patterns (exact `"example.com"`, wildcard subdomain
    /// `"*.example.com"`, or match-any `"*"`), plus optional headers /
    /// query params sent with matching key requests, and an optional
    /// per-rule salt forwarded to ``KeyProcessor/processKey(_:salt:)``.
    public struct KeyRule: Sendable {
        /// Cipher applied to the encrypted key bytes on every fetch.
        public let processor: KeyProcessor
        /// Hosts this rule applies to. Use `["*"]` to match any host.
        public let domains: [String]
        /// Extra HTTP headers attached to every key request that hits
        /// one of the configured domains.
        public let headers: [String: String]?
        /// Extra query-string params attached to every key request.
        public let queryParams: [String: String]?
        /// Optional salt forwarded to
        /// ``KeyProcessor/processKey(_:salt:)`` on each decrypt.
        public let salt: String?

        /// Construct a DRM rule. `processor` is required; everything
        /// else may be left at default.
        public init(
            processor: KeyProcessor,
            domains: [String],
            headers: [String: String]? = nil,
            queryParams: [String: String]? = nil,
            salt: String? = nil
        ) {
            self.processor = processor
            self.domains = domains
            self.headers = headers
            self.queryParams = queryParams
            self.salt = salt
        }
    }

    /// Configuration for player creation.
    public struct Config: Sendable {
        /// Number of EQ bands (log-spaced). Default: 10.
        public var eqBandCount: Int
        /// Domain-scoped DRM rules. Evaluated in order; first match wins.
        /// Wildcard `"*"` rules must come last — they mask any rule
        /// registered after them.
        public var keyRules: [KeyRule]
        /// Shared Rust-owned asset store used by this player.
        public var store: AssetStore
        /// Auth token sent on every player HTTP request; empty sends none.
        public var authToken: String
        /// Initial ``KitharaPlayer/playingRate``. Default: `1.0`.
        public var playingRate: Float
        /// Initial ``KitharaPlayer/playbackOrder``. Default: sequential.
        public var playbackOrder: PlaybackOrder
        /// Initial ``KitharaPlayer/actionAtItemEnd``. Default: advance.
        public var actionAtItemEnd: ActionAtItemEnd
        /// Initial ``KitharaPlayer/crossfadeSettings``. Default:
        /// ``CrossfadeSettings/default``.
        public var crossfadeSettings: CrossfadeSettings

        /// Construct a player config. All parameters have sensible
        /// defaults; pass DRM `keyRules` for encrypted streams.
        public init(
            eqBandCount: Int = 10,
            keyRules: [KeyRule] = [],
            store: AssetStore = AssetStore(),
            authToken: String = "",
            playingRate: Float = 1.0,
            playbackOrder: PlaybackOrder = .sequential,
            actionAtItemEnd: ActionAtItemEnd = .advance,
            crossfadeSettings: CrossfadeSettings = .default
        ) {
            self.eqBandCount = eqBandCount
            self.keyRules = keyRules
            self.store = store
            self.authToken = authToken
            self.playingRate = playingRate
            self.playbackOrder = playbackOrder
            self.actionAtItemEnd = actionAtItemEnd
            self.crossfadeSettings = crossfadeSettings
        }
    }

    /// Create a new player instance.
    public init(config: Config = Config()) {
        let ffiRules = config.keyRules.map { rule -> FfiKeyRule in
            FfiKeyRule(
                processor: KeyProcessorBridge(processor: rule.processor),
                headers: rule.headers,
                queryParams: rule.queryParams,
                salt: rule.salt,
                domains: rule.domains
            )
        }
        let ffiConfig = FfiPlayerConfig(
            store: config.store,
            keyOptions: FfiKeyOptions(rules: ffiRules),
            eqBandCount: UInt32(config.eqBandCount),
            authToken: config.authToken,
            playingRate: config.playingRate,
            playbackOrder: config.playbackOrder.ffi,
            actionAtItemEnd: config.actionAtItemEnd.ffi,
            crossfadeSettings: config.crossfadeSettings.ffi
        )
        do {
            self._inner = try AudioPlayer(config: ffiConfig)
        } catch {
            preconditionFailure("validated player configuration was rejected: \(error)")
        }

        let bridge = PlayerObserverBridge(subject: _eventSubject)
        _inner.setObserver(observer: bridge)
        _eventCancellable = _eventSubject.sink { [weak self] event in
            self?.syncCurrentItem(with: event)
        }
        bindPlatformAudioSession()
    }

    // MARK: - Playback control

    /// Start or resume playback at the default rate.
    public func play() {
        _inner.play()
    }

    /// Pause playback.
    public func pause() {
        _inner.pause()
    }

    /// Notify Kithara that the platform audio route changed.
    public func notifyAudioRouteChanged(reason: String) {
        do {
            try _inner.notifyAudioRouteChanged(reason: reason)
        } catch {
            _eventSubject.send(.error(error: String(describing: error)))
        }
    }

#if canImport(AVFoundation) && (os(iOS) || os(tvOS) || os(watchOS) || targetEnvironment(macCatalyst))
    private func bindPlatformAudioSession() {
        NotificationCenter.default.publisher(for: AVAudioSession.routeChangeNotification)
            .sink { [weak self] _ in
                self?.notifyAudioRouteChanged(reason: "AVAudioSession.routeChange")
            }
            .store(in: &_audioSessionCancellables)

        NotificationCenter.default.publisher(for: AVAudioSession.mediaServicesWereResetNotification)
            .sink { [weak self] _ in
                self?.notifyAudioRouteChanged(reason: "AVAudioSession.mediaServicesWereReset")
            }
            .store(in: &_audioSessionCancellables)

        NotificationCenter.default.publisher(for: AVAudioSession.interruptionNotification)
            .sink { [weak self] notification in
                self?.handleInterruption(notification)
            }
            .store(in: &_audioSessionCancellables)
    }

    private func handleInterruption(_ notification: Notification) {
        guard
            let rawType = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
            let type = AVAudioSession.InterruptionType(rawValue: rawType)
        else {
            return
        }

        let action = _pausedByInterruption.withLock { armed -> InterruptionAction in
            let action = InterruptionPolicy.action(
                for: type,
                options: interruptionOptions(notification),
                isPlaying: currentRate > 0,
                armed: armed
            )
            armed = action.armed
            return action
        }

        if action.pause {
            pause()
        }
        // Queue the pause before recording the last audio callback tick. A
        // callback after that tick must have seen the pause command.
        notifyInterruption(type, options: interruptionOptions(notification))

        // A rebuild attempted before the platform session is active again is
        // retried by the session worker.
        if action.rebuildOutput {
            notifyAudioRouteChanged(reason: "AVAudioSession.interruptionEnded")
        }
        if action.resume {
            play()
        }
    }

    private func notifyInterruption(
        _ type: AVAudioSession.InterruptionType,
        options: AVAudioSession.InterruptionOptions
    ) {
        let kind: FfiInterruptionKind
        switch type {
        case .began:
            kind = .began
        case .ended:
            kind = .ended(shouldResume: options.contains(.shouldResume))
        @unknown default:
            return
        }
        _inner.notifyInterruption(kind: kind)
    }

    private func interruptionOptions(
        _ notification: Notification
    ) -> AVAudioSession.InterruptionOptions {
        guard
            let rawOptions = notification.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt
        else {
            return []
        }
        return AVAudioSession.InterruptionOptions(rawValue: rawOptions)
    }
#else
    private func bindPlatformAudioSession() {}
#endif

    /// Seek to a position in the current item.
    ///
    /// - Parameters:
    ///   - seconds: Target time in seconds.
    ///   - tolerance: Optional landing-tolerance in seconds. Currently
    ///     advisory — the engine uses its own seek heuristics; passing
    ///     `nil` preserves legacy behaviour and reserves the slot for
    ///     future precise-seek wiring.
    ///   - completionHandler: Invoked with `true` if the seek was
    ///     accepted, `false` otherwise.
    public func seek(
        to seconds: TimeInterval,
        tolerance: TimeInterval? = nil,
        completionHandler: @escaping SeekCompletionHandler
    ) {
        _inner.seek(
            toSeconds: seconds,
            tolerance: tolerance,
            callback: ClosureSeekCallback(completionHandler)
        )
    }

    // MARK: - Queue management (delegated to Rust)

    /// Items inserted via ``insert(_:after:)``, preserving Swift identity.
    private struct ItemRegistry {
        var items: [KitharaFFI.TrackId: KitharaPlayerItem] = [:]
        var representations: [KitharaFFI.TrackId: AnyObject] = [:]
        // Owns preselection only until Rust publishes its first current item.
        var initialCurrent: KitharaFFI.TrackId?
    }
    private let _knownItems = LockedValue(ItemRegistry())
    private let _currentItemDelivery = DispatchQueue(label: "com.kithara.current-item")

    private func syncCurrentItem(with event: FfiPlayerEvent) {
        guard case .currentItemChanged = event else { return }
        publishCurrentItem()
    }

    private func publishCurrentItem() {
        _currentItemDelivery.async { [weak self] in
            guard let self else { return }
            let item = self.currentAudioItem
            if self._currentItemSubject.value?.ffiTrackId != item?.ffiTrackId {
                self._currentItemSubject.send(item)
            }
        }
    }

    private func publishCommandError(_ error: KitharaError, itemId: TrackId?) {
        _commandErrorSubject.send(.command(error, itemId: itemId))
    }

    /// The current playback queue.
    ///
    /// Returns the same Swift instances that were passed to ``insert(_:after:)``,
    /// preserving identity and active event publishers. Mirrors the iOS
    /// Player queue as a function, not a property.
    public func items() -> [KitharaPlayerItem] {
        _knownItems.withLock { registry in
            _inner.items().compactMap { registry.items[$0.queueId()] }
        }
    }

    /// Current item represented as a caller-owned wrapper type, when the item
    /// was inserted through ``insert(_:representing:after:)``.
    public func currentItemRepresentation<T: AnyObject>(as type: T.Type = T.self) -> T? {
        currentAudioItem.flatMap { item in _knownItems.withLock { $0.representations[item.ffiTrackId] as? T } }
    }

    /// Current item representation publisher. Emits the caller-owned wrapper
    /// object registered by ``insert(_:representing:after:)``.
    public func currentItemRepresentationPublisher<T: AnyObject>(
        as type: T.Type = T.self
    ) -> AnyPublisher<T?, Never> {
        _currentItemSubject
            .map { [weak self] item -> T? in
                guard let self, let item else { return nil }
                return self._knownItems.withLock { $0.representations[item.ffiTrackId] as? T }
            }
            .eraseToAnyPublisher()
    }

    /// Queue represented as caller-owned wrapper objects, preserving Rust queue
    /// order.
    public func itemRepresentations<T: AnyObject>(as type: T.Type = T.self) -> [T] {
        items().compactMap { item in _knownItems.withLock { $0.representations[item.ffiTrackId] as? T } }
    }

    /// Insert an item into the queue.
    ///
    /// - Parameters:
    ///   - item: The item to insert. May be loaded or not yet loaded (auto-load).
    ///   - after: Insert after this item. If `nil`, the item is placed
    ///     at the **head** (position 0), per the iOS
    ///     the legacy iOS insert-at-head contract. Use
    ///     ``append(_:)`` for AVQueuePlayer-style append.
    /// - Throws: ``KitharaError`` if `after` is not in the queue.
    public func insert(_ item: KitharaPlayerItem, after: KitharaPlayerItem? = nil) throws {
        try register(item, representation: nil) {
            try _inner.insert(item: item._inner, after: after?._inner)
        }
    }

    /// Insert an item while registering a caller-owned wrapper object for UI /
    /// legacy protocol surfaces. Playback still uses `item`; representation
    /// accessors return `representation`.
    public func insert<T: AnyObject>(
        _ item: KitharaPlayerItem,
        representing representation: T,
        after: KitharaPlayerItem? = nil
    ) throws {
        try register(item, representation: representation) {
            try _inner.insert(item: item._inner, after: after?._inner)
        }
    }

    /// Append an item to the tail of the queue (AVQueuePlayer-style).
    /// Counterpart of ``insert(_:after:)``, which inserts at the head
    /// when `after == nil` per the iOS protocol contract.
    public func append(_ item: KitharaPlayerItem) throws {
        try register(item, representation: nil) { try _inner.append(item: item._inner) }
    }

    private func register(
        _ item: KitharaPlayerItem,
        representation: AnyObject?,
        adding: () throws -> Void
    ) throws {
        var previous: (KitharaPlayerItem?, AnyObject?) = (nil, nil)
        defer { withExtendedLifetime(previous) {} }
        do {
            try _knownItems.withLock { registry in
                let wasEmpty = _inner.itemCount() == 0
                previous = (registry.items.updateValue(item, forKey: item.ffiTrackId), registry.representations[item.ffiTrackId])
                if let representation { registry.representations[item.ffiTrackId] = representation }
                do { try adding() }
                catch {
                    registry.items[item.ffiTrackId] = previous.0
                    registry.representations[item.ffiTrackId] = previous.1
                    throw error
                }
                if wasEmpty { registry.initialCurrent = item.ffiTrackId }
            }
            publishCurrentItem()
        } catch let ffiError as FfiError {
            let error = KitharaError(ffi: ffiError)
            publishCommandError(error, itemId: item.audioId)
            throw error
        }
    }

    /// Remove an item from the queue.
    ///
    /// - Parameter item: The item to remove.
    /// - Throws: ``KitharaError`` if the item is not in the queue.
    public func remove(_ item: KitharaPlayerItem) throws {
        var retired: (KitharaPlayerItem?, AnyObject?) = (nil, nil)
        defer { withExtendedLifetime(retired) {} }
        do {
            try _knownItems.withLock { registry in
                try _inner.remove(item: item._inner)
                retired = (registry.items.removeValue(forKey: item.ffiTrackId), registry.representations.removeValue(forKey: item.ffiTrackId))
                if registry.initialCurrent == item.ffiTrackId {
                    registry.initialCurrent = _inner.items().first?.queueId()
                }
            }
            publishCurrentItem()
        } catch let ffiError as FfiError {
            let error = KitharaError(ffi: ffiError)
            publishCommandError(error, itemId: item.audioId)
            throw error
        }
    }

    /// Remove all items from the queue.
    public func removeAllItems() {
        let retired = _knownItems.withLock { registry in
            _inner.removeAllItems()
            let retired = registry
            registry = ItemRegistry()
            return retired
        }
        withExtendedLifetime(retired) {}
        publishCurrentItem()
    }

    /// Number of items currently in the queue.
    public var itemCount: Int {
        Int(_inner.itemCount())
    }

    /// Replace the item at `index` with a freshly-loaded one.
    ///
    /// Use before ``selectItem(at:transition:)`` to re-play a track whose
    /// resource was consumed by a prior playback. The replacement item
    /// must already have a loaded resource (``KitharaPlayerItem/load()``
    /// finished).
    public func replaceItem(at index: Int, with item: KitharaPlayerItem) throws {
        var retired: (KitharaPlayerItem?, AnyObject?) = (nil, nil)
        defer { withExtendedLifetime(retired) {} }
        do {
            try _knownItems.withLock { registry in
                let oldItems = _inner.items()
                let oldId = oldItems.indices.contains(index) ? oldItems[index].queueId() : nil
                try _inner.replaceItem(index: UInt32(index), item: item._inner)
                if let oldId {
                    retired = (registry.items.removeValue(forKey: oldId), registry.representations.removeValue(forKey: oldId))
                    if registry.initialCurrent == oldId { registry.initialCurrent = item.ffiTrackId }
                }
                registry.items[item.ffiTrackId] = item
            }
            publishCurrentItem()
        } catch let ffiError as FfiError {
            let error = KitharaError(ffi: ffiError)
            publishCommandError(error, itemId: item.audioId)
            throw error
        }
    }

    /// Select an item at the given queue index.
    ///
    /// - Parameters:
    ///   - index: Queue index (0-based).
    ///   - transition: How the switch plays — `.cut` for an immediate
    ///     cut (AVQueuePlayer user-initiated-selection idiom — default),
    ///     `.crossfade` to use the player's configured duration.
    /// - Throws: ``KitharaError`` if the index is out of range or the item
    ///   is not yet inserted into the engine.
    public func selectItem(at index: Int, transition: Transition = .cut) throws {
        let snapshot = items()
        guard snapshot.indices.contains(index) else {
            let error = KitharaError.invalidArgument("queue index \(index) out of range")
            publishCommandError(error, itemId: nil)
            throw error
        }
        try select(snapshot[index], transition: transition)
    }

    /// Select an item by identity (AVQueuePlayer-style).
    ///
    /// Resolves the item's current index via ``items()`` and delegates to
    /// ``selectItem(at:transition:)``. Race-free against concurrent
    /// `insert`/`remove` that would shift indices.
    ///
    /// - Parameters:
    ///   - item: The item to select. Must currently be in the queue.
    ///   - transition: `.cut` by default (immediate cut); pass
    ///     `.crossfade` for Next/Prev button UX.
    /// - Throws: ``KitharaError/invalidArgument(_:)`` if the item is not in
    ///   the queue, or whatever ``selectItem(at:transition:)`` throws.
    public func selectItem(_ item: KitharaPlayerItem, transition: Transition = .cut) throws {
        let snapshot = items()
        guard snapshot.contains(where: { $0.ffiTrackId == item.ffiTrackId }) else {
            let error = KitharaError.invalidArgument("item \(item.id) not in queue")
            publishCommandError(error, itemId: item.audioId)
            throw error
        }
        try select(item, transition: transition)
    }

    private func select(_ item: KitharaPlayerItem, transition: Transition) throws {
        do {
            try _inner.select(item: item._inner, transition: transition.ffi)
        } catch let ffiError as FfiError {
            let error = KitharaError(ffi: ffiError)
            publishCommandError(error, itemId: item.audioId)
            throw error
        }
    }

    /// How the current item fades into the next.
    public var crossfadeSettings: CrossfadeSettings {
        CrossfadeSettings(ffi: _inner.crossfadeSettings())
    }

    /// The order the queue moves through its items.
    public var playbackOrder: PlaybackOrder {
        PlaybackOrder(ffi: _inner.playbackOrder())
    }

    /// What the player does when the current item ends or fails to load.
    public var actionAtItemEnd: ActionAtItemEnd {
        ActionAtItemEnd(ffi: _inner.actionAtItemEnd())
    }

    /// Replace ``crossfadeSettings``.
    ///
    /// - Throws: The FFI error the player reports when it rejects the settings.
    public func setCrossfadeSettings(_ settings: CrossfadeSettings) throws {
        try _inner.setCrossfadeSettings(settings: settings.ffi)
    }

    /// Replace ``playbackOrder``.
    ///
    /// - Throws: The FFI error the queue reports when it rejects the order.
    public func setPlaybackOrder(_ order: PlaybackOrder) throws {
        try _inner.setPlaybackOrder(order: order.ffi)
    }

    /// Replace ``actionAtItemEnd``.
    ///
    /// - Throws: The FFI error the queue reports when it rejects the action.
    public func setActionAtItemEnd(_ action: ActionAtItemEnd) throws {
        try _inner.setActionAtItemEnd(action: action.ffi)
    }

    // MARK: - Queue navigation

    /// Skip to the next item in the queue. No-op if already on the
    /// last item or the queue is empty. Mirrors AVQueuePlayer's
    /// `advanceToNextItem`: it does not throw, and a failed selection
    /// arrives on ``contextualError``.
    public func advanceToNextItem() {
        do {
            try next()
        } catch let ffiError as FfiError {
            publishCommandError(KitharaError(ffi: ffiError), itemId: nil)
        } catch {
            _eventSubject.send(.error(error: String(describing: error)))
        }
    }

    /// Skip to the next item in the queue. No-op if already on the
    /// last item or the queue is empty.
    public func next(transition: Transition = .cut) throws {
        try _inner.next(transition: transition.ffi)
    }

    /// Return to the item played before the current one.
    ///
    /// - Throws: The FFI error the queue reports when navigation fails.
    public func previous() throws {
        try _inner.returnToPreviousItem()
    }

    /// Stop playback, clear the queue, and reset the current-item
    /// slot. Mirrors `AVPlayer.stop` semantics — after `stop()`, the
    /// player is ready to accept a fresh queue via ``insert(_:after:)``.
    public func stop() {
        removeAllItems()
    }

    // MARK: - Network / DRM hooks

    /// Configure the auth token sent on every player HTTP request.
    /// Pass an empty string to clear.
    public func setupNetwork(authToken: String) {
        _inner.setupNetwork(authToken: authToken)
    }

    /// Per-network bitrate ceilings (bits/sec). Pass `0` for either
    /// argument to lift that limit; with both zero the ABR considers
    /// every variant.
    public func updatePeakBitrate(wifi: Double, cellular: Double) {
        _inner.updatePeakBitrate(wifiBps: wifi, cellularBps: cellular)
    }

    /// Register a runtime DRM key decryptor on every host (default
    /// `"*"` wildcard). The closure receives the encrypted key bytes
    /// plus the player-generated salt that was attached to outgoing
    /// requests under `X-Encrypted-Key`. Returning `nil` from the
    /// closure preserves the input ciphertext unchanged.
    public func setupHlsAes(keyDecryptor: @escaping (Data, String) -> Data?) {
        let bridge = ClosureKeyProcessorBridge(decrypt: keyDecryptor)
        _inner.setupHlsAes(processor: bridge)
    }

    /// Register a runtime DRM key processor with explicit rule control
    /// (custom domains, headers, query params, salt). The rule's salt,
    /// if any, is mirrored into the player-wide HTTP header set so it
    /// accompanies every outgoing request matching the rule's domains.
    public func setupHlsAes(rule: KeyRule) {
        let ffiRule = FfiKeyRule(
            processor: KeyProcessorBridge(processor: rule.processor),
            headers: rule.headers,
            queryParams: rule.queryParams,
            salt: rule.salt,
            domains: rule.domains
        )
        _inner.setupHlsAesWithRule(rule: ffiRule)
    }

}

private final class ClosureSeekCallback: KitharaFFI.SeekCallback, @unchecked Sendable {
    private let completionHandler: SeekCompletionHandler

    init(_ completionHandler: @escaping SeekCompletionHandler) {
        self.completionHandler = completionHandler
    }

    func onComplete(finished: Bool) {
        completionHandler(finished)
    }
}

// MARK: - Key processor

/// Callback for processing (decrypting) HLS encryption keys.
///
/// Implement this protocol to provide custom key decryption logic.
/// The player calls ``processKey(_:salt:)`` for each key fetched from
/// the server, passing the salt the player generated and attached to
/// outgoing requests under `X-Encrypted-Key`.
public protocol KeyProcessor: Sendable {
    /// Process (decrypt) raw key bytes received from the server.
    ///
    /// - Parameters:
    ///   - key: Encrypted key bytes.
    ///   - salt: Player-generated salt accompanying the key request
    ///     (the value mirrored into the `X-Encrypted-Key` HTTP
    ///     header). Implementations that derive the cipher per-session
    ///     can rebuild it from this; static-cipher implementations may
    ///     ignore the argument.
    /// - Returns: Decrypted key bytes.
    func processKey(_ key: Data, salt: String) -> Data
}

private final class KeyProcessorBridge: KitharaFFI.FfiKeyProcessor, @unchecked Sendable {
    private let processor: KeyProcessor

    init(processor: KeyProcessor) {
        self.processor = processor
    }

    func processKey(key: Data, salt: String) -> Data {
        processor.processKey(key, salt: salt)
    }
}

/// Closure-based bridge for ``KitharaPlayer/setupHlsAes(keyDecryptor:)``.
private final class ClosureKeyProcessorBridge: KitharaFFI.FfiKeyProcessor, @unchecked Sendable {
    private let decrypt: (Data, String) -> Data?

    init(decrypt: @escaping (Data, String) -> Data?) {
        self.decrypt = decrypt
    }

    func processKey(key: Data, salt: String) -> Data {
        decrypt(key, salt) ?? key
    }
}

// MARK: - PlayerObserver bridge (single on_event callback)

private final class PlayerObserverBridge: KitharaFFI.PlayerObserver, @unchecked Sendable {
    private let subject: PassthroughSubject<FfiPlayerEvent, Never>

    init(subject: PassthroughSubject<FfiPlayerEvent, Never>) {
        self.subject = subject
    }

    func onEvent(event: FfiPlayerEvent) {
        subject.send(event)
    }
}
