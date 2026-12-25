import XCTest

@MainActor
final class PlaylistSwitch: XCTestCase {
    private static let manualURL = "http://127.0.0.1:9/manual.mp3"
    private static let launchTimeout: TimeInterval = 10
    private static let uiTimeout: TimeInterval = 5
    private static let absentTimeout: TimeInterval = 2
    private static let scrollTimeout: TimeInterval = 30

    func testSwitchingCatalogWithoutEditsAsksNothing() {
        let app = launchPlayer()
        let selector = selector(in: app)
        chooseSecondMix(in: app, selector: selector)
        XCTAssertFalse(app.buttons["Discard edits"].waitForExistence(timeout: Self.absentTimeout))
        waitUntilTitle(selector, equals: "Second Mix", timeout: Self.uiTimeout)
    }

    func testSwitchingCatalogDiscardsManualEdits() {
        let app = launchPlayer()
        let selector = selector(in: app)
        addManualTrack(in: app)
        let row = revealManualRow(in: app)
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        chooseSecondMix(in: app, selector: selector)
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        discard.tap()
        waitUntilGone(row, timeout: Self.uiTimeout)
        waitUntilTitle(selector, equals: "Second Mix", timeout: Self.uiTimeout)
    }

    func testCancellingSwitchKeepsManualEdits() {
        let app = launchPlayer()
        let selector = selector(in: app)
        addManualTrack(in: app)
        let row = revealManualRow(in: app)
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        chooseSecondMix(in: app, selector: selector)
        let cancel = app.buttons["Cancel"]
        XCTAssertTrue(cancel.waitForExistence(timeout: Self.uiTimeout))
        cancel.tap()
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        waitUntilTitle(selector, equals: "First Mix", timeout: Self.uiTimeout)
        XCTAssertFalse(app.buttons["Discard edits"].exists)
    }

    private func launchPlayer() -> XCUIApplication {
        let app = XCUIApplication()
        continueAfterFailure = false
        app.launch()
        XCTAssertTrue(app.staticTexts["currentTrackName"].waitForExistence(timeout: Self.launchTimeout))
        XCTAssertTrue(selector(in: app).waitForExistence(timeout: Self.launchTimeout))
        return app
    }

    private func selector(in app: XCUIApplication) -> XCUIElement {
        app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
    }

    private func chooseSecondMix(in app: XCUIApplication, selector: XCUIElement) {
        waitUntilTitle(selector, equals: "First Mix", timeout: Self.uiTimeout)
        selector.tap()
        let option = app.descendants(matching: .any).matching(
            NSPredicate(format: "identifier == %@ OR label == %@", "playlistOption_second", "Second Mix")
        ).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: Self.uiTimeout))
        option.tap()
    }

    private func addManualTrack(in app: XCUIApplication) {
        let input = app.textFields["urlInput"]
        XCTAssertTrue(input.waitForExistence(timeout: Self.uiTimeout))
        input.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: Self.uiTimeout))
        input.typeText(Self.manualURL)
        let addButton = app.buttons["addTrackButton"]
        XCTAssertTrue(addButton.waitForExistence(timeout: Self.uiTimeout))
        waitUntilEnabled(addButton, timeout: Self.uiTimeout)
        addButton.tap()
        waitUntilGone(app.keyboards.firstMatch, timeout: Self.uiTimeout)
    }

    private func manualRow(in app: XCUIApplication) -> XCUIElement {
        app.buttons.matching(NSPredicate(format: "identifier CONTAINS %@", Self.manualURL)).firstMatch
    }

    private func revealManualRow(in app: XCUIApplication) -> XCUIElement {
        let row = manualRow(in: app)
        let deadline = Date().addingTimeInterval(Self.scrollTimeout)
        while !row.exists, Date() < deadline { app.swipeUp() }
        return row
    }

    private func waitUntilEnabled(_ element: XCUIElement, timeout: TimeInterval) {
        let enabled = XCTNSPredicateExpectation(predicate: NSPredicate(format: "isEnabled == YES"), object: element)
        XCTAssertEqual(XCTWaiter.wait(for: [enabled], timeout: timeout), .completed)
    }

    private func waitUntilGone(_ element: XCUIElement, timeout: TimeInterval) {
        let gone = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == NO"), object: element)
        XCTAssertEqual(XCTWaiter.wait(for: [gone], timeout: timeout), .completed)
    }

    private func waitUntilTitle(_ selector: XCUIElement, equals expected: String, timeout: TimeInterval) {
        let matched = NSPredicate(format: "value == %@ OR label == %@", expected, expected)
        let expectation = XCTNSPredicateExpectation(predicate: matched, object: selector)
        XCTAssertEqual(XCTWaiter.wait(for: [expectation], timeout: timeout), .completed)
    }
}
