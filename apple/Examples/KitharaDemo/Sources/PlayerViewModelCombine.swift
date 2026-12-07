import Combine
import Foundation
import Kithara

@MainActor
final class PlayerViewModelCombine: PlayerViewModelBase {
    private var subscriptions = Set<AnyCancellable>()
    private var itemSubscriptions: [Int64: AnyCancellable] = [:]

    override func bindEvents() {
        let revision = generation
        player.eventPublisher.receive(on: DispatchQueue.main).sink { [weak self] event in
            guard let self, self.generation == revision else { return }
            self.handlePlayerEvent(event)
        }.store(in: &subscriptions)
    }
    override func subscribeItem(_ item: any AudioPlayerItemProtocol) {
        let revision = generation
        itemSubscriptions[item.uuid] = item.eventPublisher.receive(on: DispatchQueue.main).sink { [weak self, weak item] event in
            guard let self, let item, self.generation == revision else { return }
            self.handleItemEvent(event, item: item)
        }
    }
    override func unsubscribeItem(_ id: Int64) { itemSubscriptions[id] = nil }
    override func clearBindings() { subscriptions.removeAll(); itemSubscriptions.removeAll() }
}
