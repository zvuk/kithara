import KitharaFFI

/// A reader of one player's output peaks, after its volume and mute.
///
/// The player measures while any reader is open. Each reader keeps its own
/// ``poll()`` cursor. ``close()``, or releasing the reader, ends its reads;
/// closing the last reader stops the measurement.
public final class OutputMeter: @unchecked Sendable {
    private let inner: FfiOutputMeter

    init(_ inner: FfiOutputMeter) {
        self.inner = inner
    }

    deinit {
        inner.release()
    }

    /// The latest complete window this reader has yet to poll, or `nil`.
    public func poll() -> OutputLevels? {
        inner.poll().map(OutputLevels.init)
    }

    /// The latest complete window, without advancing ``poll()``.
    public func latest() -> OutputLevels? {
        inner.latest().map(OutputLevels.init)
    }

    /// Ends this reader; later reads return `nil`. Repeated calls do nothing.
    public func close() {
        inner.release()
    }
}
