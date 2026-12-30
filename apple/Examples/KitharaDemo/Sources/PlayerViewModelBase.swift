@preconcurrency import AVFoundation
import Combine
import Foundation
import Kithara

enum DemoBackend: String, CaseIterable, Identifiable, Sendable {
    case kithara = "Kithara"
    case avPlayer = "AVPlayer"
    var id: String { rawValue }
}

struct PlaylistEntry: Identifiable, Equatable {
    let id: Int64
    let audioId: TrackId
    let name: String
    let url: String
    let subtitle: String?
    let beatGrid: BeatGridSource?
    var duration: TimeInterval?
    var trackStatus: TrackStatus?
    static func == (lhs: Self, rhs: Self) -> Bool { lhs.id == rhs.id }
}

typealias DemoEvents<Value> = AnyPublisher<Value, Never>
typealias DemoObservation = AnyCancellable

@MainActor
class PlayerViewModelBase: ObservableObject {
    @Published var backend: DemoBackend = .kithara
    @Published var status: PlayerStatus = .unknown
    @Published var currentTime: TimeInterval = 0
    @Published var duration: TimeInterval?
    @Published var isPlaying = false
    @Published var errorMessage: String?
    @Published var urlText = ""
    @Published var isSeeking = false
    @Published var playlist: [PlaylistEntry] = []
    @Published var availablePlaylists: [DemoPlaylist] = []
    @Published var selectedPlaylistId: String = ""
    @Published private(set) var hasQueueEdits = false
    @Published var currentTrackId: Int64?
    @Published var volume: Float = 1
    @Published var isMuted = false
    @Published var selectedRate: Float = 1
    @Published var eqGains: [Float] = Array(repeating: 0, count: 10)
    @Published var currentVariantLabel: String?
    @Published var discoveredVariants: [(index: UInt32, label: String)] = []
    @Published var abrIsAuto = true
    @Published var selectedVariantIndex: UInt32?
    @Published var crossfadeEnabled = true
    @Published var crossfadeDuration: Float = 5
    @Published var crossfadeCurve: CrossfadeCurve = .equalPower
    @Published var crossfadeDepth: Float = 1
    @Published var crossfadePivot: Float = 0.5
    @Published var gainCurve: [CrossfadeGains] = []
    @Published var syncRequested = true
    @Published var keyLockRequested = true
    @Published var keyLockApplied = false
    @Published var appliedTempo: Double?
    @Published var tempoEdit: Double = 120
    @Published var synchronization: PlayerSynchronization?
    @Published var outgoingTrackId: Int64?

    private(set) var player: any AudioPlayerProtocol
    private(set) var generation: UInt64 = 0
    private var playerObservation: DemoObservation?
    private var itemObservations: [Int64: DemoObservation] = [:]
    private var nextOccurrence: Int64 = 1
    private var restore: (id: Int64, seconds: Double)?
    private var requestedTempo: Double?
    private var variants: [Int64: [(index: UInt32, label: String)]] = [:]

    static let availableRates: [Float] = [0.5, 0.75, 1, 1.25, 1.5, 2]
    static let defaultRate: Float = 1
    static let crossfadeRange: ClosedRange<Float> = 0...32

    private static let playerConfig: KitharaPlayer.Config = {
        let rules = bundledDrmProviders().map { provider -> KitharaPlayer.KeyRule in
            let salt = provider.salt
            let cipherKey = provider.cipherKey
            let processor = ClosureKeyProcessor { key, _ in Cipher(key: cipherKey + salt).decrypt(key) }
            return KitharaPlayer.KeyRule(processor: processor, domains: provider.domains, headers: provider.headers, queryParams: nil, salt: salt)
        }
        let layouts = AssetLayoutRegistry()
        layouts.register(AssetLayouts.queryIdentity(rules: [
            CacheIdentityRule(domains: ["cdn-edge.zvq.me"], queryParameters: ["id"]),
        ]), for: .file)
        return KitharaPlayer.Config(keyRules: rules, store: AssetStore(root: defaultCacheDir, layouts: layouts))
    }()

