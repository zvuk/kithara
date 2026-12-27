import XCTest

@MainActor
final class PlayerScreenshots: XCTestCase {
    func testCapturePlaylistTab() {
        let app = launchPlayer()
        let selector = app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 5))
        attachScreenshot(named: "ios-playlist")
    }

    func testCaptureEqTab() {
        openTab("Equalizer")
        attachScreenshot(named: "ios-eq")
    }

    func testCaptureSettingsTab() {
        openTab("Settings")
        attachScreenshot(named: "ios-settings")
    }

    func testCaptureCrossfadeTab() {
        openTab("Crossfade")
        attachScreenshot(named: "ios-crossfade")
    }

    private func launchPlayer() -> XCUIApplication {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["Kithara"].waitForExistence(timeout: 5))
        return app
    }

    private func openTab(_ name: String) {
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
    }

    private func attachScreenshot(named name: String) {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
