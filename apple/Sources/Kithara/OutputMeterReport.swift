/// Linear sample peaks for one complete stereo window of the player's output.
public struct OutputMeterReport: Equatable, Sendable {
    public let left: Float
    public let right: Float
    /// Changes when the renderer completes another stereo window.
    public let sequence: UInt64
}
