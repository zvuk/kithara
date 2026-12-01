import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Bundled, API and inline grids follow the same SDK queue through handover")
    func preparedGridVariantsFollowTheActiveOccurrence() async throws {
        let bundle = Bundle(for: PreparedGridBundle.self)
        let file = try #require(bundle.url(forResource: "SDKBeatGrid", withExtension: "json"))
        let data = try Data(contentsOf: file)
        let inline = try #require(String(data: data, encoding: .utf8))
        let api = try await TestServerFixture.registerBehavior(.init(content: .bytes(data, contentType: nil), delivery: .normal))
        let sources: [BeatGridSource] = [
            .file(path: file.path, format: .beatGridJson),
            .url(url: api.childURL("grid.json").absoluteString, format: .beatGridJson, headers: ["X-Grid-Test": "prepared"]),
            .json(value: inline),
        ]
        let player = KitharaPlayer(config: .init(store: AssetStore(), crossfadeSettings: try CrossfadeSettings(duration: 0)))
        defer { player.stop() }
        try player.setSync(true)
        try player.setKeyLock(true)
        let source = try TestServerFixture.signal("signal_wav_silence_1s.wav").absoluteString
        let items = sources.enumerated().map { index, grid in
            KitharaPlayerItem(url: source, audioId: 42, uuid: Int64(index + 601), beatGrid: grid)
        }
        let capture = PreparedGridCapture()
        let observation = player.eventPublisher.receive(on: DispatchQueue.main).sink { event in
            if case .synchronizationChanged(let snapshot) = event {
                for track in snapshot.tracks where track.status == .on || track.status == .correcting {
                    capture.synchronized.insert(track.uuid)
                }
            }
        }
        defer { observation.cancel() }
        for item in items { try player.append(item) }
        player.play()
        let deadline = ContinuousClock.now.advanced(by: .seconds(20))
        while ContinuousClock.now < deadline, capture.synchronized.count < 3 || player.currentAudioItem?.uuid != 603 {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(capture.synchronized == Set([601, 602, 603]))
        #expect(player.currentAudioItem?.uuid == 603)
        #expect(player.synchronization.requested)
        #expect(player.keyLock)
        #expect(player.synchronization.keyLock == true)
        #expect(try player.sessionTempo() == 120)
    }
}

private final class PreparedGridBundle: NSObject {}

@MainActor
private final class PreparedGridCapture {
    var synchronized = Set<Int64>()
}