    static var defaultCacheDir: String? {
        guard let directory = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?.appendingPathComponent("kithara", isDirectory: true) else { return nil }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            var directory = directory
            var values = URLResourceValues()
            values.isExcludedFromBackup = true
            try directory.setResourceValues(values)
            return directory.path
        } catch { return nil }
    }

    init(loadPlaylist: Bool = true) {
        player = KitharaAudioPlayer(player: KitharaPlayer(config: Self.playerConfig))
        configureKithara()
        bindEvents()
        guard loadPlaylist else { return }
        do {
            let collection = try DemoPlaylistCollection.load()
            let catalog = collection.playlists[0]
            let entries = try makePlaylistEntries(from: catalog)
            availablePlaylists = collection.playlists
            selectedPlaylistId = catalog.id
            playlist = entries
            openWindow(at: entries[0].id, playing: false)
        } catch { errorMessage = "Bundled playlist could not be loaded. \(error)" }
    }

    func selectPlaylist(_ id: String) {
        guard id != selectedPlaylistId else { return }
        guard let catalog = availablePlaylists.first(where: { $0.id == id }) else {
            errorMessage = "Catalog '\(id)' is not available."
            return
        }
        do {
            let entries = try makePlaylistEntries(from: catalog)
            let replacement = try makeBackend(backend)
            let revision = generation + 1
            let observation = observePlayer(replacement, revision: revision)
            if let native = (replacement as? KitharaAudioPlayer)?.native {
                try applyMix(to: native)
                for (band, gain) in eqGains.enumerated() where band < native.eqBandCount {
                    native.setEqGain(band: band, gainDb: gain)
                }
            }
            let window = entries.prefix(2).map(makeItem)
            var observations: [Int64: DemoObservation] = [:]
            for item in window {
                observations[item.uuid] = observeItem(item, revision: revision)
                replacement.insert(item, after: replacement.items().last)
            }
            guard replacement.items().map(\.uuid) == window.map(\.uuid) else {
                replacement.stop()
                errorMessage = "Catalog '\(id)' could not replace the active queue."
                return
            }
            generation = revision
            playerObservation = observation
            itemObservations = observations
            player.stop()
            player = replacement
            playlist = entries
            selectedPlaylistId = catalog.id
            variants = [:]
            synchronization = kithara?.synchronization
            keyLockApplied = synchronization?.keyLock ?? false
            hasQueueEdits = false
            status = .unknown
            openWindow(at: entries[0], restoreTime: nil)
        } catch { errorMessage = "Catalog '\(catalog.id)' could not be loaded. \(error)" }
    }

    private func makePlaylistEntries(from catalog: DemoPlaylist) throws -> [PlaylistEntry] {
        try catalog.validate()
        var entries: [PlaylistEntry] = []
        entries.reserveCapacity(catalog.tracks.count)
        for track in catalog.tracks {
            guard let audioId = TrackId(track.id) else { throw CocoaError(.coderReadCorrupt) }
            entries.append(PlaylistEntry(id: allocateOccurrence(), audioId: audioId, name: track.title, url: track.url, subtitle: nil, beatGrid: try catalog.gridSource(for: track)))
        }
        return entries
    }

    /// Deliver events on the main queue after the window commits.
    func observe<Value: Sendable>(_ events: DemoEvents<Value>, receive: @escaping (Value) -> Void) -> DemoObservation {
        preconditionFailure("A binding scheme must install observations")
    }

    private func observePlayer(_ source: any AudioPlayerProtocol, revision: UInt64) -> DemoObservation {
        observe(source.eventPublisher) { [weak self] event in
            guard let self, self.generation == revision else { return }
            self.handlePlayerEvent(event)
        }
    }

    private func observeItem(_ item: any AudioPlayerItemProtocol, revision: UInt64) -> DemoObservation {
        observe(item.eventPublisher) { [weak self, weak item] event in
            guard let self, let item, self.generation == revision else { return }
            self.handleItemEvent(event, item: item)
        }
    }

    private func bindEvents() { playerObservation = observePlayer(player, revision: generation) }

    private func subscribeItem(_ item: any AudioPlayerItemProtocol) {
        itemObservations[item.uuid] = observeItem(item, revision: generation)
    }

    func clearBindings() {
        playerObservation = nil
        itemObservations.removeAll()
    }

    var kithara: KitharaPlayer? { (player as? KitharaAudioPlayer)?.native }
    var supportsDJ: Bool { backend == .kithara }
    var canConfigureCrossfade: Bool { supportsDJ && crossfadeEnabled }
    var canChooseHlsQuality: Bool { supportsDJ && !discoveredVariants.isEmpty }
    var canChangeRate: Bool { !supportsDJ || !syncRequested }
    var canSeek: Bool {
        guard player.currentAudioItem != nil else { return false }
        if let av = player as? AVQueuePlayerAdapter { return av.canSeek }
        return player.currentAudioItem?.isLiveStream == false && (duration ?? 0) > 0
    }
    var currentTrackIndex: Int { playlist.firstIndex { $0.id == currentTrackId } ?? -1 }
    var trackName: String { playlist[safe: currentTrackIndex]?.name ?? "No Track" }
    var trackSubtitle: String? { playlist[safe: currentTrackIndex]?.subtitle }
    var currentTrackUrl: String? { playlist[safe: currentTrackIndex]?.url }
    var nextTrackName: String { playlist[safe: currentTrackIndex + 1]?.name ?? "End of playlist" }
    var outgoingTrackName: String? { playlist.first { $0.id == outgoingTrackId }?.name }
    var formattedCurrentTime: String { formatTime(currentTime) }
    var formattedDuration: String { duration.map(formatTime) ?? "--:--" }
    var syncLabel: String {
        guard supportsDJ else { return "Beat synchronization is unavailable in AVPlayer" }
        guard currentTrackId != nil else { return "No track selected" }
        guard syncRequested else { return "SYNC off" }
        guard let state = synchronization?.tracks.first(where: { $0.uuid == currentTrackId }) else { return "Preparing playback" }
        if let reason = state.reason { return reason }
        switch state.status {
        case .off: return "SYNC off"
        case .on: return "Synchronized"
        case .waitingForGrid: return "Waiting for prepared grid"
        case .unsyncable: return "Synchronization unavailable for this item"
        case .correcting: return "Aligning to the mix"
        case .preparing: return "Preparing synchronization"
        case .scheduled: return "Synchronization scheduled"
        }
    }

    private func allocateOccurrence() -> Int64 { defer { nextOccurrence += 1 }; return nextOccurrence }
    func makeItem(_ entry: PlaylistEntry) -> any AudioPlayerItemProtocol {
        switch backend {
        case .kithara:
            return KitharaAudioItem(KitharaPlayerItem(url: entry.url, audioId: entry.audioId, uuid: entry.id, beatGrid: entry.beatGrid))
        case .avPlayer:
            return AVAudioItem(url: URL(string: entry.url) ?? URL(fileURLWithPath: entry.url), audioId: entry.audioId, uuid: entry.id)
        }
    }

    func makeBackend(_ backend: DemoBackend) throws -> any AudioPlayerProtocol {
        let replacement: any AudioPlayerProtocol
        switch backend {
        case .kithara:
            var config = Self.playerConfig
            config.playingRate = selectedRate
            replacement = KitharaAudioPlayer(player: try KitharaPlayer(opening: config))
        case .avPlayer:
            replacement = AVQueuePlayerAdapter(player: AVQueuePlayer())
            replacement.playingRate = selectedRate
        }
        replacement.volume = isMuted ? 0 : volume
        return replacement
    }

    private func applyMix(to kithara: KitharaPlayer) throws {
        try kithara.setSync(syncRequested)
        try kithara.setKeyLock(keyLockRequested)
        try kithara.setCrossfadeSettings(CrossfadeSettings(duration: .seconds(crossfadeEnabled ? crossfadeDuration : 0), curve: crossfadeCurve, depth: crossfadeDepth, position: crossfadePivot))
    }

    private func configureKithara() {
        guard let kithara else { return }
        do {
            try applyMix(to: kithara)
            if let requestedTempo { try kithara.setSessionTempo(requestedTempo) }
            appliedTempo = try kithara.sessionTempo()
            tempoEdit = requestedTempo ?? appliedTempo ?? tempoEdit
            keyLockApplied = kithara.keyLock
            eqGains = (0..<kithara.eqBandCount).map { kithara.eqGain(band: $0) }
            gainCurve = try (0...64).map { try kithara.crossfadeGains(at: Float($0) / 64) }
        } catch { errorMessage = String(describing: error) }
    }

    func setBackend(_ value: DemoBackend) {
        guard value != backend else { return }
        let replacement: any AudioPlayerProtocol
        do {
            replacement = try makeBackend(value)
        } catch {
            errorMessage = String(describing: error)
            return
        }
        let selected = player.currentAudioItem?.uuid ?? currentTrackId
        let position: Double?
        if let restore, restore.id == selected {
            position = restore.seconds
        } else {
            position = canSeek ? player.currentTime : nil
        }
        generation += 1
        clearBindings()
        player.stop()
        backend = value
        player = replacement
        appliedTempo = nil
        synchronization = nil
        outgoingTrackId = nil
        keyLockApplied = false
        configureKithara()
        isPlaying = false
        if let selected, playlist.contains(where: { $0.id == selected }) {
            openWindow(at: selected, playing: false, restoreTime: position)
        } else { bindEvents() }
    }

    private func openWindow(at id: Int64, playing: Bool, restoreTime: Double? = nil) {
        guard let index = playlist.firstIndex(where: { $0.id == id }) else { return }
        generation += 1
        clearBindings()
        player.pause()
        player.removeAllItems()
        openWindow(at: playlist[index], restoreTime: restoreTime)
        bindEvents()
        for entry in playlist[index..<min(index + 2, playlist.count)] {
            let item = makeItem(entry)
            subscribeItem(item)
            player.insert(item, after: player.items().last)
        }
        if playing { player.play() }
    }

    private func openWindow(at entry: PlaylistEntry, restoreTime: Double?) {
        outgoingTrackId = nil
        currentTrackId = entry.id
        currentTime = 0
        duration = entry.duration
        isPlaying = false
        isSeeking = false
        errorMessage = nil
        currentVariantLabel = nil
        discoveredVariants = []
        selectedVariantIndex = nil
        abrIsAuto = true
        restore = restoreTime.map { (entry.id, $0) }
    }

    private func prepareNext(prune: Bool) {
        guard let current = player.currentAudioItem, let index = playlist.firstIndex(where: { $0.id == current.uuid }) else { return }
        let next = playlist[safe: index + 1]
        if prune {
            for item in player.items() where item.uuid != current.uuid && item.uuid != next?.id {
                player.remove(item)
                itemObservations[item.uuid] = nil
            }
        }
        if let next, !player.items().contains(where: { $0.uuid == next.id }) {
            let item = makeItem(next)
            subscribeItem(item)
            player.insert(item, after: current)
        }
    }

    func handlePlayerEvent(_ event: PlayerEvent) {
        switch event {
        case .timeChanged(let seconds): if !isSeeking { currentTime = seconds }
        case .rateChanged(let rate): isPlaying = rate > 0
        case .statusChanged(let value): status = value
        case .durationChanged(let seconds): duration = seconds
        case .error(let message): errorMessage = message; status = .failed
        case .trackStatusChanged(let audioId, let value):
            let occurrences = player.items().filter { $0.audioId == audioId }
            if occurrences.count == 1, let id = occurrences.first?.uuid,
               let index = playlist.firstIndex(where: { $0.id == id }) {
                playlist[index].trackStatus = value
            }
        case .currentItemChanged:
            guard let item = player.currentAudioItem else { return }
            let selectionChanged = currentTrackId != item.uuid
            currentTrackId = item.uuid
            duration = item.durationSec > 0 ? item.durationSec : nil
            discoveredVariants = variants[item.uuid] ?? []
            if selectionChanged {
                isSeeking = false
                currentTime = player.currentTime
                currentVariantLabel = nil
                abrIsAuto = true
                selectedVariantIndex = nil
            }
            if retireOutgoingIfObserved() || selectionChanged {
                prepareNext(prune: outgoingTrackId == nil)
            }
            if let currentTrackId { restorePositionIfPossible(for: currentTrackId) }
        case .synchronizationChanged(let value):
            synchronization = value
            keyLockApplied = value.keyLock ?? false
            if retireOutgoingIfObserved() {
                prepareNext(prune: true)
            }
        case .sessionTempoChanged(let beats): appliedTempo = beats
        case .crossfadeStarted: outgoingTrackId = currentTrackId
        case .crossfadeSettingsChanged:
            guard let kithara else { return }
            let settings = kithara.crossfadeSettings
            if crossfadeEnabled, case .seconds(let seconds) = settings.duration { crossfadeDuration = seconds }
            crossfadeCurve = settings.curve
            crossfadeDepth = settings.depth
            crossfadePivot = settings.position
            do { gainCurve = try (0...64).map { try kithara.crossfadeGains(at: Float($0) / 64) } }
            catch { errorMessage = String(describing: error) }
        case .queueEnded: isPlaying = false
        default: break
        }
    }

    @discardableResult
    private func retireOutgoingIfObserved() -> Bool {
        guard let outgoing = outgoingTrackId, let current = currentTrackId,
              outgoing != current, let state = synchronization,
              state.tracks.contains(where: { $0.uuid == current }),
              !state.tracks.contains(where: { $0.uuid == outgoing }) else { return false }
        outgoingTrackId = nil
        return true
    }

    private func restorePositionIfPossible(for id: Int64) {
        guard let saved = restore, saved.id == id, id == currentTrackId, canSeek else { return }
        restore = nil
        let revision = generation
        player.seek(to: min(saved.seconds, duration ?? saved.seconds), tolerance: nil) { [weak self] success in
            Task { @MainActor in
                guard let self, self.generation == revision, self.player.currentAudioItem?.uuid == id else { return }
                self.currentTime = self.player.currentTime
                if !success { self.errorMessage = "The saved position could not be restored" }
            }
        }
    }

    func handleItemEvent(_ event: ItemEvent, item: any AudioPlayerItemProtocol) {
        let id = item.uuid
        guard let index = playlist.firstIndex(where: { $0.id == id }) else { return }
        switch event {
        case .durationChanged(let seconds):
            playlist[index].duration = seconds
            if id == currentTrackId { duration = seconds }
            restorePositionIfPossible(for: id)
        case .loadedRangesChanged:
            restorePositionIfPossible(for: id)
        case .variantsDiscovered(let ladder):
            variants[id] = ladder.map { (index: $0.index, label: $0.name ?? "\($0.bandwidthBps / 1000) kbps") }
            if id == currentTrackId { discoveredVariants = variants[id] ?? [] }
        case .variantSelected(let variant): if id == currentTrackId { selectedVariantIndex = variant.index }
        case .variantApplied(let variant): if id == currentTrackId { currentVariantLabel = variant.name ?? "\(variant.bandwidthBps / 1000) kbps" }
        case .error(let failure):
            playlist[index].trackStatus = .failed(failure: failure)
            if id == currentTrackId { errorMessage = failure.detail }
        case .didStall, .underrunStarted:
            playlist[index].trackStatus = .slow
        case .underrunEnded:
            playlist[index].trackStatus = .loaded
        case .statusChanged(.readyToPlay):
            playlist[index].trackStatus = .loaded
            restorePositionIfPossible(for: id)
        default: break
        }
    }

    func addTrack() {
        let text = urlText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { errorMessage = "Enter an audio URL"; return }
        urlText = ""
        appendTrack(url: text, autoPlay: playlist.isEmpty)
    }
    @discardableResult
    func appendTrack(url: String, autoPlay: Bool) -> PlaylistEntry? {
        guard let source = URL(string: url), ["http", "https", "file"].contains(source.scheme?.lowercased() ?? "") else {
            errorMessage = "Enter an absolute HTTP(S) or file URL"
            return nil
        }
        let id = allocateOccurrence()
        let entry = PlaylistEntry(id: id, audioId: TrackId(id), name: source.lastPathComponent, url: url, subtitle: source.host, beatGrid: nil)
        playlist.append(entry)
        hasQueueEdits = true
        if currentTrackId == nil { openWindow(at: id, playing: autoPlay) } else { prepareNext(prune: false) }
        return entry
    }
    func selectTrack(_ id: Int64) {
        guard id != currentTrackId, let entry = playlist.first(where: { $0.id == id }) else { return }
        guard let kithara, let current = player.currentAudioItem else {
            openWindow(at: id, playing: true)
            return
        }
        let item: KitharaAudioItem
        if let queued = player.items().first(where: { $0.uuid == id }) as? KitharaAudioItem {
            item = queued
        } else {
            guard let created = makeItem(entry) as? KitharaAudioItem else { return }
            item = created
            subscribeItem(item)
            player.insert(item, after: current)
        }
        do {
            try kithara.selectItem(item.native, transition: (isPlaying && crossfadeEnabled) ? .crossfade : .cut)
            errorMessage = nil
        }
        catch { errorMessage = String(describing: error) }
    }
    func playNext() {
        guard let next = playlist[safe: currentTrackIndex + 1] else { return }
        let window = player.items()
        if backend == .avPlayer, window.count == 2,
           window.first?.uuid == currentTrackId, window.last?.uuid == next.id {
            errorMessage = nil
            player.advanceToNextItem()
        } else {
            selectTrack(next.id)
        }
    }
    func playPrev() {
        guard let previous = playlist[safe: currentTrackIndex - 1] else { return }
        if isPlaying { selectTrack(previous.id) }
        else { openWindow(at: previous.id, playing: false) }
    }
    func advanceToNextItem() { playNext() }
    func togglePlayPause() {
        if isPlaying { player.pause(); return }
        if player.currentAudioItem == nil {
            guard let selected = playlist.first(where: { $0.id == currentTrackId }) ?? playlist.first else { return }
            openWindow(at: selected.id, playing: true)
        } else { player.play() }
    }
    func stop() {
        generation += 1
        clearBindings()
        player.stop()
        currentTrackId = playlist.first(where: { $0.id == currentTrackId })?.id ?? playlist.first?.id
        currentTime = 0
        duration = playlist.first(where: { $0.id == currentTrackId })?.duration
        isPlaying = false
        isSeeking = false
        errorMessage = nil
        restore = nil
        outgoingTrackId = nil
        synchronization = nil
        keyLockApplied = false
        currentVariantLabel = nil
        discoveredVariants = []
        selectedVariantIndex = nil
        abrIsAuto = true
        bindEvents()
    }
    func removeTrack(_ id: Int64) {
        guard let index = playlist.firstIndex(where: { $0.id == id }) else { return }
        let wasPlaying = isPlaying
        let current = id == currentTrackId
        for item in player.items() where item.uuid == id { player.remove(item) }
        itemObservations[id] = nil
        variants[id] = nil
        playlist.remove(at: index)
        hasQueueEdits = true
        if current {
            if let entry = playlist[safe: min(index, playlist.count - 1)] { openWindow(at: entry.id, playing: wasPlaying) }
            else { stop() }
        } else { prepareNext(prune: outgoingTrackId == nil) }
    }
    func toggleMute() { isMuted.toggle(); player.volume = isMuted ? 0 : volume }
    func commitVolume() { player.volume = isMuted ? 0 : volume }
    func setRate(_ rate: Float) { guard canChangeRate, Self.availableRates.contains(rate) else { return }; selectedRate = rate; player.playingRate = rate }
    func setEqGain(band: Int, db: Float) { guard supportsDJ, let kithara, eqGains.indices.contains(band), db.isFinite, (-24...6).contains(db) else { return }; kithara.setEqGain(band: band, gainDb: db); eqGains[band] = db }
    func resetEq() { guard supportsDJ, let kithara else { return }; kithara.resetEq(); eqGains = eqGains.indices.map { _ in 0 } }
    func setAbrMode(variantIndex: UInt32?) {
        guard canChooseHlsQuality, let kithara else { return }
        if let variantIndex {
            guard discoveredVariants.contains(where: { $0.index == variantIndex }) else { return }
            kithara.setAbrMode(.manual(variantIndex: Int(variantIndex)))
        } else { kithara.setAbrMode(.auto) }
        abrIsAuto = variantIndex == nil
        selectedVariantIndex = variantIndex
    }
    func updatePeakBitrate(wifi: Double, cellular: Double) { player.updatePeakBitrate(wifi: wifi, cellular: cellular) }
    func setSync(_ enabled: Bool) {
        guard supportsDJ, let kithara else { return }
        do { try kithara.setSync(enabled); syncRequested = enabled; synchronization = kithara.synchronization }
        catch { errorMessage = String(describing: error) }
    }
    func setKeyLock(_ enabled: Bool) {
        guard supportsDJ, let kithara else { return }
        do { try kithara.setKeyLock(enabled); keyLockRequested = enabled; keyLockApplied = kithara.keyLock }
        catch { errorMessage = String(describing: error) }
    }
    func setTempo(_ bpm: Double) {
        guard supportsDJ, let kithara else { return }
        do { try kithara.setSessionTempo(bpm); requestedTempo = bpm; tempoEdit = bpm }
        catch { errorMessage = String(describing: error) }
    }
    func setCrossfadeDuration(_ seconds: Float) { setCrossfade(duration: seconds) }
    func setCrossfadeEnabled(_ enabled: Bool) {
        guard supportsDJ, let kithara else { return }
        do {
            try kithara.setCrossfadeSettings(CrossfadeSettings(duration: .seconds(enabled ? crossfadeDuration : 0), curve: crossfadeCurve, depth: crossfadeDepth, position: crossfadePivot))
            crossfadeEnabled = enabled
        } catch { errorMessage = String(describing: error) }
    }
    func setCrossfade(duration: Float? = nil, curve: CrossfadeCurve? = nil, depth: Float? = nil, pivot: Float? = nil) {
        guard canConfigureCrossfade, let kithara else { return }
        do {
            let settings = try CrossfadeSettings(duration: .seconds(duration ?? crossfadeDuration), curve: curve ?? crossfadeCurve, depth: depth ?? crossfadeDepth, position: pivot ?? crossfadePivot)
            try kithara.setCrossfadeSettings(settings)
            let accepted = kithara.crossfadeSettings
            if case .seconds(let seconds) = accepted.duration { crossfadeDuration = seconds }
            crossfadeCurve = accepted.curve
            crossfadeDepth = accepted.depth
            crossfadePivot = accepted.position
        } catch { errorMessage = String(describing: error) }
    }
    func onSeekStarted() { guard canSeek else { return }; isSeeking = true }
    func onSeekEnded(_ value: Double) {
        guard canSeek else { return }
        let revision = generation
        let occurrence = player.currentAudioItem?.uuid
        player.seek(to: value, tolerance: nil) { [weak self] finished in
            Task { @MainActor in
                guard let self, self.generation == revision, self.player.currentAudioItem?.uuid == occurrence else { return }
                self.isSeeking = false
                self.currentTime = self.player.currentTime
                self.errorMessage = finished ? nil : "Seek failed"
            }
        }
    }
}

private func formatTime(_ seconds: TimeInterval) -> String {
    guard seconds.isFinite, seconds >= 0 else { return "--:--" }
    return String(format: "%d:%02d", Int(seconds) / 60, Int(seconds) % 60)
}

extension Array {
    subscript(safe index: Int) -> Element? { indices.contains(index) ? self[index] : nil }
}
