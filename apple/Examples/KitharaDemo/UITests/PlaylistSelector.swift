#if os(iOS)
import XCTest

@MainActor
final class PlaylistSelector: XCTestCase {
    func testSelectorShowsBundledCatalogTitle() {
        let app = XCUIApplication()
        app.launch()
        let selector = app.descendants(matching: .any).matching(identifier: "playlistSelector").firstMatch
        XCTAssertTrue(selector.waitForExistence(timeout: 10))
        XCTAssertTrue(selector.value as? String == "Mix Demo" || selector.label == "Mix Demo")
    }
}
#endif
