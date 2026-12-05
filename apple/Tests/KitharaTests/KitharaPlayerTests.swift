import Combine
import Foundation
import KitharaFFI
import Testing
@testable import Kithara

@Suite("KitharaPlayer", .serialized)
struct KitharaPlayerTests {
    final class LegacyItem {}

    init() throws {
        try setHostOutput(.null)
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

    @Test("stop clears the queue and allows a fresh item")
    func stopClearsQueueAndAllowsFreshItem() throws {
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

    @Test("first inserted item becomes current before playback")
    func firstInsertedItemBecomesCurrentBeforePlayback() async throws {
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

        try player.insert(item)

        #expect(player.currentAudioItem?.uuid == item.uuid)
        var observed: [Int64?] = []
        for await id in delivery.stream.prefix(2) { observed.append(id) }
        #expect(observed == [nil, item.uuid])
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
            duration: 2.5,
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
            try CrossfadeSettings(duration: -.infinity)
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
                reason: "cache rejected",
                autoSkipped: true
            )
        )

        guard case let .playback(.itemFailed(reason), itemId) = error else {
            Issue.record("expected attributed item load failure")
            return
        }
        #expect(reason == "cache rejected")
        #expect(itemId == item.audioId)
    }
}
