import Combine
import Foundation
import KitharaFFI
import Testing
@testable import Kithara

@Suite("KitharaPlayer", .serialized)
struct KitharaPlayerTests {
    final class LegacyItem {}

    @Test("Overlapping refused insertions preserve committed representations", arguments: [false, true], [false, true])
    func overlappingRefusedInsertions(hasCommitted: Bool, firstFailsFirst: Bool) {
        let item = KitharaPlayerItem(url: "https://example.invalid/registry.mp3")
        let original = LegacyItem()
        var registry = ItemRegistry()
        if hasCommitted {
            let version = registry.beginInsertion(item, representation: original)
            withExtendedLifetime(registry.finishInsertion(version, accepted: true)) {}
            _ = registry.finishMutation()
        }

        weak var firstRepresentation: LegacyItem?
        weak var secondRepresentation: LegacyItem?
        let first = {
            let representation = LegacyItem()
            firstRepresentation = representation
            return registry.beginInsertion(item, representation: representation)
        }()
        let second = {
            let representation = LegacyItem()
            secondRepresentation = representation
            return registry.beginInsertion(item, representation: representation)
        }()
        for version in firstFailsFirst ? [first, second] : [second, first] {
            withExtendedLifetime(registry.finishInsertion(version, accepted: false)) {}
            _ = registry.finishMutation()
        }

        let expectedItem: KitharaPlayerItem? = hasCommitted ? item : nil
        let expectedRepresentation: LegacyItem? = hasCommitted ? original : nil
        #expect(registry[item.ffiTrackId]?.item === expectedItem)
        #expect((registry[item.ffiTrackId]?.representation as? LegacyItem) === expectedRepresentation)
        #expect(firstRepresentation == nil, "the first refused stage is not retained")
        #expect(secondRepresentation == nil, "the second refused stage is not retained")
    }

    @Test("Accepted representation survives another pending refusal", arguments: [false, true])
    func acceptedRepresentationSurvivesRefusal(acceptsFirst: Bool) {
        let item = KitharaPlayerItem(url: "https://example.invalid/registry.mp3")
        let accepted = LegacyItem()
        let refused = LegacyItem()
        var registry = ItemRegistry()
        let first = registry.beginInsertion(item, representation: accepted)
        let second = registry.beginInsertion(item, representation: refused)
        #expect(registry[item.ffiTrackId]?.representation === refused)

        func finish(_ version: UInt64, accepted: Bool) {
            withExtendedLifetime(registry.finishInsertion(version, accepted: accepted)) {}
            _ = registry.finishMutation()
        }
        if acceptsFirst {
            finish(first, accepted: true)
            #expect(registry[item.ffiTrackId]?.representation === accepted)
            finish(second, accepted: false)
        } else {
            finish(second, accepted: false)
            finish(first, accepted: true)
        }
        #expect(registry[item.ffiTrackId]?.representation === accepted)
        #expect(registry.entries.count == 1)
    }

    @Test("A nil representation inherits only committed state", arguments: [false, true])
    func nilRepresentationNeverInheritsARefusedStage(hasCommitted: Bool) {
        let item = KitharaPlayerItem(url: "https://example.invalid/registry.mp3")
        let original = LegacyItem()
        var registry = ItemRegistry()
        if hasCommitted {
            let version = registry.beginInsertion(item, representation: original)
            withExtendedLifetime(registry.finishInsertion(version, accepted: true)) {}
            _ = registry.finishMutation()
        }
        weak var failedRepresentation: LegacyItem?
        let refused = {
            let representation = LegacyItem()
            failedRepresentation = representation
            return registry.beginInsertion(item, representation: representation)
        }()
        let accepted = registry.beginInsertion(item, representation: nil)
        withExtendedLifetime(registry.finishInsertion(refused, accepted: false)) {}
        _ = registry.finishMutation()
        withExtendedLifetime(registry.finishInsertion(accepted, accepted: true)) {}
        _ = registry.finishMutation()

        let expectedRepresentation: LegacyItem? = hasCommitted ? original : nil
        #expect(registry[item.ffiTrackId]?.item === item)
        #expect((registry[item.ffiTrackId]?.representation as? LegacyItem) === expectedRepresentation)
        #expect(failedRepresentation == nil)
    }

