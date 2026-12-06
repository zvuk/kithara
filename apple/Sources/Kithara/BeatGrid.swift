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
    public let audioId: TrackId
    public let uuid: Int64
    public let status: SyncStatus
    public let reason: String?
}

/// One linked queue observation from the native owner.
public struct PlayerSynchronization: Sendable, Equatable {
    public let requested: Bool
    public let keyLock: Bool?
    public let tracks: [TrackSynchronization]
}
