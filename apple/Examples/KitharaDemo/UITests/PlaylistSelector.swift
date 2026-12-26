#if os(iOS)
import XCTest

@MainActor
final class PlaylistSelector: XCTestCase {
    func testSelectorShowsBundledCatalogTitle() {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        let elements = app.descendants(matching: .any)
        let selector = elements.matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 10))
        let title = NSPredicate(format: "value == %@ OR label == %@", "Mix Demo", "Mix Demo")
        let displayed = XCTNSPredicateExpectation(predicate: title, object: selector)
        XCTAssertEqual(XCTWaiter.wait(for: [displayed], timeout: 5), .completed)

        selector.tap()
        let option = elements.matching(
            NSPredicate(format: "label == %@ AND identifier != %@", "Mix Demo", "playlistSelector")
        ).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 5))
        option.tap()
        let closed = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == NO"), object: option)
        XCTAssertEqual(XCTWaiter.wait(for: [closed], timeout: 5), .completed)
        XCTAssertTrue(title.evaluate(with: selector))
    }
}
#endif
