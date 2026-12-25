import Combine
import Foundation

@MainActor
final class PlayerViewModelCombine: PlayerViewModelBase {
    override func observe<Value: Sendable>(_ events: DemoEvents<Value>, receive: @escaping (Value) -> Void) -> DemoObservation {
        events.receive(on: DispatchQueue.main).sink(receiveValue: receive)
    }
}