    init() throws {
        try setHostOutput(.null)
    }

    @Test("Concurrent mutation snapshots retain capture order through delivery")
    func concurrentMutationSnapshotsRetainCaptureOrder() {
        let old = KitharaPlayerItem(url: "https://example.invalid/old.mp3")
        let next = KitharaPlayerItem(url: "https://example.invalid/next.mp3")
        let oldEntry = ItemRegistry.Entry(item: old, representation: nil, version: 1)
        let nextEntry = ItemRegistry.Entry(item: next, representation: nil, version: 2)
        let publication = CurrentItemPublication()
        let delivery = DispatchQueue(label: "test.current-item-delivery")
        let observed = LockedValue<[UInt64?]>([])
        publication.publish(oldEntry)
        let subscription = publication.items.sink { item in
            observed.withLock { $0.append(item?.ffiTrackId) }
        }
        defer { subscription.cancel() }
        let captured = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let secondCaptured = DispatchSemaphore(value: 0)
        let completed = DispatchGroup()
        completed.enter()
        DispatchQueue.global().async {
            publication.captureAndEnqueue(on: delivery) {
                captured.signal()
                release.wait()
                return nil
            }
            completed.leave()
        }
        #expect(captured.wait(timeout: .now() + 2) == .success)
        completed.enter()
        DispatchQueue.global().async {
            publication.captureAndEnqueue(on: delivery) {
                secondCaptured.signal()
                return nextEntry
            }
            completed.leave()
        }
        #expect(secondCaptured.wait(timeout: .now() + 0.1) == .timedOut,
                "a later capture must wait for the earlier submission")
        release.signal()
        #expect(completed.wait(timeout: .now() + 2) == .success)
        delivery.sync {}
        #expect(observed.withLock { $0 } == [old.ffiTrackId, nil, next.ffiTrackId])
    }

    @Test("setHostOutput rejects mode change after host starts")
    func setHostOutputRejectsModeChangeAfterHostStarts() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        try setHostOutput(.null)
        do {
            try setHostOutput(.device)
            Issue.record("expected invalidArgument when switching host output after start")
        } catch let error as KitharaError {
            guard case .invalidArgument = error else {
                Issue.record("expected KitharaError.invalidArgument, got \(error)")
                return
            }
        }
        _ = player
    }

    @Test("init creates player with unknown status")
    func initCreatesPlayerWithUnknownStatus() {
        let player = KitharaPlayer()
        player.isMuted = true
        #expect(player.status == .unknown)
        #expect(player.currentTime == 0.0)
        #expect(player.duration == nil)
    }

    @Test("playing rate is 1.0")
    func playingRateIsOne() {
        let player = KitharaPlayer()
        player.isMuted = true
        #expect(player.playingRate == 1.0)
    }

    @Test("items() starts empty")
    func itemsStartsEmpty() {
        let player = KitharaPlayer()
        player.isMuted = true
        #expect(player.items().isEmpty)
    }

    @Test("removeAllItems on empty queue does not crash")
    func removeAllItemsOnEmpty() {
        let player = KitharaPlayer()
        player.isMuted = true
        player.removeAllItems()
        #expect(player.items().isEmpty)
    }

    @Test("stop removes the only item and allows a fresh item")
    func stopRemovesOnlyItemAndAllowsFreshItem() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let old = KitharaPlayerItem(url: "https://example.com/old.mp3")
        try player.insert(old)

        player.stop()

        #expect(player.items().isEmpty)
        #expect(player.itemCount == 0)
        #expect(player.currentAudioItem == nil)

        let fresh = KitharaPlayerItem(url: "https://example.com/fresh.mp3")
        try player.insert(fresh)
        #expect(player.itemCount == 1)
        #expect(player.items().first === fresh)
    }

    @Test("stop preserves the empty publication before reusing a caller uuid")
    func stopPublishesEmptyBeforeSameUuidReinsert() throws {
        let source = try makeSilentWav()
        defer { try? FileManager.default.removeItem(at: source) }
        let player = KitharaPlayer()
        player.isMuted = true
        let old = KitharaPlayerItem(url: source.absoluteString, audioId: 42, uuid: 17)
        let next = KitharaPlayerItem(url: source.absoluteString, audioId: 42, uuid: 17)
        let observed = LockedValue<[KitharaPlayerItem?]>([])
        let blocksFirst = LockedValue(true)
        let entered = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let completed = DispatchSemaphore(value: 0)
        let subscription = player.currentItem.sink { item in
            observed.withLock { $0.append(item) }
            if item === old && blocksFirst.withLock({ value in
                let result = value
                value = false
                return result
            }) {
                entered.signal()
                release.wait()
            }
            if item === next && observed.withLock({ values in
                guard let first = values.firstIndex(where: { $0 === old }) else { return false }
                return values.dropFirst(first + 1).contains { $0 == nil }
            }) {
                completed.signal()
            }
        }
        defer { release.signal(); subscription.cancel(); player.removeAllItems() }
        try player.insert(old)
        let initial = entered.wait(timeout: .now() + 1)
        try #require(initial == .success)
        player.stop()
        try player.insert(next)
        #expect(player.currentAudioItem === next)
        release.signal()
        #expect(completed.wait(timeout: .now() + 1) == .success)
        #expect(observed.withLock { $0.map { $0?.ffiTrackId } } == [nil, old.ffiTrackId, nil, next.ffiTrackId])
    }

    @Test("stop pauses and removes only the current item")
    func stopPreservesFollowingItem() async throws {
        let source = try makeSilentWav()
        let player = KitharaPlayer()
        let current = KitharaPlayerItem(url: source.absoluteString)
        let next = KitharaPlayerItem(url: source.absoluteString)
        defer {
            player.removeAllItems()
            try? FileManager.default.removeItem(at: source)
        }
        try player.append(current)
        try player.append(next)
        player.play()
        let deadline = ContinuousClock.now + .seconds(5)
        while player.currentTime < 0.05 && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(player.currentTime >= 0.05)

        player.stop()
        let stopped = ContinuousClock.now + .seconds(1)
        let ready = LockedValue(false)
        let subscription = next.readyToPlay.sink { ready.withLock { $0 = true } }
        defer { subscription.cancel() }
        while (!ready.withLock({ $0 }) || player.currentAudioItem !== next || player.currentRate != 0)
            && ContinuousClock.now < stopped {
            try await Task.sleep(for: .milliseconds(5))
        }
        try #require(ready.withLock { $0 }, "following item finishes loading")
        try #require(player.currentAudioItem === next, "following item becomes current")
        try #require(player.currentRate == 0, "pause is applied before checking the following item")
        let settled = ContinuousClock.now + .milliseconds(250)
        while ContinuousClock.now < settled {
            #expect(player.currentRate == 0, "following item remains paused after loading")
            try await Task.sleep(for: .milliseconds(5))
        }

        #expect(player.itemCount == 1)
        #expect(player.items().first === next)
        #expect(player.currentRate == 0)
        #expect(player.currentTime < 0.1, "the following item must not run through to its natural end")
    }

    @Test("default configs share one store while explicit stores remain isolated")
    func defaultStoreIsShared() {
        let first = KitharaPlayer.Config()
        let second = KitharaPlayer.Config()
        #expect(first.store === second.store)
        let explicit = AssetStore(root: FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString).path)
        let configured = KitharaPlayer.Config(store: explicit)
        #expect(configured.store === explicit)
        #expect(configured.store !== first.store)
    }

    @Test("Output meter readers share a measurement with independent cursors")
    func outputMeterReadersShareMeasurement() async throws {
        let player = KitharaPlayer()
        let first = try player.openOutputMeter()
        let second = try player.openOutputMeter()
        let silence = OutputLevels(left: 0, right: 0)
        #expect(try await nextLevels(first) == silence)
        #expect(second.poll() == silence, "another reader's poll does not consume the window")
        #expect(first.latest() == silence)
        #expect(first.latest() == silence, "latest never consumes")

        first.close()
        first.close()
        #expect(first.latest() == nil)
        #expect(first.poll() == nil)
        #expect(try await nextLevels(second) == silence, "the remaining reader keeps reading")

        second.close()
        let reopened = try player.openOutputMeter()
        #expect(try await nextLevels(reopened) == silence)
        reopened.close()
        #expect(reopened.poll() == nil)
    }

    private func nextLevels(_ meter: OutputMeter) async throws -> OutputLevels {
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(2)
        while clock.now < deadline {
            if let levels = meter.poll() {
                return levels
            }
            try await clock.sleep(for: .milliseconds(20))
        }
        throw KitharaError.internal("Output meter did not publish a fresh window")
    }

    @Test("snapshot returns consistent state")
    func snapshotReturnsConsistentState() {
        let player = KitharaPlayer()
        player.isMuted = true
        let snap = player.snapshot
        #expect(snap.rate == 0.0)
        #expect(snap.playingRate == 1.0)
        #expect(snap.currentTime == nil)
        #expect(snap.duration == nil)
    }

    @Test("currentAudioItem nil when queue empty")
    func currentAudioItemNilWhenEmpty() {
        let player = KitharaPlayer()
        player.isMuted = true
        #expect(player.currentAudioItem == nil)
    }

    @Test("first inserted or appended item becomes current before playback", arguments: [false, true])
    func firstInsertedOrAppendedItemBecomesCurrentBeforePlayback(appends: Bool) async throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let delivery = AsyncStream<Int64?>.makeStream()
        let cancellable = player.currentItem.sink { item in
            delivery.continuation.yield(item?.uuid)
        }
        defer { cancellable.cancel(); delivery.continuation.finish() }

        let item = KitharaPlayerItem(
            url: "https://example.com/first.mp3",
            audioId: 42,
            uuid: 123
        )

        if appends { try player.append(item) } else { try player.insert(item) }

        #expect(player.currentAudioItem === item)
        var observed: [Int64?] = []
        for await id in delivery.stream.prefix(2) { observed.append(id) }
        #expect(observed == [nil, item.uuid])
    }

    @Test("insert without anchor adds at the head while append adds at the tail")
    func insertAndAppendPreserveOrderAndIdentity() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let middle = KitharaPlayerItem(url: "https://example.com/middle.mp3", audioId: 1, uuid: 1)
        let head = KitharaPlayerItem(url: "https://example.com/head.mp3", audioId: 2, uuid: 2)
        let tail = KitharaPlayerItem(url: "https://example.com/tail.mp3", audioId: 3, uuid: 3)
        defer { player.removeAllItems() }

        try player.append(middle)
        try player.insert(head)
        try player.append(tail)

        let items = player.items()
        #expect(items.map(ObjectIdentifier.init) == [head, middle, tail].map(ObjectIdentifier.init))
    }

    @Test("insert after an absent item reports one error and leaves no registration")
    func insertAfterAbsentItemIsRefused() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let queued = KitharaPlayerItem(url: "https://example.com/queued.mp3", audioId: 1, uuid: 1)
        let absent = KitharaPlayerItem(url: "https://example.com/absent.mp3", audioId: 2, uuid: 2)
        let attempted = KitharaPlayerItem(url: "https://example.com/attempted.mp3", audioId: 3, uuid: 3)
        defer { player.removeAllItems() }
        try player.append(queued)
        var observed: [KitharaPlayerError] = []
        let cancellable = player.contextualError.sink { observed.append($0) }
        defer { cancellable.cancel() }

        #expect(throws: KitharaError.self) {
            try player.insert(attempted, after: absent)
        }

        #expect(observed.count == 1)
        guard case let .command(_, itemId) = observed.first else {
            Issue.record("expected command error")
            return
        }
        #expect(itemId == attempted.audioId)
        #expect(player.items().count == 1)
        #expect(player.items().first === queued)
        #expect(player.currentAudioItem === queued)
        let lateFailure = player.playerError(
            from: .trackLoadFailed(
                itemId: attempted.ffiTrackId,
                failure: FfiSourceFailure(kind: .other, detail: "late"),
                autoSkipped: false
            )
        )
        // Pins public attribution: the refused track id must not resolve to an audio id,
        // independent of reconcile retiring orphaned native entries after the mutation.
        #expect(lateFailure?.itemId == nil, "a refused insertion leaves no wrapper to attribute")
    }

    @Test("advanceToNextItem is a non-throwing no-op on the last item")
    func advanceToNextItemIsANoOpOnTheLastItem() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let only = KitharaPlayerItem(
            url: "https://example.com/only.mp3",
            audioId: 42,
            uuid: 123
        )
        var errors: [KitharaPlayerError] = []
        let cancellable = player.contextualError.sink { errors.append($0) }

        try player.insert(only)
        player.advanceToNextItem()

        #expect(player.currentAudioItem?.uuid == only.uuid)
        #expect(player.items().map(\.uuid) == [only.uuid])
        #expect(errors.isEmpty)
        _ = cancellable
    }

    @Test("represented item follows queue identity")
    func representedItemFollowsQueueIdentity() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let represented = LegacyItem()
        let item = KitharaPlayerItem(
            url: "https://example.com/represented.mp3",
            audioId: 42,
            uuid: 123
        )

        try player.insert(item, representing: represented)

        #expect(player.currentItemRepresentation(as: LegacyItem.self) === represented)
        #expect(player.itemRepresentations(as: LegacyItem.self).first === represented)

        try player.remove(item)

        #expect(player.currentItemRepresentation(as: LegacyItem.self) == nil)
        #expect(player.itemRepresentations(as: LegacyItem.self).isEmpty)
    }

    @Test("setupNetwork stores auth token")
    func setupNetworkStoresAuthToken() {
        let player = KitharaPlayer()
        player.isMuted = true
        // setupNetwork is fire-and-forget; we just verify the call
        // path doesn't throw. Header-side asserts are covered by the
        // Rust-level FFI tests.
        player.setupNetwork(authToken: "demo-token-123")
        #expect(player.status == .unknown)
    }

    @Test("typed queue policy and complete crossfade profile round trip")
    func typedQueuePolicyRoundTrips() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let settings = try CrossfadeSettings(
            duration: .seconds(2.5),
            curve: .linear,
            depth: 0.25,
            position: 0.3
        )
        try player.setCrossfadeSettings(settings)
        try player.setPlaybackOrder(.shuffle)
        try player.setActionAtItemEnd(.pause)
        #expect(player.crossfadeSettings == settings)
        #expect(player.playbackOrder == .shuffle)
        #expect(player.actionAtItemEnd == .pause)
    }

    @Test("crossfade settings reject invalid values")
    func crossfadeSettingsRejectInvalidValues() {
        #expect(throws: KitharaError.self) {
            try CrossfadeSettings(duration: .seconds(-.infinity))
        }
        #expect(throws: KitharaError.self) {
            try CrossfadeSettings(depth: .nan)
        }
        #expect(throws: KitharaError.self) {
            try CrossfadeSettings(position: 1)
        }
    }

    @Test("command errors are emitted with affected item id")
    func commandErrorsAreEmittedWithAffectedItemId() {
        let player = KitharaPlayer()
        player.isMuted = true
        var observed: [KitharaPlayerError] = []
        let cancellable = player.contextualError.sink { error in
            observed.append(error)
        }

        let item = KitharaPlayerItem(
            url: "https://example.com/not-in-queue.mp3",
            audioId: 42,
            uuid: 123
        )
        var thrown: Error?
        do {
            try player.remove(item)
        } catch {
            thrown = error
        }

        #expect(thrown is KitharaError)
        #expect(observed.count == 1)
        #expect(observed.first?.itemId == item.audioId)
        if case .command = observed.first {
        } else {
            Issue.record("expected command error")
        }
        _ = cancellable
    }

    @Test("track load failures preserve reason and item id")
    func trackLoadFailuresPreserveReasonAndItemId() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let item = KitharaPlayerItem(
            url: "https://example.com/failing.mp3",
            audioId: 42,
            uuid: 123
        )
        try player.insert(item)

        let error = player.playerError(
            from: .trackLoadFailed(
                itemId: item.ffiTrackId,
                failure: FfiSourceFailure(kind: .unavailable, detail: "cache rejected"),
                autoSkipped: true
            )
        )

        guard case let .playback(.itemFailed(failure), itemId) = error else {
            Issue.record("expected attributed item load failure")
            return
        }
        #expect(failure.detail == "cache rejected")
        #expect(failure.kind == .unavailable)
        #expect(itemId == item.audioId)
    }

    @Test("late rate subscriber receives the current paused value once")
    func lateRateSubscriberReceivesCurrentPausedValueOnce() {
        let player = KitharaPlayer()
        let observed = LockedValue<[Float]>([])
        let cancellable = player.rate.sink { rate in
            observed.withLock { $0.append(rate) }
        }

        #expect(player.currentRate == 0.0)
        #expect(observed.withLock { $0 } == [0.0])
        _ = cancellable
    }

    @Test("late rate subscriber joining during active playback receives non-zero rate then pause")
    func lateRateSubscriberDuringActivePlaybackReceivesCurrentRateThenPause() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let fixtureURL = try makeSilentWav()
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        try player.insert(KitharaPlayerItem(url: fixtureURL.absoluteString))
        let driver = RateRecorder(player.rate)

        player.playingRate = 1.5
        player.play()
        #expect(driver.wait { $0.last == 1.5 } == [0.0, 1.5])

        let late = RateRecorder(player.rate)
        #expect(late.values == [1.5])

        player.pause()
        #expect(driver.wait { $0.last == 0.0 } == [0.0, 1.5, 0.0])
        #expect(late.wait { $0.last == 0.0 } == [1.5, 0.0])
    }

    @Test("late rate subscribers receive current and subsequent real changes")
    func lateRateSubscribersReceiveCurrentAndSubsequentRealChanges() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let first = RateRecorder(player.rate)
        #expect(first.values == [0.0])

        let fixtureURL = try makeSilentWav()
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        try player.insert(KitharaPlayerItem(url: fixtureURL.absoluteString))

        player.play()
        #expect(first.wait { $0.last == 1.0 } == [0.0, 1.0])
        player.pause()
        #expect(first.wait { $0.last == 0.0 } == [0.0, 1.0, 0.0])

        let second = RateRecorder(player.rate)
        #expect(second.values == [0.0])

        player.playingRate = 1.5
        player.play()
        #expect(first.wait { $0.last == 1.5 } == [0.0, 1.0, 0.0, 1.5])
        #expect(second.wait { $0.last == 1.5 } == [0.0, 1.5])
    }

    @Test("late rate subscriber never replays a queued transition older than its first value")
    func lateRateSubscriberObservesContiguousSuffixOfEventOrder() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let fixtureURL = try makeSilentWav()
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        try player.insert(KitharaPlayerItem(url: fixtureURL.absoluteString))
        let driver = RateRecorder(player.rate)

        player.play()
        #expect(driver.wait { $0.last == 1.0 } == [0.0, 1.0])

        // Issue a burst of transitions and subscribe while their events can
        // still be queued in the FFI pump.
        player.pause()
        player.playingRate = 1.5
        player.play()
        player.pause()
        let deliveredBeforeSubscribe = driver.values.count
        let late = RateRecorder(player.rate)

        // A final distinct transition acts as a delivery barrier for both.
        player.playingRate = 2.0
        player.play()
        let all = driver.wait { $0.last == 2.0 }
        let suffix = late.wait { $0.last == 2.0 }

        #expect(all.last == 2.0)
        #expect(suffix.last == 2.0)
        let start = all.count - suffix.count
        #expect(start >= deliveredBeforeSubscribe - 1,
                "late subscriber started before its subscription point: all=\(all) late=\(suffix)")
        #expect(start >= 0 && Array(all[max(start, 0)...]) == suffix,
                "late subscriber must observe a contiguous suffix of event order: all=\(all) late=\(suffix)")
    }

    @Test("item.load() resolves local WAV metadata before queue insertion")
    func itemLoadResolvesMetadataBeforeInsert() async throws {
        let wavURL = try Self.makeTemporaryWavFile(durationSeconds: 1.0)
        defer { try? FileManager.default.removeItem(at: wavURL) }

        let item = KitharaPlayerItem(url: wavURL.path)
        let result = await item.load()

        #expect(result.isPlayable)
        #expect(!result.hasProtectedContent)
        #expect(item.durationSec > 0.5)
    }

    @Test("player.load(_:) populates duration and playability before insert")
    func playerLoadPopulatesDurationAndPlayabilityBeforeInsert() async throws {
        let wavURL = try Self.makeTemporaryWavFile(durationSeconds: 1.0)
        defer { try? FileManager.default.removeItem(at: wavURL) }

        let player = KitharaPlayer()
        player.isMuted = true
        let item = KitharaPlayerItem(url: wavURL.path)
        let result = await player.load(item)

        #expect(result.isPlayable)
        #expect(!result.hasProtectedContent)
        #expect(item.durationSec > 0.5)

        try player.insert(item)
        #expect(player.currentAudioItem?.id == item.id)
    }

    @Test("early seek during insert preserves target position")
    func earlySeekDuringLoadPreservesTargetPosition() async throws {
        let wavURL = try Self.makeTemporaryWavFile(durationSeconds: 1.0)
        defer { try? FileManager.default.removeItem(at: wavURL) }

        let player = KitharaPlayer()
        player.isMuted = true
        let item = KitharaPlayerItem(url: wavURL.path)
        try player.insert(item)

        var immediateTime = 0.0
        let seekSettled: Bool = await withCheckedContinuation { continuation in
            player.seek(to: 0.4, tolerance: nil) { finished in
                continuation.resume(returning: finished)
            }
            immediateTime = player.currentTime
        }

        _ = await item.load()
        #expect(abs(immediateTime - 0.4) < 0.1)
        #expect(seekSettled)
        #expect(abs(player.currentTime - 0.4) < 0.1)
    }

    private static func makeTemporaryWavFile(durationSeconds: Double) throws -> URL {
        let sampleRate: UInt32 = 44_100
        let channels: UInt16 = 1
        let bitsPerSample: UInt16 = 16
        let frameCount = UInt32(Double(sampleRate) * durationSeconds)
        let dataByteCount = frameCount * UInt32(channels) * UInt32(bitsPerSample / 8)
        let riffChunkSize = UInt32(36) + dataByteCount
        let byteRate = sampleRate * UInt32(channels) * UInt32(bitsPerSample / 8)
        let blockAlign = channels * (bitsPerSample / 8)

        var data = Data(capacity: Int(44 + dataByteCount))
        data.append(contentsOf: "RIFF".utf8)
        data.appendLittleEndian(riffChunkSize)
        data.append(contentsOf: "WAVE".utf8)
        data.append(contentsOf: "fmt ".utf8)
        data.appendLittleEndian(UInt32(16))
        data.appendLittleEndian(UInt16(1))
        data.appendLittleEndian(channels)
        data.appendLittleEndian(sampleRate)
        data.appendLittleEndian(byteRate)
        data.appendLittleEndian(blockAlign)
        data.appendLittleEndian(bitsPerSample)
        data.append(contentsOf: "data".utf8)
        data.appendLittleEndian(dataByteCount)
        data.append(Data(count: Int(dataByteCount)))

        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("kithara-test-\(UUID().uuidString)")
            .appendingPathExtension("wav")
        try data.write(to: url)
        return url
    }
}

