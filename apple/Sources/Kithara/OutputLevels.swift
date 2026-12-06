import KitharaFFI

/// Linear absolute sample peaks of one complete stereo output window.
///
/// Values are amplitudes, not dBFS: `1.0` is full scale and louder output
/// reads above it.
public struct OutputLevels: Equatable, Sendable {
    /// Absolute sample peak of the left channel, in linear amplitude.
    public let left: Float
    /// Absolute sample peak of the right channel, in linear amplitude.
    public let right: Float

    /// Creates a stereo peak reading from linear channel amplitudes.
    public init(left: Float, right: Float) {
        self.left = left
        self.right = right
    }

    init(_ levels: FfiOutputLevels) {
        self.init(left: levels.left, right: levels.right)
    }
}
