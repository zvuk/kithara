import Combine
import Testing
@testable import Kithara

@Suite("ConcurrentItemRegistry", .serialized)
struct ConcurrentItemRegistry {
    final class Representation {}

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
            publication.publish(registry.currentEntry(native: item.ffiTrackId, queued: []))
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
