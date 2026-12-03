import assert from "node:assert/strict";
import test from "node:test";
import worker from "./worker.mjs";

const origin = "https://directory.example";
const secrets = { TURN_KEY_ID: "fixture", TURN_KEY_API_TOKEN: "server-only" };
const request = (path, method = "GET") => new Request(origin + path, { method });

test("the public directory advertises issuance only when configured", async () => {
  const nodes = await (await worker.fetch(request("/v1/nodes"), secrets)).json();
  assert.equal(nodes.turn_credentials_url, "/v1/turn/credentials");
  assert.ok(!JSON.stringify(nodes).includes(secrets.TURN_KEY_API_TOKEN));
  const unconfigured = await (await worker.fetch(request("/v1/nodes"))).json();
  assert.equal(unconfigured.turn_credentials_url, undefined);
  assert.equal((await worker.fetch(request(nodes.turn_credentials_url, "POST"))).status, 503);
  assert.equal((await worker.fetch(request(nodes.turn_credentials_url), secrets)).status, 405);
});

test("anonymous clients receive fresh, scoped, uncached credentials", async (t) => {
  const url = "turn:turn.cloudflare.com:3478?transport=udp";
  let calls = 0;
  t.mock.method(globalThis, "fetch", async (upstream, options) => {
    assert.match(upstream, /^https:\/\/rtc\.live\.cloudflare\.com\/v1\/turn\/keys\/fixture\//);
    assert.equal(options.headers.Authorization, "Bearer server-only");
    assert.equal(options.redirect, "manual");
    assert.equal(JSON.parse(options.body).ttl, 3600);
    calls++;
    return Response.json({ iceServers: [
      { urls: ["stun:unused.test:3478"] },
      { urls: [url, "turn:other.test:3478"], username: "user" + calls, credential: "temporary" },
    ] });
  });
  for (let i = 1; i <= 2; i++) {
    const response = await worker.fetch(request("/v1/turn/credentials", "POST"), secrets);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("Cache-Control"), "no-store");
    assert.equal(response.headers.get("Access-Control-Allow-Origin"), "*");
    const login = await response.json();
    assert.deepEqual(login.iceServers, [{ urls: [url], username: "user" + i, credential: "temporary" }]);
    assert.ok(login.expires_at > Date.now() / 1000 + 3500);
  }
});

test("browser preflight permits public access without issuing credentials", async () => {
  for (const [path, method] of [["/v1/nodes", "GET"], ["/v1/turn/credentials", "POST"]]) {
    const preflight = await worker.fetch(request(path, "OPTIONS"), secrets);
    assert.equal(preflight.status, 204);
    assert.equal(preflight.headers.get("Access-Control-Allow-Origin"), "*");
    assert.ok(preflight.headers.get("Access-Control-Allow-Methods").includes(method));
  }
});

test("upstream failures do not expose their response", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("provider details", { status: 403 }));
  const result = await worker.fetch(request("/v1/turn/credentials", "POST"), secrets);
  assert.equal(result.status, 502);
  assert.equal(result.headers.get("Cache-Control"), "no-store");
  assert.equal(await result.text(), "");
});

test("a provider redirect is rejected without forwarding the TURN key", async (t) => {
  const upstream = t.mock.method(globalThis, "fetch", async (_url, options) => {
    assert.equal(options.redirect, "manual");
    return Response.redirect("https://elsewhere.example/credentials", 307);
  });
  const response = await worker.fetch(request("/v1/turn/credentials", "POST"), secrets);
  assert.equal(upstream.mock.callCount(), 1);
  assert.equal(response.status, 502);
  assert.equal(await response.text(), "");
});
