import XCTest

@MainActor
final class PlayerScreenshots: XCTestCase {
    func testCapturePlaylistTab() {
        let app = launchPlayer()
        let selector = app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
        #if os(iOS)
        XCTAssertTrue(app.tabBars.buttons["Playlist"].isSelected)
        #endif
        capture("ios-playlist", showing: selector)
    }

    func testCaptureEqTab() {
        let app = openTab("Equalizer")
        let band = app.sliders.matching(NSPredicate(format: "label BEGINSWITH %@", "Equalizer ")).firstMatch
        capture("ios-eq", showing: band)
    }

    func testCaptureSettingsTab() {
        let app = openTab("Settings")
        let picker = app.descendants(matching: .any).matching(identifier: "backendPicker").firstMatch
        capture("ios-settings", showing: picker)
    }

    func testCaptureCrossfadeTab() {
        let app = openTab("Crossfade")
        capture("ios-crossfade", showing: app.staticTexts["transitionParticipants"])
    }

    private func launchPlayer() -> XCUIApplication {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["currentTrackName"].waitForExistence(timeout: 10))
        return app
    }

    private func openTab(_ name: String) -> XCUIApplication {
        let app = launchPlayer()
        #if os(iOS)
        let tab = app.tabBars.buttons[name]
        #else
        let tab = app.buttons[name]
        #endif
        XCTAssertTrue(tab.waitForExistence(timeout: 5))
        tab.tap()
        #if os(iOS)
        let selected = XCTNSPredicateExpectation(predicate: NSPredicate(format: "selected == YES"), object: tab)
        XCTAssertEqual(XCTWaiter.wait(for: [selected], timeout: 5), .completed)
        #endif
        return app
    }

    private func capture(_ name: String, showing content: XCUIElement) {
        XCTAssertTrue(content.waitForExistence(timeout: 5))
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
