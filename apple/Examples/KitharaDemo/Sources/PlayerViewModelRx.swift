#if KITHARA_RX
import Foundation
import Kithara
import RxSwift

@MainActor
final class PlayerViewModelRx: PlayerViewModelBase {
    private var bag = DisposeBag()
    private var itemBags: [Int64: DisposeBag] = [:]

    override func bindEvents() {
        let revision = generation
        player.eventPublisher.demoObservable().observe(on: MainScheduler.instance).subscribe(onNext: { [weak self] event in
            guard let self, self.generation == revision else { return }
            self.handlePlayerEvent(event)
        }).disposed(by: bag)
    }
    override func subscribeItem(_ item: any AudioPlayerItemProtocol) {
        let revision = generation
        let bag = DisposeBag()
        item.eventPublisher.demoObservable().observe(on: MainScheduler.instance).subscribe(onNext: { [weak self, weak item] event in
            guard let self, let item, self.generation == revision else { return }
            self.handleItemEvent(event, item: item)
        }).disposed(by: bag)
        itemBags[item.uuid] = bag
    }
    override func unsubscribeItem(_ id: Int64) { itemBags[id] = nil }
    override func clearBindings() { bag = DisposeBag(); itemBags.removeAll() }
}
#endif
