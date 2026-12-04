import Kithara
import SwiftUI
import Testing
import UIKit
@testable import KitharaDemo

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("The visible meter reads the stereo fixture and closes its reader when hidden")
    func outputMeterPlayback() async throws {
        let player = KitharaPlayer()
        let url = try TestServerFixture.signal("output_meter_wav_sequence.wav")
        let scene = try #require(
            UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first
        )
        let previous = scene.keyWindow
        let window = UIWindow(windowScene: scene)
        var opened: [OutputMeter] = []
        let showMeter = { (visible: Bool) in
            DemoOutputMeter(
                openMeter: {
                    let meter = try player.openOutputMeter()
                    opened.append(meter)
                    return meter
                },
                isActive: visible
            ) { error in
                Issue.record("Output meter command failed: \(error)")
            }
        }
        let host = UIHostingController(rootView: showMeter(true))
        window.rootViewController = host
        window.makeKeyAndVisible()
        defer {
            window.isHidden = true
            previous?.makeKey()
            player.stop()
        }
        try await waitForMeter { !opened.isEmpty }
        let shown = opened[0]

        try player.insert(KitharaPlayerItem(url: url.absoluteString))
        player.play()
        try await waitForMeter { shown.latest().map { $0.left > 0.4 && $0.right < 0.01 } == true }
        try await waitForMeter { shown.latest().map { $0.left < 0.01 && $0.right > 0.2 } == true }
        player.pause()
        try await waitForMeter { shown.latest() == OutputLevels(left: 0, right: 0) }
        player.play()
        try await waitForMeter { shown.latest().map { $0.left < 0.01 && $0.right > 0.2 } == true }
        try await waitForMeter { shown.latest() == OutputLevels(left: 0, right: 0) }

        host.rootView = showMeter(false)
        try await waitForMeter { shown.latest() == nil }
        #expect(opened.count == 1, "a hidden meter opens no reader")
        host.rootView = showMeter(true)
        try await waitForMeter { opened.count == 2 }
        let reshown = opened[1]
        try await waitForMeter { reshown.latest() != nil }

        window.rootViewController = nil
        try await waitForMeter { reshown.latest() == nil }
    }

    @MainActor
    private func waitForMeter(_ reached: () -> Bool) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(15)
        while !reached() {
            guard clock.now < deadline else {
                throw KitharaError.internal("Timed out waiting for the demo output meter")
            }
            try await clock.sleep(for: .milliseconds(20))
        }
    }
}
