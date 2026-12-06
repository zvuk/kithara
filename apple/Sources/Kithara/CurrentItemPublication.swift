import Combine

final class CurrentItemPublication {
    private let subject = CurrentValueSubject<ItemRegistry.Entry?, Never>(nil)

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
}