/// Records every value a rate publisher delivers. Each delivery signals a
/// semaphore, so waits block on real deliveries instead of polling a clock.
private final class RateRecorder: @unchecked Sendable {
    private let observed = LockedValue<[Float]>([])
    private let delivered = DispatchSemaphore(value: 0)
    private var cancellable: AnyCancellable?

    init(_ publisher: AnyPublisher<Float, Never>) {
        let observed = observed
        let delivered = delivered
        cancellable = publisher.sink { rate in
            observed.withLock { $0.append(rate) }
            delivered.signal()
        }
    }

    var values: [Float] {
        observed.withLock { $0 }
    }

    /// Blocks until `predicate` holds for the delivered values or a
    /// delivery does not arrive within `timeout`.
    func wait(timeout: DispatchTimeInterval = .seconds(5), until predicate: ([Float]) -> Bool) -> [Float] {
        while !predicate(values) {
            guard delivered.wait(timeout: .now() + timeout) == .success else {
                Issue.record("rate delivery timed out; observed \(values)")
                break
            }
        }
        return values
    }
}

private extension Data {
    mutating func appendLittleEndian<T: FixedWidthInteger>(_ value: T) {
        var little = value.littleEndian
        Swift.withUnsafeBytes(of: &little) { bytes in
            append(contentsOf: bytes)
        }
    }
}
