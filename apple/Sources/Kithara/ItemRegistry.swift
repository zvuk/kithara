import KitharaFFI

struct ItemRegistry {
    // Representation references are opaque; the SDK transports their identity without accessing their state.
    struct Entry: @unchecked Sendable {
        let item: KitharaPlayerItem
        let representation: AnyObject?
        let version: UInt64
    }

    enum Selection { case initial(KitharaFFI.TrackId?), native(KitharaFFI.TrackId) }

    private var committed: [KitharaFFI.TrackId: Entry] = [:]
    private var staged: [UInt64: Entry] = [:]
    var selection = Selection.initial(nil)
    private var pending = 0
    private var revision: UInt64 = 0

    var settledRevision: UInt64? { pending == 0 ? revision : nil }

    var entries: [KitharaFFI.TrackId: Entry] {
        var snapshot = committed
        for entry in staged.values {
            let id = entry.item.ffiTrackId
            if committed[id] == nil && (snapshot[id].map { $0.version < entry.version } ?? true) {
                snapshot[id] = entry
            }
        }
        return snapshot
    }

    subscript(id: KitharaFFI.TrackId) -> Entry? {
        committed[id] ?? staged.values.lazy
            .filter { $0.item.ffiTrackId == id }
            .max { $0.version < $1.version }
    }

    mutating func currentEntry(native current: KitharaFFI.TrackId?, queued ids: [KitharaFFI.TrackId]) -> Entry? {
        if let current, ids.contains(current), let entry = committed[current] { selection = .native(current); return entry }
        if ids.isEmpty { selection = .initial(nil); return nil }
        if case .native(let previous) = selection, !ids.contains(previous) { selection = .initial(nil) }
        guard case .initial(let initial) = selection else { return nil }
        let id = initial.flatMap { ids.contains($0) ? $0 : nil } ?? ids.first
        selection = .initial(id)
        return id.flatMap { committed[$0] }
    }

    func committedEntry(for id: KitharaFFI.TrackId) -> Entry? { committed[id] }

    mutating func beginMutation() -> UInt64 {
        pending += 1
        revision += 1
        return revision
    }

    mutating func beginInsertion(_ item: KitharaPlayerItem, representation: AnyObject?) -> UInt64 {
        let version = beginMutation()
        let id = item.ffiTrackId
        staged[version] = Entry(item: item, representation: representation ?? committed[id]?.representation, version: version)
        return version
    }

    mutating func finishInsertion(_ version: UInt64, accepted: Bool) -> (Entry?, Entry?) {
        guard let entry = staged.removeValue(forKey: version) else {
            preconditionFailure("Insertion version must be pending")
        }
        let id = entry.item.ffiTrackId
        let isLatest = committed[id].map { $0.version < version } ?? true
        let previous = accepted && isLatest ? committed.updateValue(entry, forKey: id) : nil
        return (entry, previous)
    }

    mutating func finishMutation() -> UInt64? {
        pending -= 1
        revision += 1
        return pending == 0 ? revision : nil
    }

    mutating func reconcile(_ ids: [KitharaFFI.TrackId], at version: UInt64) -> [KitharaFFI.TrackId: Entry] {
        guard pending == 0, revision == version else { return [:] }
        let live = Set(ids)
        let retired = committed.filter { !live.contains($0.key) }
        for id in retired.keys { committed.removeValue(forKey: id) }
        if ids.isEmpty { selection = .initial(nil) }
        else if case .initial(let id) = selection, id.map(live.contains) != true { selection = .initial(ids.first) }
        return retired
    }
}
