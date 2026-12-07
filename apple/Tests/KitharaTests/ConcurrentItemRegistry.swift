import Combine
import Testing
@testable import Kithara

@Suite("ConcurrentItemRegistry", .serialized)
struct ConcurrentItemRegistry {
    final class Representation {}

    @Test("A stale native identity cannot hide the next paused queue head")
    func staleNativeIdentityDoesNotHideNewHead() throws {
        let old = KitharaPlayerItem(url: "https://example.invalid/radio.m3u8", audioId: 42, uuid: 17)
        let next = KitharaPlayerItem(url: "https://example.invalid/radio.m3u8", audioId: 42, uuid: 17)
        var registry = ItemRegistry()
        let first = registry.beginInsertion(old, representation: nil)
        withExtendedLifetime(registry.finishInsertion(first, accepted: true)) {}
        _ = registry.finishMutation()
        #expect(registry.currentEntry(native: old.ffiTrackId, queued: [old.ffiTrackId])?.item === old)
        _ = registry.beginMutation()
        let removalVersion = registry.finishMutation()
        let removal = try #require(removalVersion)
        withExtendedLifetime(registry.reconcile([], at: removal)) {}
        #expect(registry.currentEntry(native: old.ffiTrackId, queued: []) == nil)
        let insertion = registry.beginInsertion(next, representation: nil)
        withExtendedLifetime(registry.finishInsertion(insertion, accepted: true)) {}
        let insertionVersion = registry.finishMutation()
        let version = try #require(insertionVersion)
        withExtendedLifetime(registry.reconcile([next.ffiTrackId], at: version)) {}
        #expect(registry.currentEntry(native: nil, queued: [next.ffiTrackId])?.item === next)
    }

    @Test("Native selection remains authoritative while its occurrence is queued")
    func nativeSelectionRemainsAuthoritative() {
        let item = KitharaPlayerItem(url: "https://example.invalid/radio.m3u8")
        var registry = ItemRegistry()
        let version = registry.beginInsertion(item, representation: nil)
        withExtendedLifetime(registry.finishInsertion(version, accepted: true)) {}
        _ = registry.finishMutation()
        let selected = registry.currentEntry(native: item.ffiTrackId, queued: [item.ffiTrackId])
        #expect(selected?.item === item)
        let cleared = registry.currentEntry(native: nil, queued: [item.ffiTrackId])
        #expect(cleared == nil)
    }

    @Test("Removing the native occurrence exposes a following unseated item")
    func removedNativeOccurrenceExposesFollowingItem() throws {
        let old = KitharaPlayerItem(url: "https://example.invalid/old.mp3")
        let next = KitharaPlayerItem(url: "https://example.invalid/next.mp3")
        var registry = ItemRegistry()
        for item in [old, next] {
            let version = registry.beginInsertion(item, representation: nil)
            withExtendedLifetime(registry.finishInsertion(version, accepted: true)) {}
            _ = registry.finishMutation()
        }
        let selected = registry.currentEntry(native: old.ffiTrackId, queued: [old.ffiTrackId, next.ffiTrackId])
        #expect(selected?.item === old)
        _ = registry.beginMutation()
        let removal = registry.finishMutation()
        let version = try #require(removal)
        withExtendedLifetime(registry.reconcile([next.ffiTrackId], at: version)) {}
        let current = registry.currentEntry(native: nil, queued: [next.ffiTrackId])
        #expect(current?.item === next)
    }

    @Test("Notifications publish accepted representations across overlapping admission", arguments: [false, true], [false, true])
    func notificationBetweenStagingAndCompletion(hasCommitted: Bool, refusesFirst: Bool) {
        let item = KitharaPlayerItem(url: "https://example.invalid/registry.mp3")
        let original = Representation()
        let accepted = Representation()
        let refused = Representation()
        var registry = ItemRegistry()
        let publication = CurrentItemPublication()
        let observed = LockedValue<[Representation?]>([])
        let observedItems = LockedValue<[UInt64?]>([])
        let representations = publication.representations(as: Representation.self).sink { value in
            observed.withLock { $0.append(value) }
        }
        let items = publication.items.sink { value in
            observedItems.withLock { $0.append(value?.ffiTrackId) }
        }
        defer { representations.cancel(); items.cancel() }

        func notify() {
            publication.publish(registry.currentEntry(native: item.ffiTrackId, queued: [item.ffiTrackId]))
        }
        func complete(_ version: UInt64, accepted: Bool) {
            withExtendedLifetime(registry.finishInsertion(version, accepted: accepted)) {}
            _ = registry.finishMutation()
            notify()
        }
        if hasCommitted {
            complete(registry.beginInsertion(item, representation: original), accepted: true)
        }
        let first = registry.beginInsertion(item, representation: accepted)
        let second = registry.beginInsertion(item, representation: refused)
        notify()
        if refusesFirst {
            complete(second, accepted: false)
            complete(first, accepted: true)
        } else {
            complete(first, accepted: true)
            complete(second, accepted: false)
        }

        let expected: [Representation?] = hasCommitted ? [nil, original, accepted] : [nil, accepted]
        let identities = observed.withLock { $0.map { $0.map { ObjectIdentifier($0) } } }
        #expect(identities == expected.map { $0.map { ObjectIdentifier($0) } })
        #expect(observed.withLock { ($0.last ?? nil) === accepted })
        #expect(!observed.withLock { $0.contains { $0 === refused } })
        #expect(observedItems.withLock { $0 } == [nil, item.ffiTrackId])
    }
}
