// Run against a disposable local Loran with Admin, Issuer and Signer enabled.
// LORAN_ADMIN_URL, LORAN_ADMIN_PASSWORD_FILE are required. PLAYWRIGHT_MODULE
// can point to an existing Playwright installation. Only test-owned apps change.
import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, randomBytes, randomUUID, sign } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import dgram from "node:dgram";

const base = new URL(process.env.LORAN_ADMIN_URL);
assert(["127.0.0.1", "localhost", "[::1]"].includes(base.hostname), "Use a disposable loopback node");
const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE || "playwright");
const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM_EXECUTABLE });
const page = await browser.newPage({
  ignoreHTTPSErrors: process.env.LORAN_ADMIN_LOCAL_TLS === "1",
  locale: "en-US",
  viewport: { width: 1280, height: 900 },
});
page.setDefaultTimeout(10000);
const passed = [];
const pageErrors = [];
page.on("pageerror", (error) => pageErrors.push(error.name));
let bearer;
const url = (path) => new URL(path, base).href;
const endpoint = (id, action = "") => "/admin/api/apps/" + encodeURIComponent(id) + action;
const button = (name, root = page) => root.getByRole("button", { name, exact: true });
async function step(name, task) {
  await task();
  passed.push(name);
  console.log("PASS " + name);
}
async function http(path, body, admin = false, expected = 200, method = body ? "POST" : "GET") {
  const result = await fetch(url(path), {
    method,
    headers: {
      ...(body && { "content-type": "application/json" }),
      ...(admin && { authorization: "Bearer " + bearer }),
    },
    ...(body && { body: JSON.stringify(body) }),
  });
  const json = await result.json().catch(() => ({}));
  const expectedStatus = typeof expected === "object" ? expected.status : expected;
  if (expectedStatus === "reject")
    assert(result.status >= 400 && result.status < 500, path + " returned " + result.status);
  else
    assert.equal(
      result.status,
      expectedStatus,
      path +
        " returned " +
        result.status +
        ": " +
        String(json.error || json.message || "").replace(/ri_[\w-]+/g, "[invite]"),
    );
  if (typeof expected === "object") {
    assert.equal(json.error, expected.error, path + " membership error");
    if (expected.error === "join_rate_limited") {
      const seconds = Number(result.headers.get("retry-after"));
      assert(Number.isInteger(seconds) && seconds >= 1 && seconds <= 60, "Retry-After is in seconds");
      assert.equal(json.retry_after_secs, seconds);
    }
  }
  return json;
}
const now = () => new Date().toISOString();
const future = (seconds) => new Date(Date.now() + seconds * 1000).toISOString();
const fixture = (ref) => ({
  href: "https://packages.example.org/" + ref + ".actr",
  sha256: createHash("sha256").update(ref).digest("hex"),
  type: "publisher.example/" + ref + "@1.0.0",
});
const selection = {
  primary_package: "core",
  front_package: "ui",
  packages: {
    core: fixture("core"),
    ui: { ...fixture("ui"), dependencies: { backend: "core" } },
    extra: fixture("extra"),
  },
};
const device = () => {
  const pair = generateKeyPairSync("ed25519");
  const pub = pair.publicKey.export({ format: "der", type: "spki" }).subarray(-32);
  return {
    privateKey: pair.privateKey,
    pub: pub.toString("base64"),
    id: createHash("sha256").update(pub).digest("hex").slice(0, 16),
  };
};
let realm,
  provider,
  appName,
  ownerInvite,
  ownerId,
  viewerId,
  editorId,
  viewerInvite,
  editorInvite,
  ownerDeviceInvite;
const owner = device(),
  viewer = device(),
  editor = device(),
  secondOwner = device();
