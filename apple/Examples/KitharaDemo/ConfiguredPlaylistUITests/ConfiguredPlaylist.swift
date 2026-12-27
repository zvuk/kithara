import XCTest

@MainActor
final class ConfiguredPlaylist: XCTestCase {
    private struct Catalog: Decodable {
        let title: String
        let firstTrack: String
    }

    private struct Expectations: Decodable {
        let open: Catalog
        let techno: Catalog
        let pop: Catalog
    }

    func testOpenTechnoPopRoundTrip() throws {
        continueAfterFailure = false
        let url = try XCTUnwrap(Bundle(for: Self.self).url(forResource: "ExpectedPlaylists", withExtension: "json"))
        let expected = try JSONDecoder().decode(Expectations.self, from: Data(contentsOf: url))
        let catalogs = [expected.techno, expected.pop, expected.open]
        XCTAssertEqual(Set(catalogs.map(\.title)).count, 3)
        XCTAssertEqual(expected.open.title, "Underground Techno & Electro")

        let app = XCUIApplication()
        app.launch()
        let elements = app.descendants(matching: .any)
        let selector = elements.matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 10))
        let track = app.staticTexts["currentTrackName"]
        assertSelection(expected.open, selector: selector, track: track)
        for catalog in catalogs {
            selector.tap()
            let option = elements.matching(
                NSPredicate(format: "label == %@ AND identifier != %@", catalog.title, "playlistSelector")
            ).firstMatch
            XCTAssertTrue(option.waitForExistence(timeout: 5))
            option.tap()
            assertSelection(catalog, selector: selector, track: track)
            XCTAssertFalse(app.buttons["Discard edits"].exists)
        }
    }

    private func assertSelection(_ catalog: Catalog, selector: XCUIElement, track: XCUIElement) {
        let title = NSPredicate(format: "value == %@ OR label == %@", catalog.title, catalog.title)
        let current = NSPredicate(format: "label == %@", catalog.firstTrack)
        let expectations = [
            XCTNSPredicateExpectation(predicate: title, object: selector),
            XCTNSPredicateExpectation(predicate: current, object: track)
        ]
        XCTAssertEqual(XCTWaiter.wait(for: expectations, timeout: 5), .completed)
    }
}
