import Foundation
import Kithara

final class PlaylistMedia {
    let audio: URL
    let grid = BeatGridSource.json(value: #"{"v":1,"rev":1,"state":"final","model":"playlist","dur":2.0,"bpm":120.0,"meter":[0,0],"beats":[[0,0.0,0.5,4]]}"#)

    init() {
        do {
            audio = try makeSilentWav()
        } catch {
            preconditionFailure("Cannot create playlist audio: \(error)")
        }
    }

    deinit {
        try? FileManager.default.removeItem(at: audio)
    }
}
