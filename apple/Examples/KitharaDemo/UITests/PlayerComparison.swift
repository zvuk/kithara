#if os(iOS)
import XCTest

@MainActor
final class PlayerComparison: XCTestCase {
    func testCrossfadeSwitchDisablesAndRestoresTransitionControls() {
        let app = XCUIApplication()
        app.launch()
        app.tabBars.buttons["Settings"].tap()
        let toggle = app.switches["crossfadeToggle"]
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        XCTAssertTrue(toggle.isEnabled)
        toggle.tap()
        app.tabBars.buttons["Crossfade"].tap()
        let duration = app.sliders["Crossfade duration"]
        XCTAssertTrue(duration.waitForExistence(timeout: 5))
        XCTAssertFalse(duration.isEnabled)
        XCTAssertTrue(app.sliders["Mix tempo"].isEnabled)
        XCTAssertFalse(app.sliders["Crossfade curve depth"].isEnabled)
        XCTAssertFalse(app.sliders["Crossfade pivot"].isEnabled)
        app.tabBars.buttons["Settings"].tap()
        toggle.tap()
        app.tabBars.buttons["Crossfade"].tap()
        XCTAssertTrue(duration.isEnabled)
        XCTAssertTrue(app.sliders["Mix tempo"].isEnabled)
        if !duration.isHittable { app.scrollViews.firstMatch.swipeUp() }
        XCTAssertTrue(duration.isHittable)
        duration.adjust(toNormalizedSliderPosition: 0)
        let envelope = app.descendants(matching: .any).matching(identifier: "crossfadeEnvelope").firstMatch
        let cut = XCTNSPredicateExpectation(predicate: NSPredicate(format: "value == %@", "Instant cut"), object: envelope)
        XCTAssertEqual(XCTWaiter.wait(for: [cut], timeout: 5), .completed)
        XCTAssertTrue(app.staticTexts["Outgoing"].exists)
        XCTAssertTrue(app.staticTexts["Incoming"].exists)
    }

    func testAVPlayerDisablesMixControlsAcrossFourTabs() {
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["currentTrackName"].waitForExistence(timeout: 10))
        let tabs = app.tabBars
        XCTAssertTrue(tabs.buttons["Playlist"].exists)
        XCTAssertTrue(tabs.buttons["Equalizer"].exists)
        XCTAssertTrue(tabs.buttons["Crossfade"].exists)
        let selector = app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 5))
        tabs.buttons["Settings"].tap()
        let backend = app.segmentedControls["backendPicker"]
        XCTAssertTrue(backend.waitForExistence(timeout: 5))
        backend.buttons["AVPlayer"].tap()
        XCTAssertFalse(app.switches["crossfadeToggle"].isEnabled)
        XCTAssertFalse(app.switches["syncToggle"].isEnabled)
        XCTAssertFalse(app.switches["keyLockToggle"].isEnabled)
        tabs.buttons["Crossfade"].tap()
        let tempo = app.sliders["Mix tempo"]
        XCTAssertTrue(tempo.waitForExistence(timeout: 5))
        XCTAssertFalse(tempo.isEnabled)
        XCTAssertFalse(app.sliders["Crossfade duration"].isEnabled)
        tabs.buttons["Equalizer"].tap()
        let equalizer = app.sliders.matching(
            NSPredicate(format: "label BEGINSWITH %@", "Equalizer ")
        ).firstMatch
        XCTAssertTrue(equalizer.waitForExistence(timeout: 5))
        XCTAssertFalse(equalizer.isEnabled)
        tabs.buttons["Settings"].tap()
        backend.buttons["Kithara"].tap()
        XCTAssertTrue(app.switches["syncToggle"].isEnabled)
        XCTAssertTrue(app.switches["keyLockToggle"].isEnabled)
        tabs.buttons["Playlist"].tap()
        XCTAssertTrue(selector.waitForExistence(timeout: 5))
        XCTAssertTrue(selector.isHittable)
    }
}
#endif
