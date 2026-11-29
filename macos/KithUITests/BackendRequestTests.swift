// kith.addBackend's sheet in an app's window, driven for
// e2e/test_macos.py: the app (KITH_BUNDLE_ID) shows /add-backend, whose
// button asks to add a backend. The first ask is refused, the second
// allowed, with a name; the page reports what it got.

import XCTest

final class BackendRequestTests: XCTestCase {
    func testBackendRequest() throws {
        let id = try XCTUnwrap(ProcessInfo.processInfo.environment["KITH_BUNDLE_ID"], "no KITH_BUNDLE_ID")
        let app = XCUIApplication(bundleIdentifier: id)
        app.activate()
        let ask = app.webViews.buttons["Ask"]
        XCTAssert(ask.waitForExistence(timeout: 60), "no Ask button")

        ask.click()
        let deny = app.buttons["backend_request_deny"]
        XCTAssert(deny.waitForExistence(timeout: 20), "no sheet")
        deny.click()
        XCTAssert(app.webViews.staticTexts["answered 1"].waitForExistence(timeout: 20), "first not answered")

        ask.click()
        let allow = app.buttons["backend_request_allow"]
        XCTAssert(allow.waitForExistence(timeout: 20), "no sheet the second time")
        let name = app.textFields["backend_request_name"]
        name.click()
        name.typeText("Extra")
        // Not at once: armed after a moment.
        XCTAssert(allow.wait(for: \.isEnabled, toEqual: true, timeout: 5), "Allow stays disabled")
        allow.click()
        XCTAssert(app.webViews.staticTexts["answered 2"].waitForExistence(timeout: 90), "second not answered")
    }
}
