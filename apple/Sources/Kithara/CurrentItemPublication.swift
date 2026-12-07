import Combine
import Foundation

final class CurrentItemPublication: @unchecked Sendable {
    private let subject = CurrentValueSubject<ItemRegistry.Entry?, Never>(nil)
    private let captureLock = NSLock()

    var items: AnyPublisher<KitharaPlayerItem?, Never> {
        subject
            .map { $0?.item }
            .removeDuplicates { $0?.ffiTrackId == $1?.ffiTrackId }
            .eraseToAnyPublisher()
    }

    func representations<T: AnyObject>(as type: T.Type = T.self) -> AnyPublisher<T?, Never> {
        subject.map { $0?.representation as? T }.eraseToAnyPublisher()
    }

    func publish(_ snapshot: ItemRegistry.Entry?) {
        let previous = subject.value
        if previous?.item.ffiTrackId != snapshot?.item.ffiTrackId
            || previous?.representation !== snapshot?.representation {
            subject.send(snapshot)
        }
    }

    func captureAndEnqueue(on queue: DispatchQueue, snapshot: () -> ItemRegistry.Entry?) {
        captureLock.lock()
        defer { captureLock.unlock() }
        let value = snapshot()
        queue.async { [weak self] in self?.publish(value) }
    }
}
