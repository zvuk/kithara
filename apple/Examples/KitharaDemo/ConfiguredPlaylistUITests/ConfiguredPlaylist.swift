import XCTest

@MainActor
final class ConfiguredPlaylist: XCTestCase {
    private struct Catalog: Decodable {
        let title: String
        let firstTrack: String
        let firstTrackId: String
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
        XCTAssertEqual(expected.open.title, "Underground Techno & Electro")
        XCTAssertEqual(Set(catalogs.map(\.title)).count, catalogs.count)
        XCTAssertEqual(Set(catalogs.map(\.firstTrackId)).count, catalogs.count)
        for catalog in catalogs {
            XCTAssertFalse(catalog.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            XCTAssertFalse(catalog.firstTrack.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            let id = try XCTUnwrap(Int(catalog.firstTrackId))
            XCTAssertGreaterThan(id, 0)
            XCTAssertEqual(String(id), catalog.firstTrackId)
        }

        let app = XCUIApplication()
        app.launch()
        let selector = app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 10))
        try assertSelection(expected.open, selector: selector, in: app)
        for catalog in catalogs {
            selector.tap()
            let option = app.descendants(matching: .any).matching(
                NSPredicate(format: "label == %@ AND identifier != %@", catalog.title, "playlistSelector")
            ).firstMatch
            XCTAssertTrue(option.waitForExistence(timeout: 5))
            option.tap()
            let closed = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == NO"), object: option)
            XCTAssertEqual(XCTWaiter.wait(for: [closed], timeout: 5), .completed)
            try assertSelection(catalog, selector: selector, in: app)
        }
    }

    private func assertSelection(_ catalog: Catalog, selector: XCUIElement, in app: XCUIApplication) throws {
        let title = NSPredicate(format: "value == %@ OR label == %@", catalog.title, catalog.title)
        let track = app.staticTexts["currentTrackName"]
        let current = NSPredicate(format: "label == %@", catalog.firstTrack)
        let expectations = [
            XCTNSPredicateExpectation(predicate: title, object: selector),
            XCTNSPredicateExpectation(predicate: current, object: track)
        ]
        XCTAssertEqual(XCTWaiter.wait(for: expectations, timeout: 5), .completed)
        XCTAssertTrue(selector.isHittable)
        XCTAssertFalse(app.buttons["Discard edits"].exists)
        XCTAssertFalse(app.staticTexts["errorMessage"].exists)

        let source = try XCTUnwrap(track.value as? String)
        let url = try XCTUnwrap(URL(string: source))
        XCTAssertEqual(url.deletingPathExtension().lastPathComponent, catalog.firstTrackId)
        let row = app.buttons["trackRow_0_\(source)"]
        XCTAssertTrue(row.waitForExistence(timeout: 5))
        XCTAssertEqual(row.label, catalog.firstTrack)
        XCTAssertEqual(row.value as? String, "Current track")
        let play = app.buttons["playPauseButton"]
        XCTAssertTrue(play.isEnabled)
        XCTAssertEqual(play.label, "Play")
    }
}
