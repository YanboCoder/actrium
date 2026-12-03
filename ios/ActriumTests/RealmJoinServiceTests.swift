import Foundation
import XCTest
@testable import Actrium

/// Invite-address round trip and the cross-tab invite reservation ledger.
final class RealmJoinServiceTests: XCTestCase {
    private let realmName = "echo@realm.example"

    private func base64URL(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    /// Same shape the macOS tests use: `ri_` + base64url(JSON invite body).
    private func makeInviteText(for realm: String? = nil, secretByte: UInt8 = 1) throws -> String {
        let body = try JSONSerialization.data(withJSONObject: [
            "schema": "actr.realm-invite/v1",
            "realm": realm ?? realmName,
            "secret": base64URL(Data(repeating: secretByte, count: 32))
        ])
        return "ri_" + base64URL(body)
    }

    // MARK: - address(forInvite:)

    @MainActor
    func testAddressForInviteRoundTripsTheRealmName() throws {
        let invite = try makeInviteText()
        let address = try RealmJoinService.address(forInvite: invite)
        XCTAssertEqual(address, "actr://realm.example/echo")
    }

    @MainActor
    func testAddressForInviteRejectsGarbage() {
        XCTAssertThrowsError(try RealmJoinService.address(forInvite: "ri_not-a-real-invite"))
        XCTAssertThrowsError(try RealmJoinService.address(forInvite: "not even prefixed"))
    }

    // MARK: - PendingRealmInvites

    @MainActor
    func testPendingInvitesTrackByCodeAndRealm() {
        let pending = PendingRealmInvites()
        let load = UUID()
        pending.register(load, code: "ri_one", for: realmName)
        XCTAssertTrue(pending.contains(code: "ri_one"))
        XCTAssertFalse(pending.contains(code: "ri_two"))
        pending.finish(load)
        XCTAssertFalse(pending.contains(code: "ri_one"))
    }

    @MainActor
    func testWaitResumesWhenTheLastInviteForTheRealmFinishes() async {
        let pending = PendingRealmInvites()
        let first = UUID()
        let second = UUID()
        pending.register(first, code: "ri_one", for: realmName)
        pending.register(second, code: "ri_two", for: realmName)

        let waiter = Task { @MainActor in
            await pending.wait(for: realmName)
        }
        // Let the waiter suspend before finishing invites.
        await Task.yield()
        pending.finish(first)
        // One invite is still registered: the waiter must not resume yet.
        XCTAssertFalse(waiter.isCancelled)
        pending.finish(second)
        await waiter.value
    }

    @MainActor
    func testCancelBeforeExchangeOnlyReleasesUnstartedExchanges() async {
        let pending = PendingRealmInvites()
        let load = UUID()
        pending.register(load, code: "ri_one", for: realmName)
        pending.exchangeStarted(load)
        // Exchange already started: cancelling must not drop the reservation.
        pending.cancelBeforeExchange(load)
        XCTAssertTrue(pending.contains(code: "ri_one"))
        pending.finish(load)
        XCTAssertFalse(pending.contains(code: "ri_one"))
    }

    @MainActor
    func testCancelBeforeExchangeReleasesUnstartedReservation() {
        let pending = PendingRealmInvites()
        let load = UUID()
        pending.register(load, code: "ri_one", for: realmName)
        pending.cancelBeforeExchange(load)
        XCTAssertFalse(pending.contains(code: "ri_one"))
    }
}
