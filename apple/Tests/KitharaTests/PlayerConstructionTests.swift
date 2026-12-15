import Kithara
import KitharaFFI
import Testing

@Suite("Player construction", .serialized)
struct PlayerConstructionTests {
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