async function membership(client, op, fields = {}, expected = 200, id = realm) {
  const envelope = {
    op,
    app: id,
    provider_id: provider,
    nonce: randomUUID(),
    issued_at: now(),
    expires_at: future(90),
    ...fields,
  };
  const canonical = Object.fromEntries(
    Object.keys(envelope)
      .sort()
      .map((k) => [k, envelope[k]]),
  );
  const signature = sign(null, Buffer.from(JSON.stringify(canonical)), client.privateKey);
  return http(
    "/issuer/membership",
    { ...envelope, signature: { algorithm: "Ed25519", key_id: client.id, value: signature.toString("base64") } },
    false,
    expected,
  );
}
function join(client, invite, expected = 200, id = realm) {
  assert(invite.startsWith("ri_"), "Missing invitation");
  const content = JSON.parse(Buffer.from(invite.slice(3), "base64url").toString());
  return membership(
    client,
    "join",
    { invite: content.secret, public_key: client.pub, label: "E2E device" },
    expected,
    id,
  );
}
function joinWithoutInvite(client, id, expected = 200) {
  return membership(client, "join", { public_key: client.pub, label: "E2E device" }, expected, id);
}
async function confirm(name) {
  await button(name, page.locator(".fixed").last()).click();
}
async function issue(purpose) {
  await page.getByLabel("Invite for").selectOption(purpose);
  await button("Generate invite").click();
  const code = page.getByLabel("Invitation code");
  await code.waitFor();
  const value = await code.inputValue();
  const receiptId = await page.evaluate(
    (id) => JSON.parse(sessionStorage.getItem("loran-admin:invite:" + id)).requestId,
    realm,
  );
  await button("Done").click();
  await code.waitFor({ state: "hidden" });
  await http(endpoint(realm, "/operations/" + receiptId + "/reveal"), {}, true, 409);
  return value;
}
async function reloadDetails() {
  await page.reload();
  await page.getByRole("heading", { name: "Invitations", exact: true }).waitFor();
}
async function uiAction(trigger, confirmation) {
  await trigger.click();
  const response = page.waitForResponse(
    (r) =>
      r.request().method() === "POST" &&
      (r.url().includes("member-actions") || r.url().includes("owner-invite") || r.url().includes("/retire")),
  );
  await confirm(confirmation);
  assert((await response).ok(), "UI action failed: " + confirmation);
}
async function stun(port) {
  const socket = dgram.createSocket("udp4");
  const request = Buffer.alloc(20);
  request.writeUInt16BE(1);
  request.writeUInt32BE(0x2112a442, 4);
  randomBytes(12).copy(request, 8);
  try {
    await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => reject(Error("STUN timed out")), 3000);
      socket.once("error", (e) => {
        clearTimeout(timeout);
        reject(e);
      });
      socket.once("message", (packet) => {
        clearTimeout(timeout);
        try {
          assert.equal(packet.readUInt16BE(0), 0x0101);
          assert(packet.subarray(8, 20).equals(request.subarray(8, 20)));
          resolve();
        } catch (e) {
          reject(e);
        }
      });
      socket.send(request, port, "127.0.0.1");
    });
  } finally {
    socket.close();
  }
}

