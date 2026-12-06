import Foundation
import KitharaFFI

/// A prepared synchronization document supplied as a file, an API URL, or inline JSON.
/// External documents declare their encoding and use only their own request headers.
public typealias BeatGridSource = FfiBeatGridSource

/// Binary TrackAnalysis or the native beat-grid JSON schema.
public typealias BeatGridFormat = FfiBeatGridFormat

/// Applied alignment state, independently of the request to enable synchronization.
public typealias SyncStatus = FfiSyncStatus

/// A point on the native renderer's accepted crossfade gain law.
public typealias CrossfadeGains = FfiCrossfadeGains

/// Synchronization of one queue occurrence; repeated recordings retain distinct UUIDs.
public struct TrackSynchronization: Sendable, Equatable {
    /// Recording identifier for this queue occurrence.
    public let audioId: TrackId
    /// Identifier distinguishing this queue occurrence from repeats of the same recording.
    public let uuid: Int64
    /// Applied synchronization state for this queue occurrence.
    public let status: SyncStatus
    /// Explanation of a beat-grid failure, when available.
    public let reason: String?
}

/// One linked queue observation from the native owner.
public struct PlayerSynchronization: Sendable, Equatable {
    /// Whether synchronization has been requested for this queue.
    public let requested: Bool
    /// Applied key-lock setting, or nil when renderer controls are unavailable.
    public let keyLock: Bool?
    /// Synchronization states for the queue occurrences in this snapshot.
    public let tracks: [TrackSynchronization]
}
