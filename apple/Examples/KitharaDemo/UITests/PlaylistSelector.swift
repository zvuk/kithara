#if os(iOS)
import XCTest

@MainActor
final class PlaylistSelector: XCTestCase {
    func testSelectorShowsBundledCatalogTitle() throws {
        continueAfterFailure = false
        let url = try XCTUnwrap(Bundle(for: Self.self).url(forResource: "ExpectedPlaylistTitle", withExtension: "txt"))
        let expected = try String(contentsOf: url, encoding: .utf8)
        XCTAssertFalse(expected.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        let app = XCUIApplication()
        app.launch()
        let elements = app.descendants(matching: .any)
        let selector = elements.matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 10))
        let title = NSPredicate(format: "value == %@", expected)
        let displayed = XCTNSPredicateExpectation(predicate: title, object: selector)
        XCTAssertEqual(XCTWaiter.wait(for: [displayed], timeout: 5), .completed)
        XCTAssertEqual(selector.label, "Playlist")

        let track = app.staticTexts["currentTrackName"]
        XCTAssertTrue(track.waitForExistence(timeout: 5))
        let original = try XCTUnwrap(track.value as? String)
        XCTAssertFalse(original.isEmpty)
        selector.tap()
        let option = app.buttons.matching(
            NSPredicate(format: "label == %@ AND identifier != %@", expected, "playlistSelector")
        ).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 5))
        option.tap()
        let closed = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == NO"), object: option)
        XCTAssertEqual(XCTWaiter.wait(for: [closed], timeout: 5), .completed)
        XCTAssertTrue(title.evaluate(with: selector))
        XCTAssertEqual(track.value as? String, original)
        XCTAssertFalse(app.buttons["Discard edits"].exists)
    }
}
#endif
