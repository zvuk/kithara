import XCTest

@MainActor
final class PlaylistSwitch: XCTestCase {
    private static let secondTitle = "Underground Techno & Electro"
    private static let launchTimeout: TimeInterval = 10
    private static let uiTimeout: TimeInterval = 5

    func testSwitchingCatalogWithoutEditsAsksNothing() {
        let app = launchPlayer()
        choose("second", title: Self.secondTitle, in: app)
        assertSecondMix(in: app)

        choose("first", title: "First Mix", in: app)
        waitUntilTitle(selector(in: app), equals: "First Mix")
        assertQueue(in: app, contains: "First Track", excludes: "Second Track")
        XCTAssertFalse(app.buttons["Discard edits"].exists)
    }

    func testSwitchingCatalogDiscardsManualEdits() {
        let app = launchPlayer()
        removeSharedTrack(in: app)
        choose("second", title: Self.secondTitle, in: app)
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        discard.tap()
        waitUntilGone(discard)
        assertSecondMix(in: app)
    }

    func testReselectingActiveCatalogKeepsManualEditsWithoutPrompting() {
        let app = launchPlayer()
        removeSharedTrack(in: app)
        choose("first", title: "First Mix", in: app)
        XCTAssertFalse(app.buttons["Discard edits"].exists)
        assertEditedFirstMix(in: app)
    }

    func testCancellingSwitchKeepsManualEdits() {
        let app = launchPlayer()
        removeSharedTrack(in: app)
        choose("second", title: Self.secondTitle, in: app)
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        let cancel = app.descendants(matching: .any).matching(
            NSPredicate(format: "label == %@ OR identifier == %@", "Cancel", "PopoverDismissRegion")
        ).firstMatch
        XCTAssertTrue(cancel.waitForExistence(timeout: Self.uiTimeout))
        cancel.tap()
        waitUntilGone(discard)
        assertEditedFirstMix(in: app)
    }

    private func assertEditedFirstMix(in app: XCUIApplication) {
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

    private func choose(_ id: String, title: String, in app: XCUIApplication) {
        selector(in: app).tap()
        let option = app.buttons.matching(
            NSPredicate(
                format: "identifier == %@ OR (label == %@ AND identifier != %@)",
                "playlistOption_\(id)", title, "playlistSelector"
            )
        ).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: Self.uiTimeout))
        option.tap()
        waitUntilGone(option)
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
        waitUntilTitle(selector(in: app), equals: Self.secondTitle)
        waitUntilTitle(app.staticTexts["currentTrackName"], equals: "Shared Track")
        XCTAssertFalse(app.buttons["Discard edits"].exists)
        XCTAssertTrue(app.buttons["Remove Shared Track"].waitForExistence(timeout: Self.uiTimeout))
        XCTAssertTrue(app.buttons["nextTrackButton"].isEnabled)
        assertQueue(in: app, contains: "Second Track", excludes: "First Track")
    }

    private func assertQueue(in app: XCUIApplication, contains expected: String, excludes previous: String) {
        let row = app.buttons["Remove \(expected)"]
        if !row.exists { app.scrollViews.firstMatch.swipeUp() }
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        XCTAssertFalse(app.buttons["Remove \(previous)"].exists)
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
