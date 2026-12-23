#if os(iOS)
import XCTest

private struct OpenMenu {
    let options: [XCUIElement]
    let baseline: Set<String>
}

private func elementKey(_ element: XCUIElement) -> String {
    "\(element.elementType.rawValue)|\(element.identifier)|\(element.label)"
}

private func elementKeys(in app: XCUIApplication) -> Set<String> {
    Set(app.descendants(matching: .any).allElementsBoundByIndex.map(elementKey))
}

private func isMenuElement(_ element: XCUIElement, baseline: Set<String>) -> Bool {
    guard element.identifier.isEmpty, !element.label.isEmpty, element.label != "Cancel" else { return false }
    switch element.elementType {
    case .button, .cell, .menuItem: return !baseline.contains(elementKey(element))
    default: return false
    }
}

// Options carry playlistOption_<id> when the menu publishes identifiers. Otherwise they are the elements that only exist while the menu is open.
private func menuOptions(in app: XCUIApplication, baseline: Set<String>) -> [XCUIElement] {
    let identified = app.descendants(matching: .any).matching(NSPredicate(format: "identifier BEGINSWITH %@", "playlistOption_")).allElementsBoundByIndex
    var seen = Set<String>()
    if !identified.isEmpty { return identified.filter { seen.insert($0.identifier).inserted } }
    return app.descendants(matching: .any).allElementsBoundByIndex
        .filter { isMenuElement($0, baseline: baseline) }
        .filter { seen.insert($0.label).inserted }
}

@MainActor
final class PlaylistSelector: XCTestCase {
    private static let manualURL = "http://127.0.0.1:9/manual.mp3"
    private static let launchTimeout: TimeInterval = 10
    private static let uiTimeout: TimeInterval = 5
    private static let absentTimeout: TimeInterval = 2
    private static let scrollTimeout: TimeInterval = 30

    func testSelectorShowsBundledCatalogTitle() {
        let app = launchPlayer()
        let selector = selector(in: app)
        let title = displayedTitle(of: selector)
        XCTAssertFalse(title.isEmpty)
        let menu = openMenu(in: app, selector: selector)
        XCTAssertGreaterThanOrEqual(menu.options.count, 1)
        for option in menu.options {
            XCTAssertFalse(option.label.isEmpty)
        }
        XCTAssertTrue(menu.options.contains { $0.label == title })
        closeMenu(menu, in: app, selector: selector)
    }

    func testSwitchingCatalogWithoutEditsAsksNothing() throws {
        let app = launchPlayer()
        let selector = selector(in: app)
        try requireMultipleCatalogs(in: app, selector: selector)
        let titleBefore = displayedTitle(of: selector)
        let menu = openMenu(in: app, selector: selector)
        let other = optionDiffering(from: titleBefore, in: menu, selector: selector)
        let otherLabel = other.label
        other.tap()
        XCTAssertFalse(app.buttons["Discard edits"].waitForExistence(timeout: Self.absentTimeout))
        waitUntilTitle(selector, equals: otherLabel, timeout: Self.uiTimeout)
    }

    func testSwitchingCatalogDiscardsManualEdits() throws {
        let app = launchPlayer()
        let selector = selector(in: app)
        try requireMultipleCatalogs(in: app, selector: selector)
        addManualTrack(in: app)
        let row = revealManualRow(in: app)
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        let titleBefore = displayedTitle(of: selector)
        XCTAssertFalse(titleBefore.isEmpty)
        let menu = openMenu(in: app, selector: selector)
        let other = optionDiffering(from: titleBefore, in: menu, selector: selector)
        let otherLabel = other.label
        other.tap()
        let discard = app.buttons["Discard edits"]
        XCTAssertTrue(discard.waitForExistence(timeout: Self.uiTimeout))
        discard.tap()
        waitUntilGone(row, timeout: Self.uiTimeout)
        waitUntilTitle(selector, equals: otherLabel, timeout: Self.uiTimeout)
    }

    func testCancellingSwitchKeepsManualEdits() throws {
        let app = launchPlayer()
        let selector = selector(in: app)
        try requireMultipleCatalogs(in: app, selector: selector)
        addManualTrack(in: app)
        let row = revealManualRow(in: app)
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        let titleBefore = displayedTitle(of: selector)
        XCTAssertFalse(titleBefore.isEmpty)
        let menu = openMenu(in: app, selector: selector)
        let other = optionDiffering(from: titleBefore, in: menu, selector: selector)
        other.tap()
        let cancel = app.buttons["Cancel"]
        XCTAssertTrue(cancel.waitForExistence(timeout: Self.uiTimeout))
        cancel.tap()
        XCTAssertTrue(row.waitForExistence(timeout: Self.uiTimeout))
        waitUntilTitle(selector, equals: titleBefore, timeout: Self.uiTimeout)
        XCTAssertEqual(displayedTitle(of: selector), titleBefore)
    }

    private func launchPlayer() -> XCUIApplication {
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["currentTrackName"].waitForExistence(timeout: Self.launchTimeout))
        XCTAssertTrue(selector(in: app).waitForExistence(timeout: Self.launchTimeout))
        return app
    }

    private func selector(in app: XCUIApplication) -> XCUIElement {
        app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
    }

    private func displayedTitle(of element: XCUIElement) -> String {
        if let value = element.value as? String, !value.isEmpty { return value }
        return element.label
    }

    private func openMenu(in app: XCUIApplication, selector: XCUIElement) -> OpenMenu {
        let baseline = elementKeys(in: app)
        selector.tap()
        let opened = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in !menuOptions(in: app, baseline: baseline).isEmpty }, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [opened], timeout: Self.uiTimeout), .completed)
        return OpenMenu(options: menuOptions(in: app, baseline: baseline), baseline: baseline)
    }

    private func closeMenu(_ menu: OpenMenu, in app: XCUIApplication, selector: XCUIElement) {
        let title = displayedTitle(of: selector)
        if let current = menu.options.first(where: { $0.label == title }) {
            current.tap()
        } else {
            selector.tap()
        }
        let closed = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in menuOptions(in: app, baseline: menu.baseline).isEmpty }, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [closed], timeout: Self.uiTimeout), .completed)
    }

    private func requireMultipleCatalogs(in app: XCUIApplication, selector: XCUIElement) throws {
        let menu = openMenu(in: app, selector: selector)
        guard menu.options.count >= 2 else {
            throw XCTSkip("Needs a build configured with KITHARA_DEMO_PLAYLIST_URLS (two or more catalogs)")
        }
        closeMenu(menu, in: app, selector: selector)
    }

    private func optionDiffering(from title: String, in menu: OpenMenu, selector: XCUIElement) -> XCUIElement {
        if let current = menu.options.first(where: { $0.label == title }), !current.identifier.isEmpty,
            let other = menu.options.first(where: { $0.identifier != current.identifier }) {
            return other
        }
        if let option = menu.options.first(where: { $0.label != title }) { return option }
        XCTFail("No catalog option differs from the displayed title")
        return selector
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
        let matched = NSPredicate { _, _ in
            let value = selector.value as? String ?? ""
            let title = value.isEmpty ? selector.label : value
            return title == expected
        }
        let expectation = XCTNSPredicateExpectation(predicate: matched, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [expectation], timeout: timeout), .completed)
    }
}
#endif
