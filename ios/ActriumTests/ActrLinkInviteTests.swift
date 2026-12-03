import Foundation
import XCTest
@testable import Actrium

/// Port of the macOS ActrLinkInvite tests: invite extraction from `args`,
/// and stripping `args` before the address reaches a tab or history.
final class ActrLinkInviteTests: XCTestCase {
    private let baseLink = "actr://realm.develenv.com/actr-test-0-0-5"
    private let invite = "ri_test-invite"

    /// Percent-encoded `args` value, as shipped in invite links.
    private func encodedArgs(_ json: String) -> String {
        json.addingPercentEncoding(withAllowedCharacters: .alphanumerics) ?? ""
    }

    /// Build a link whose `args` is the percent-encoded form shipped in invites.
    private func link(argsJSON: String, extraQuery: String = "") -> String {
        "\(baseLink)?args=\(encodedArgs(argsJSON))\(extraQuery)"
    }

    private func argsLink(invite: String) -> String {
        link(argsJSON: #"{"invite":"\#(invite)"}"#)
    }

    // MARK: - Extraction

    func testInviteIsExtractedFromPercentEncodedArgs() {
        let uri = argsLink(invite: invite)
        XCTAssertEqual(ActrLinkInvite.invite(from: uri), invite)
    }

    func testLinkWithoutArgsHasNoInvite() {
        XCTAssertNil(ActrLinkInvite.invite(from: baseLink))
        XCTAssertNil(ActrLinkInvite.invite(from: "\(baseLink)?tab=notes"))
    }

    func testMalformedArgsHaveNoInvite() {
        XCTAssertNil(ActrLinkInvite.invite(from: "\(baseLink)?args=not-json"))
        XCTAssertNil(ActrLinkInvite.invite(from: link(argsJSON: #"["ri_x"]"#)))
    }

    func testArgsWithoutAUsableInviteHaveNoInvite() {
        XCTAssertNil(ActrLinkInvite.invite(from: link(argsJSON: #"{"other":"ri_x"}"#)))
        XCTAssertNil(ActrLinkInvite.invite(from: link(argsJSON: #"{"invite":5}"#)))
        XCTAssertNil(ActrLinkInvite.invite(from: argsLink(invite: "   ")))
    }

    func testFirstArgsItemWins() {
        let uri = "\(baseLink)?args=\(encodedArgs(#"{"invite":"ri_first"}"#))"
            + "&args=\(encodedArgs(#"{"invite":"ri_second"}"#))"
        XCTAssertEqual(ActrLinkInvite.invite(from: uri), "ri_first")
    }

    // MARK: - Sanitizing

    func testStrippingRemovesArgsAndKeepsOtherParameters() throws {
        let uri = argsLink(invite: invite) + "&tab=notes"
        let stripped = try XCTUnwrap(ActrLinkInvite.strippingInviteArgs(from: uri))
        let components = try XCTUnwrap(URLComponents(string: stripped))
        XCTAssertFalse(components.queryItems?.contains { $0.name == "args" } ?? true)
        XCTAssertEqual(components.queryItems?.first { $0.name == "tab" }?.value, "notes")
        XCTAssertEqual(components.path, "/actr-test-0-0-5")
        XCTAssertNil(ActrLinkInvite.invite(from: stripped))
    }

    func testStrippingDropsTheQueryWhenArgsWasTheOnlyParameter() throws {
        let stripped = try XCTUnwrap(ActrLinkInvite.strippingInviteArgs(from: argsLink(invite: invite)))
        XCTAssertEqual(stripped, baseLink)
        XCTAssertNil(try XCTUnwrap(URLComponents(string: stripped)).queryItems)
    }

    func testStrippingLeavesLinksWithoutArgsUnchanged() {
        XCTAssertEqual(ActrLinkInvite.strippingInviteArgs(from: baseLink), baseLink)
        XCTAssertEqual(
            ActrLinkInvite.strippingInviteArgs(from: "\(baseLink)?tab=notes"),
            "\(baseLink)?tab=notes"
        )
    }

    func testMalformedAuthorityCannotReturnAnInviteBearingAddress() {
        let malformed = "actr://[invalid/echo?args=\(encodedArgs(#"{"invite":"ri_test"}"#))"
        XCTAssertNotEqual(ActrLinkInvite.strippingInviteArgs(from: malformed)?.contains("args="), true)
    }
}

/// RealmLinkRouter decides whether address-bar input enters the Realm flow.
final class RealmLinkRouterTests: XCTestCase {
    func testBareInviteCodeRoutesToInvite() {
        XCTAssertEqual(RealmLinkRouter.route("ri_abc123"), .invite("ri_abc123"))
        XCTAssertEqual(RealmLinkRouter.route("  ri_abc123\n"), .invite("ri_abc123"))
    }

    func testActrAddressRoutesToAddressCaseInsensitively() {
        XCTAssertEqual(
            RealmLinkRouter.route("actr://console-dev.askaway.chat/app-1"),
            .address("actr://console-dev.askaway.chat/app-1")
        )
        XCTAssertEqual(
            RealmLinkRouter.route("ACTR://console-dev.askaway.chat/app-1"),
            .address("ACTR://console-dev.askaway.chat/app-1")
        )
        XCTAssertEqual(
            RealmLinkRouter.route("Actr://console-dev.askaway.chat/app-1?args=%7B%7D"),
            .address("Actr://console-dev.askaway.chat/app-1?args=%7B%7D")
        )
    }

    func testOrdinaryInputDoesNotRoute() {
        XCTAssertNil(RealmLinkRouter.route("https://example.com"))
        XCTAssertNil(RealmLinkRouter.route("example.com"))
        XCTAssertNil(RealmLinkRouter.route("actr-example"))
        XCTAssertNil(RealmLinkRouter.route(""))
        XCTAssertNil(RealmLinkRouter.route("about:tabs"))
        XCTAssertNil(RealmLinkRouter.route("file:///tmp/app.actr"))
    }
}