try {
  await step("Browser login, protected API and legacy Apps link", async () => {
    await http("/admin/api/capabilities", null, false, 401);
    await page.goto(url("/admin/apps"));
    await page
      .locator('input[type="password"]')
      .fill((await readFile(process.env.LORAN_ADMIN_PASSWORD_FILE, "utf8")).trim());
    await page.locator('button[type="submit"]').click();
    await page.waitForFunction(() => Boolean(localStorage.getItem("loran_admin_token")));
    bearer = await page.evaluate(() => localStorage.getItem("loran_admin_token"));
    await page.goto(url("/admin/apps"));
    await page.waitForURL("**/admin/apps");
    const capabilities = await http("/admin/api/capabilities", null, true);
    assert(capabilities.realm_writes_enabled);
    for (let i = 0; i < 60; i++) {
      const descriptor = await fetch(url("/.well-known/actr"));
      if (descriptor.ok && (await descriptor.json()).app_signing_keys?.keys?.length) break;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    provider = capabilities.provider_id;
    appName = "Local acceptance " + randomUUID().slice(0, 8);
  });
  await step("Create suspended App with a signed three-package profile, then resume", async () => {
    await button("Create app").click();
    const capabilities = await http("/admin/api/capabilities", null, true);
    const advanced = page.locator("details").filter({ hasText: "Advanced settings" });
    const issuer = advanced.getByRole("textbox", { name: "Issuer URL", exact: true });
    assert.equal(await issuer.isVisible(), false);
    await advanced.locator("summary").click();
    assert.equal(await issuer.inputValue(), capabilities.connection_defaults.issuer_url);
    assert.equal(await advanced.getByRole("spinbutton").count(), 0);
    assert.equal(await advanced.getByLabel("Control plane ID").count(), 0);
    assert.equal(await advanced.getByLabel("Ticket audience").count(), 0);
    assert.equal(await advanced.getByLabel("Credential audience").count(), 0);
    await advanced.locator("summary").click();
    assert.equal(await page.getByLabel("App ID", { exact: true }).count(), 0);
    await page.getByLabel("Display name", { exact: true }).fill(appName);
    await page.getByLabel("Template name", { exact: true }).fill(appName);
    await page.getByLabel("Edit complete package selection").check();
    await page.getByLabel(/Package selection JSON/).fill(JSON.stringify(selection));
    const creation = page.waitForResponse(
      (r) => r.request().method() === "POST" && new URL(r.url()).pathname === "/admin/api/apps",
    );
    await button("Next").click();
    const creationResponse = await creation;
    assert.equal(creationResponse.request().postDataJSON().connection_overrides, undefined);
    const created = await creationResponse.json();
    if (!creationResponse.ok()) {
      throw Error(
        "Create app: " + (created.error_message || created.error || created.message || creationResponse.status()),
      );
    }
    realm = created.app.app_id;
    assert.match(realm.split("@")[0], /^app-[a-f0-9]{32}$/);
    assert(realm.endsWith("@" + provider));
    const first = page.locator("code").filter({ hasText: /^ri_/ }).first();
    await first.waitFor();
    ownerInvite = await first.innerText();
    const before = await http(endpoint(realm), null, true);
    assert.equal(before.app.enabled, false);
    assert.equal(before.app.policy.membership, "invite-only");
    await button("I have saved the invite, enable app access").click();
    await button(appName).click();
    await page.getByRole("heading", { name: appName, exact: true }).waitFor();
    assert.equal(decodeURIComponent(new URL(page.url()).pathname), "/admin/apps/" + realm);
    const { profile } = await http(endpoint(realm, "/profile"), null, true);
    assert.equal(profile.app.name, realm);
    assert.equal(profile.app.application_template_id, creationResponse.request().postDataJSON().template_id);
    assert.equal(profile.primary_package, "core");
    assert.equal(profile.front_package, "ui");
    assert.deepEqual(Object.keys(profile.packages).sort(), ["core", "extra", "ui"]);
    assert(profile.signature);
    assert.equal(profile.policy.membership, "invite-only");
    await joinWithoutInvite(device(), realm, { status: 400, error: "invalid_request" });
    await page.getByRole("region", { name: "Join policy" }).getByText("Invitation required").waitFor();
  });
  await step("Owner redeems first invite and explicitly authorizes the Admin device", async () => {
    await http(endpoint(realm, "/management-client"), { invite: ownerInvite }, true, "reject");
    ownerId = (await join(owner, ownerInvite)).member_id;
    const wrong = await membership(owner, "create_invite", { role: "editor", invite_expires_at: future(3600) });
    await http(endpoint(realm, "/management-client"), { invite: wrong.invite }, true, "reject");
    await membership(owner, "revoke_invite", { invite_id: wrong.invite_id });
    const grant = await membership(owner, "create_invite", {
      member_id: ownerId,
      invite_expires_at: future(3600),
    });
    await page.getByLabel("Owner device invite").fill(grant.invite);
    const attachment = page.waitForResponse(
      (r) => r.request().method() === "POST" && r.url().endsWith("/management-client"),
    );
    await button("Authorize Admin").click();
    const granted = await attachment;
    if (!granted.ok()) throw Error("Authorize Admin: " + (await granted.json()).error);
    await page.getByText("Authorized by the current Owner", { exact: true }).waitFor();
    const current = await http(endpoint(realm, "/management-client"), null, true);
    assert(current.connected && current.key_id !== owner.id);
  });
  await step("A lost invite response recovers the same code and does not issue a duplicate", async () => {
    let deliveredHash, issuedId;
    const delivery = url(endpoint(realm, "/member-actions"));
    const readPending = () => page.evaluate(
      (id) => JSON.parse(sessionStorage.getItem("loran-admin:invite:" + id)),
      realm,
    );
    await page.getByLabel("Invite for").selectOption("viewer");
    await page.route(delivery, async (route) => {
      const committed = await route.fetch();
      assert(committed.ok(), "Invitation commits successfully");
      const result = await committed.json();
      deliveredHash = createHash("sha256").update(result.invite).digest("hex");
      issuedId = result.invite_id;
      await route.abort("failed");
    }, { times: 1 });
    await button("Generate invite").click();
    await button("Retrieve last invite").waitFor();
    assert(await button("Generate invite").isDisabled());
    const first = await readPending();
    assert(deliveredHash && issuedId && first.requestId);
    const before = (await http(endpoint(realm, "/members"), null, true)).invites.length;
    await reloadDetails();
    await button("Retrieve last invite").click();
    const code = page.getByLabel("Invitation code");
    await code.waitFor();
    assert.equal(createHash("sha256").update(await code.inputValue()).digest("hex"), deliveredHash);
    assert.equal((await readPending()).requestId, first.requestId);
    assert.equal((await http(endpoint(realm, "/members"), null, true)).invites.length, before);
    await button("Done").click();
    await code.waitFor({ state: "hidden" });
    await http(endpoint(realm, "/operations/" + first.requestId + "/reveal"), {}, true, 409);
    await membership(owner, "revoke_invite", { invite_id: issuedId });
  });
  await step("Owner-signed rename preserves the App ID and complete package selection", async () => {
    const current = (await http(endpoint(realm, "/profile"), null, true)).profile;
    await page.getByText("Edit app profile", { exact: true }).click();
    const nextName = appName + " updated";
    await page.getByLabel("App display name").fill(nextName);
    await button("Save signed profile").click();
    await page.getByRole("heading", { name: nextName, exact: true }).waitFor();
    const profile = (await http(endpoint(realm, "/profile"), null, true)).profile;
    assert.equal(profile.app.name, realm);
    assert(profile.sequence > current.sequence);
    assert.deepEqual(profile.packages, current.packages);
  });
  await step("Suspension blocks redemption and a resumed app accepts the same invitation", async () => {
    const open = await issue("viewer"),
      appClient = device();
    await button("Pause app access").click();
    await button("Enable app access").waitFor();
    await join(appClient, open, "reject");
    await button("Enable app access").click();
    await button("Pause app access").waitFor();
    const joined = await join(appClient, open);
    assert.equal(joined.role, "viewer");
    await membership(owner, "remove_member", { member_id: joined.member_id });
  });
  const otherName = "Open admission " + randomUUID().slice(0, 8);
  const otherOwner = device();
  let other;
  let openProfile;
  await step("Create an open App in the browser with independent membership and a signed admission policy", async () => {
    await page.goto(url("/admin/apps"));
    await button("Create app").click();
    assert.equal(await page.getByLabel("App ID", { exact: true }).count(), 0);
    await page.getByLabel("Display name", { exact: true }).fill(otherName);
    await page.getByLabel("Template name", { exact: true }).fill(otherName);
    await page.getByRole("combobox", { name: "Membership", exact: true }).selectOption("open");
    await page.getByLabel("Invite-free joins per minute", { exact: true }).fill("1");
    await page.getByLabel("Member limit", { exact: true }).fill("4");
    await page.getByLabel("Edit complete package selection").check();
    await page.getByLabel(/Package selection JSON/).fill(JSON.stringify(selection));
    const creation = page.waitForResponse((r) => r.url() === url("/admin/api/apps") && r.request().method() === "POST");
    await button("Next").click();
    const created = await creation;
    assert.equal(created.status(), 201);
    other = (await created.json()).app.app_id;
    const code = page.locator("code").filter({ hasText: /^ri_/ }).first();
    await code.waitFor();
    const otherInvite = await code.innerText();
    await button("I have saved the invite, enable app access").click();
    const row = page.getByRole("row").filter({ has: button(otherName) });
    await row.getByText("0 / 4", { exact: true }).waitFor();
    await row.getByText("Open", { exact: true }).waitFor();
    await http(endpoint(realm, "/management-client"), { invite: otherInvite }, true, "reject");
    assert.equal((await http(endpoint(other, "/management-client"), null, true)).connected, false);
    await membership(owner, "list_members", {}, "reject", other);
    assert.equal((await join(otherOwner, otherInvite, 200, other)).role, "owner");
    openProfile = (await http(endpoint(other, "/profile"), null, true)).profile;
    assert(openProfile.signature);
    assert.deepEqual(openProfile.policy, { membership: "open", open_joins_per_minute: 1, max_members: 4 });
  });
  await step("Owner device authorization in an open App requires a current Owner invite and uses no member slot", async () => {
    const ownerMember = (await membership(otherOwner, "list_members", {}, 200, other))
      .members.find((member) => member.role === "owner").member_id;
    const grant = () => membership(otherOwner, "create_invite", {
      member_id: ownerMember,
      invite_expires_at: future(3600),
    }, 200, other);
    const revoked = await grant();
    await membership(otherOwner, "revoke_invite", { invite_id: revoked.invite_id }, 200, other);
    await http(endpoint(other, "/management-client"), { invite: revoked.invite }, true, 409);
    assert.equal((await http(endpoint(other), null, true)).app.active_members, 1);
    const active = await grant();
    assert((await http(endpoint(other, "/management-client"), { invite: active.invite }, true)).connected);
    assert.equal((await http(endpoint(other), null, true)).app.active_members, 1);
  });
  let unusedInvite;
  const lastEditor = device();
  await step("Open admission grants Viewer; per-App rate and capacity limits are enforced on real joins", async () => {
    const first = device(), second = device();
    const joined = await joinWithoutInvite(first, other);
    assert.equal(joined.role, "viewer");
    assert.equal((await joinWithoutInvite(first, other)).member_id, joined.member_id);
    const limited = await joinWithoutInvite(second, other, { status: 429, error: "join_rate_limited" });
    const invite = () =>
      membership(otherOwner, "create_invite", { role: "editor", invite_expires_at: future(3600) }, 200, other);
    assert.equal((await join(device(), (await invite()).invite, 200, other)).role, "editor");

    console.log("Waiting for the real admission window to expire (" + limited.retry_after_secs + " s)");
    await new Promise((resolve) => setTimeout(resolve, 1000 * limited.retry_after_secs + 500));
    assert.equal((await joinWithoutInvite(second, other)).role, "viewer");
    await joinWithoutInvite(device(), other, { status: 429, error: "quota" });
    unusedInvite = (await invite()).invite;
    await join(lastEditor, unusedInvite, { status: 429, error: "quota" }, other);
    const app = (await http(endpoint(other), null, true)).app;
    assert.equal(app.active_members, 4);
    assert.equal(app.effective_max_members, 4);
  });
  await step("Edit the App join policy; a quota refusal preserves an invitation", async () => {
    await button(otherName).click();
    const admission = page.getByRole("region", { name: "Join policy" });
    await admission.getByText("4 / 4", { exact: true }).waitFor();
    await button("Edit join policy", admission).click();
    const dialog = page.getByRole("dialog", { name: "Edit join policy" });
    await dialog.getByRole("combobox", { name: "Membership", exact: true }).selectOption("invite-only");
    await dialog.getByLabel("Member limit", { exact: true }).fill("5");
    await button("Save", dialog).click();
    await dialog.waitFor({ state: "hidden" });
    await admission.getByText("Invitation required", { exact: true }).waitFor();
    await admission.getByText("4 / 5", { exact: true }).waitFor();
    const { profile } = await http(endpoint(other, "/profile"), null, true);
    assert(profile.signature && profile.sequence > openProfile.sequence);
    assert.equal(profile.policy.membership, "invite-only");
    assert.equal(profile.policy.max_members, 5);
    await joinWithoutInvite(device(), other, { status: 400, error: "invalid_request" });
    assert.equal((await join(lastEditor, unusedInvite, 200, other)).role, "editor");
    await page.goto(url("/admin/apps"));
    const row = page.getByRole("row").filter({ has: button(otherName) });
    await row.getByText("Invitation required", { exact: true }).waitFor();
    await row.getByText("5 / 5", { exact: true }).waitFor();
    await http(endpoint(other, "/retire"), {}, true);
    await page.goto(url("/admin/apps/" + encodeURIComponent(realm)));
    await page.getByRole("heading", { name: "Invitations", exact: true }).waitFor();
  });
  await step("Viewer, Editor and additional Owner device redeem three distinct invitations", async () => {
    viewerInvite = await issue("viewer");
    const v = await join(viewer, viewerInvite);
    viewerId = v.member_id;
    assert.equal(v.role, "viewer");
    assert.equal((await join(viewer, viewerInvite)).member_id, viewerId);
    await join(device(), viewerInvite, "reject");
    editorInvite = await issue("editor");
    const e = await join(editor, editorInvite);
    editorId = e.member_id;
    assert.equal(e.role, "editor");
    ownerDeviceInvite = await issue("owner_device");
    const o = await join(secondOwner, ownerDeviceInvite);
    assert.equal(o.member_id, ownerId);
    assert.equal(o.role, "owner");
    await membership(owner, "list_members");
    await membership(secondOwner, "list_members");
    await membership(viewer, "create_invite", { role: "editor", invite_expires_at: future(3600) }, "reject");
  });
  await step("Owner device status failure preserves App details and independent actions", async () => {
    const deviceStatus = url(endpoint(realm, "/management-client"));
    const ownerSection = page.getByRole("region", { name: "Owner management device" });
    const viewerRow = page.getByText(viewerId, { exact: true }).locator("../..");
    let failedReads = 0;
    const failStatus = async (route) => {
      if (route.request().method() === "GET") {
        failedReads++;
        await route.fulfill({ status: 503, json: { error: "Owner device status unavailable" } });
      } else {
        await route.fallback();
      }
    };
    await page.route(deviceStatus, failStatus);
    try {
      await reloadDetails();
      await ownerSection.getByRole("status").filter({
        hasText: "Owner authorization could not be confirmed. Refresh the page to try again.",
      }).waitFor();
      assert(failedReads > 0);
      assert(await page.getByRole("heading", { name: "Application", exact: true }).isVisible());
      assert(await page.getByRole("heading", { name: "App Profile", exact: true }).isVisible());
      assert(await page.getByText(/^Sequence · \d+$/).isVisible());
      await page.getByText("Network details", { exact: true }).click();
      assert(await page.getByText("AFP · " + provider, { exact: true }).isVisible());
      assert(await page.getByText("Invitation required", { exact: true }).isVisible());
      assert(await viewerRow.isVisible());
      assert.equal(await ownerSection.getByLabel("Owner device invite").count(), 0);
      assert.equal(await page.getByRole("alert").count(), 0);
      for (const control of [button("Generate invite"), button("Make Editor", viewerRow), button("Release packages")]) {
        assert(await control.isDisabled());
      }
      assert(await button("Edit join policy").isEnabled());
      await button("Recover Owner").click();
      await page.getByRole("heading", { name: "Recover Owner", exact: true }).waitFor();
      await button("Cancel").click();
      await button("Pause app access").click();
      await button("Enable app access").click();
      await button("Pause app access").waitFor();
      assert(await button("Generate invite").isDisabled());
    } finally {
      await page.unroute(deviceStatus, failStatus);
    }
    await reloadDetails();
    await ownerSection.getByText("Authorized by the current Owner", { exact: true }).waitFor();
    assert.equal(await ownerSection.getByRole("status").count(), 0);
    for (const control of [button("Generate invite"), button("Make Editor", viewerRow), button("Release packages")]) {
      assert(await control.isEnabled());
    }
  });
  await step("Retry preserves an invite, conflicting retries fail, revocation prevents redemption", async () => {
    const id = randomUUID(),
      action = { request_id: id, action: "invite_member", role: "viewer", days: 1 };
    const first = await http(endpoint(realm, "/member-actions"), action, true);
    const retry = await http(endpoint(realm, "/member-actions"), action, true);
    assert(first.invite === retry.invite, "A retry minted another invitation");
    await http(endpoint(realm, "/member-actions"), { ...action, role: "editor" }, true, 409);
    await reloadDetails();
    const row = page.locator("li").filter({ hasText: first.invite_id });
    await uiAction(button("Revoke invitation", row), "Revoke invitation");
    await join(device(), first.invite, "reject");
    await http(endpoint(realm, "/operations/" + id + "/reveal"), {}, true, 409);
  });
  await step("Governance changes roles, revokes a device and removes a member", async () => {
    await reloadDetails();
    const member = page.getByText(viewerId, { exact: true }).locator("../..");
    await uiAction(button("Make Editor", member), "Change role");
    await member.getByRole("button", { name: "Make Viewer" }).waitFor();
    const clientRow = page.getByText(secondOwner.id, { exact: true }).locator("../..");
    await uiAction(button("Revoke device", clientRow), "Revoke device");
    await membership(secondOwner, "list_members", {}, "reject");
    await uiAction(button("Remove member", member), "Remove member");
    await membership(viewer, "list_members", {}, "reject");
  });
  await step(
    "Ownership transfer invalidates Admin privileges; recovery replaces Owner devices upon redemption",
    async () => {
      await reloadDetails();
      const member = page.getByText(editorId, { exact: true }).locator("../..");
      await uiAction(button("Transfer ownership", member), "Transfer ownership");
      await page.getByLabel("Owner device invite").waitFor();
      await http(
        endpoint(realm, "/member-actions"),
        { request_id: randomUUID(), action: "invite_member", role: "viewer", days: 1 },
        true,
        409,
      );
      await uiAction(button("Recover Owner"), "Recover Owner");
      const recovery = await page.locator(".fixed code").innerText();
      await membership(editor, "list_members");
      assert.equal((await join(device(), recovery)).role, "owner");
      await membership(editor, "list_members", {}, "reject");
      await button("Close", page.locator(".fixed")).click();
    },
  );
  await step("Retire app permanently and read back its profile", async () => {
    await uiAction(button("Retire app"), "Retire app");
    const current = await http(endpoint(realm), null, true);
    assert.equal(current.app.status, "retired");
    assert.equal((await http(endpoint(realm, "/profile"), null, true)).profile.app.status, "retired");
  });
  await step("Dashboard, architecture, WSS Relay, actual network listeners and UDP STUN", async () => {
    await page.goto(url("/admin"));
    await page.getByRole("link", { name: "WSS Relay service details", exact: true }).click();
    await page.getByRole("heading", { name: "WSS Relay", exact: true }).waitFor();
    const relay = await http("/admin/api/services/relay", null, true);
    assert(relay.enabled && relay.status.is_healthy);
    await page.getByText(relay.config.public_url, { exact: true }).waitFor();
    await page.getByRole("link", { name: "Architecture", exact: true }).click();
    await page.locator('a[href="/admin/services/relay"]').last().waitFor();
    await page.getByRole("link", { name: "Network", exact: true }).click();
    await button("Run checks").click();
    const { services } = await http("/admin/api/node/services", null, true);
    const signer = services.find((s) => s.type === 5);
    assert.equal(signer.port, Number(new URL(signer.url).port));
    const probe = await http("/admin/api/network/probe/" + signer.port + "?service_type=5", null, true);
    assert(probe.reachable);
    assert.equal(probe.target, new URL(signer.url).host);
    const ice = services.find((s) => s.type === 1);
    await stun(ice.port);
    assert.deepEqual(pageErrors, []);
  });
  if (process.env.LORAN_ADMIN_PACKAGE_SELECTION_FILE) {
    await step("Verify real signed Service and Front archives; reject a mismatched digest", async () => {
      const real = JSON.parse(await readFile(process.env.LORAN_ADMIN_PACKAGE_SELECTION_FILE, "utf8"));
      await page.goto(url("/admin/apps"));
      await button("Create app").click();
      await page.getByLabel("Edit complete package selection").check();
      await page.getByLabel(/Package selection JSON/).fill(JSON.stringify(real));
      await button("Verify package archives").click();
      await page
        .getByRole("status")
        .filter({ hasText: /package archives verified/ })
        .waitFor({ timeout: 95000 });
      real.packages[real.front_package].sha256 = "0".repeat(64);
      await http("/admin/api/apps/check-selection", real, true, 422);
    });
  }
  await step("Metrics distinguish empty samples and read failures in the browser", async () => {
    let unavailable = false;
    await page.route("**/admin/api/metrics/timeseries?**", (route) =>
      route.fulfill({
        status: unavailable ? 503 : 200,
        contentType: "application/json",
        body: JSON.stringify(unavailable ? { error: "unavailable" } : { samples: [] }),
      }),
    );
    await page.goto(url("/admin/services/relay"));
    await page.getByText("No samples in this period.", { exact: true }).waitFor();
    unavailable = true;
    await page.reload();
    await page
      .getByText(/metrics.*unavailable|unable to load metrics/i)
      .first()
      .waitFor();
    assert.deepEqual(pageErrors, []);
  });
} finally {
  await browser.close();
  if (process.env.LORAN_ADMIN_E2E_REPORT) {
    await writeFile(
      process.env.LORAN_ADMIN_E2E_REPORT,
      JSON.stringify({ app: realm, passed, finished_at: now() }, null, 2) + "\n",
    );
  }
}
