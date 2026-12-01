#if os(iOS)
import XCTest

@MainActor
final class PlayerComparison: XCTestCase {
    func testAVPlayerDisablesMixControlsAcrossFourTabs() {
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["currentTrackName"].waitForExistence(timeout: 10))
        let tabs = app.tabBars
        XCTAssertTrue(tabs.buttons["Playlist"].exists)
        XCTAssertTrue(tabs.buttons["Equalizer"].exists)
        XCTAssertTrue(tabs.buttons["Crossfade"].exists)
        tabs.buttons["Settings"].tap()
        let backend = app.segmentedControls["backendPicker"]
        XCTAssertTrue(backend.waitForExistence(timeout: 5))
        backend.buttons["AVPlayer"].tap()
        XCTAssertFalse(app.switches["syncToggle"].isEnabled)
        XCTAssertFalse(app.switches["keyLockToggle"].isEnabled)
        tabs.buttons["Crossfade"].tap()
        let tempo = app.sliders["Mix tempo"]
        XCTAssertTrue(tempo.waitForExistence(timeout: 5))
        XCTAssertFalse(tempo.isEnabled)
        XCTAssertFalse(app.sliders["Crossfade duration"].isEnabled)
        tabs.buttons["Equalizer"].tap()
        XCTAssertTrue(app.sliders.firstMatch.waitForExistence(timeout: 5))
        XCTAssertFalse(app.sliders.firstMatch.isEnabled)
        tabs.buttons["Settings"].tap()
        backend.buttons["Kithara"].tap()
        XCTAssertTrue(app.switches["syncToggle"].isEnabled)
        XCTAssertTrue(app.switches["keyLockToggle"].isEnabled)
    }
}
#endif
