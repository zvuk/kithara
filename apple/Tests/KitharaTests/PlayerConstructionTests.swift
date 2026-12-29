import Kithara
import KitharaFFI
import Testing

@Suite("Player construction", .serialized)
struct PlayerConstructionTests {
    @Test("Host refusal leaves admitted players usable")
    func openingReportsFullHost() throws {
        try setHostOutput(.null)
        let config = KitharaPlayer.Config()
        let admitted = try (0..<8).map { _ in try KitharaPlayer(opening: config) }
        do {
            _ = try KitharaPlayer(opening: config)
            Issue.record("The Host admitted a ninth deck")
        } catch KitharaError.internal(let reason) {
            #expect(reason.contains("all scope slots are in use"))
        }
        for player in admitted {
            player.playingRate = 1.25
            #expect(player.playingRate == 1.25)
        }
    }

    @Test("Recoverable construction reports rejected settings and accepts the next player")
    func openingReportsInvalidConfiguration() throws {
        try setHostOutput(.null)
        for config in [KitharaPlayer.Config(playingRate: .nan), KitharaPlayer.Config(eqBandCount: -1)] {
            do {
                _ = try KitharaPlayer(opening: config)
                Issue.record("The player accepted an invalid configuration")
            } catch KitharaError.invalidArgument(let reason) {
                #expect(!reason.isEmpty)
            }
        }
        let player = try KitharaPlayer(opening: .init(playingRate: 1.25))
        #expect(player.playingRate == 1.25)
        #expect(player.items().isEmpty)
    }

    @Test("Sequential construction releases native command scopes")
    func sequentialConstructionReleasesNativeCommandScopes() throws {
        try setHostOutput(.null)

        // The native Host admits eight open or closing scopes. The Apple lane
        // runs this suite alone in a fresh process so no other test owns one.
        for cycle in 0..<32 {
            weak var released: KitharaPlayer?
            do {
                let player = KitharaPlayer()
                released = player
                #expect(player.status == .unknown)
                #expect(player.items().isEmpty)
                withExtendedLifetime(player) {}
            }
            try #require(released == nil, "cycle \(cycle) must release its SDK player")
        }
    }
}
