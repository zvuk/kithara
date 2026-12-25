import XCTest

@MainActor
final class PlaylistSwitch: XCTestCase {
    private static let launchTimeout: TimeInterval = 10
    private static let uiTimeout: TimeInterval = 5

    func testSwitchingCatalogWithoutEditsAsksNothing() {
        let app = launchPlayer()
        chooseSecondMix(in: app)
        assertSecondMix(in: app)
    }

    func testSwitchingCatalogDiscardsManualEdits() {
        let app = launchPlayer()
        removeSharedTrack(in: app)
        chooseSecondMix(in: app)
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        discard.tap()
        waitUntilGone(discard)
        assertSecondMix(in: app)
    }

    func testCancellingSwitchKeepsManualEdits() {
        let app = launchPlayer()
        removeSharedTrack(in: app)
        chooseSecondMix(in: app)
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        let cancel = app.buttons["Cancel"]
        XCTAssertTrue(cancel.waitForExistence(timeout: Self.uiTimeout))
        cancel.tap()
        waitUntilGone(discard)
        waitUntilTitle(selector(in: app), equals: "First Mix")
        waitUntilTitle(app.staticTexts["currentTrackName"], equals: "First Track")
        XCTAssertTrue(app.buttons["Remove First Track"].exists)
        XCTAssertFalse(app.buttons["Remove Shared Track"].exists)
        XCTAssertFalse(app.buttons["nextTrackButton"].isEnabled)
    }

    private func launchPlayer() -> XCUIApplication {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(selector(in: app).waitForExistence(timeout: Self.launchTimeout))
        waitUntilTitle(selector(in: app), equals: "First Mix")
        waitUntilTitle(app.staticTexts["currentTrackName"], equals: "Shared Track")
        XCTAssertTrue(app.buttons["Remove Shared Track"].waitForExistence(timeout: Self.uiTimeout))
        XCTAssertTrue(app.buttons["nextTrackButton"].isEnabled)
        return app
    }

    private func selector(in app: XCUIApplication) -> XCUIElement {
        app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
    }

    private func chooseSecondMix(in app: XCUIApplication) {
        selector(in: app).tap()
        let option = app.descendants(matching: .any).matching(
            NSPredicate(format: "identifier == %@ OR label == %@", "playlistOption_second", "Second Mix")
        ).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: Self.uiTimeout))
        option.tap()
    }

    private func removeSharedTrack(in app: XCUIApplication) {
        let remove = app.buttons["Remove Shared Track"]
        remove.tap()
        waitUntilGone(remove)
        waitUntilTitle(app.staticTexts["currentTrackName"], equals: "First Track")
        XCTAssertTrue(app.buttons["Remove First Track"].waitForExistence(timeout: Self.uiTimeout))
        XCTAssertFalse(app.buttons["nextTrackButton"].isEnabled)
    }

    private func assertSecondMix(in app: XCUIApplication) {
        waitUntilTitle(selector(in: app), equals: "Second Mix")
        waitUntilTitle(app.staticTexts["currentTrackName"], equals: "Shared Track")
        XCTAssertFalse(app.buttons["Discard edits"].exists)
        XCTAssertTrue(app.buttons["Remove Shared Track"].waitForExistence(timeout: Self.uiTimeout))
        XCTAssertTrue(app.buttons["nextTrackButton"].isEnabled)
        let second = app.buttons["Remove Second Track"]
        if !second.exists { app.scrollViews.firstMatch.swipeUp() }
        XCTAssertTrue(second.waitForExistence(timeout: Self.uiTimeout))
        XCTAssertFalse(app.buttons["Remove First Track"].exists)
    }

    private func waitUntilGone(_ element: XCUIElement) {
        let gone = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == NO"), object: element)
        XCTAssertEqual(XCTWaiter.wait(for: [gone], timeout: Self.uiTimeout), .completed)
    }

    private func waitUntilTitle(_ element: XCUIElement, equals expected: String) {
        let match = NSPredicate(format: "value == %@ OR label == %@", expected, expected)
        let expectation = XCTNSPredicateExpectation(predicate: match, object: element)
        XCTAssertEqual(XCTWaiter.wait(for: [expectation], timeout: Self.uiTimeout), .completed)
    }
}
