import KitharaFFI

/// Output backend for the process-wide audio host.
public enum RealtimeOutput: Sendable, Equatable {
    /// Platform audio output device.
    case device
    /// Device-free realtime pacer that pulls audio blocks without opening hardware.
    case null

    var ffi: FfiRealtimeOutput {
        switch self {
        case .device: .device
        case .null: .null
        }
    }
}

/// Configure the output backend for the process-wide audio host.
///
/// Call before creating the first ``KitharaPlayer``. Repeating the active
/// mode succeeds; requesting a different mode after the host has started
/// throws ``KitharaError/invalidArgument(_:)``.
public func setHostOutput(_ output: RealtimeOutput) throws {
    do {
        try KitharaFFI.setHostOutput(output: output.ffi)
    } catch let ffiError as FfiError {
        throw KitharaError(ffi: ffiError)
    }
}
