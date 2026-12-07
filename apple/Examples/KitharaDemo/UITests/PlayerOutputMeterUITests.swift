#if os(iOS)
import XCTest

@MainActor
final class PlayerOutputMeterUITests: XCTestCase {
    func testVolumeControlShowsBothFixtureChannelsAndClears() throws {
        continueAfterFailure = false
        guard let server = ProcessInfo.processInfo.environment["KITHARA_TEST_SERVER_URL"] else {
            throw XCTSkip("This test needs the hermetic fixture server")
        }
        let fixture = "output_meter_wav_sequence.wav"
        let url = "\(server)/signal/\(fixture)"
        let app = XCUIApplication()
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()

        let input = app.textFields["urlInput"]
        XCTAssertTrue(input.waitForExistence(timeout: 10))
        input.tap()
        input.typeText(url)
        let keyboard = app.keyboards.firstMatch
        XCTAssertTrue(keyboard.exists)
        app.buttons["addTrackButton"].tap()
        XCTAssertTrue(keyboard.waitForNonExistence(timeout: 5))

        let row = app.buttons.matching(NSPredicate(format: "identifier ENDSWITH %@", url)).firstMatch
        for _ in 0..<48 where !row.isHittable { app.swipeUp() }
        XCTAssertTrue(row.isHittable)
        row.tap()

        let left = app.descendants(matching: .any).matching(identifier: "Left output").firstMatch
        let right = app.descendants(matching: .any).matching(identifier: "Right output").firstMatch
        for _ in 0..<3 where !left.isHittable { app.swipeDown() }

        assertMeters(left, "50%", right, "0%", timeout: 15)
        assertMeters(left, "0%", right, "25%", timeout: 8)
        assertMeters(left, "0%", right, "0%", timeout: 8)
    }

    private func assertMeters(
        _ left: XCUIElement,
        _ leftLevel: String,
        _ right: XCUIElement,
        _ rightLevel: String,
        timeout: TimeInterval
    ) {
        let pair = NSPredicate { _, _ in
            left.value as? String == leftLevel && right.value as? String == rightLevel
        }
        let reading = XCTNSPredicateExpectation(predicate: pair, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [reading], timeout: timeout), .completed)
    }
}
#endif
