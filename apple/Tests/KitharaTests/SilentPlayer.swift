@testable import Kithara

extension KitharaPlayer {
    static func silent(config: Config = Config()) -> KitharaPlayer {
        let player = KitharaPlayer(config: config)
        player.isMuted = true
        return player
    }
}
