import Foundation
import RxSwift

@MainActor
final class PlayerViewModelRx: PlayerViewModelBase {
    override func observe<Value: Sendable>(_ events: DemoEvents<Value>, receive: @escaping (Value) -> Void) -> DemoObservation {
        let subscription = events.demoObservable().observe(on: MainScheduler.asyncInstance).subscribe(onNext: receive)
        return DemoObservation { subscription.dispose() }
    }
}
