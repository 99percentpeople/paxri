const directory = {
  version: 1,
  ttl_seconds: 21600,
  relays: ["https://relay.outl.app"],
  turn: [
    "turn:turn.cloudflare.com:3478?transport=udp",
    "turn:turn.cloudflare.com:443?transport=udp",
    "turns:turn.cloudflare.com:443?transport=tcp",
  ],
};

const credentialPath = "/v1/turn/credentials";
const lifetime = 3600;
const publicAccess = { "Access-Control-Allow-Origin": "*" };
const privateHeaders = { ...publicAccess, "Cache-Control": "no-store" };

async function issue(env) {
  if (!env.TURN_KEY_ID || !env.TURN_KEY_API_TOKEN) {
    return new Response(null, { status: 503, headers: privateHeaders });
  }
  const expiresAt = Math.floor(Date.now() / 1000) + lifetime;
  const url = `https://rtc.live.cloudflare.com/v1/turn/keys/${encodeURIComponent(env.TURN_KEY_ID)}/credentials/generate-ice-servers`;
  try {
    const issued = await fetch(url, {
      method: "POST",
      headers: { Authorization: `Bearer ${env.TURN_KEY_API_TOKEN}`, "Content-Type": "application/json" },
      body: JSON.stringify({ ttl: lifetime }),
      redirect: "manual",
      signal: AbortSignal.timeout(8000),
    });
    if (issued.ok) {
      const { iceServers } = await issued.json();
      const servers = [];
      for (const server of Array.isArray(iceServers) ? iceServers : [iceServers]) {
        if (typeof server?.username !== "string" || !server.username ||
            typeof server.credential !== "string" || !server.credential) {
          continue;
        }
        const upstreamUrls = Array.isArray(server.urls) ? server.urls : [server.urls];
        const urls = directory.turn.filter(url => upstreamUrls.includes(url));
        if (urls.length) servers.push({ urls, username: server.username, credential: server.credential });
      }
      if (servers.length) {
        return Response.json({ iceServers: servers, expires_at: expiresAt }, { headers: privateHeaders });
      }
    }
  } catch {
    // Upstream error bodies can contain credential material.
  }
  return new Response(null, { status: 502, headers: privateHeaders });
}

export default {
  async fetch(request, env = {}) {
    const path = new URL(request.url).pathname;
    if (path !== "/v1/nodes" && path !== credentialPath) return new Response(null, { status: 404 });
    const methods = path === credentialPath ? ["POST"] : ["GET", "HEAD"];
    if (request.method === "OPTIONS") {
      return new Response(null, {
        status: 204,
        headers: {
          ...privateHeaders,
          "Access-Control-Allow-Methods": methods.join(", "),
          "Access-Control-Allow-Headers": "Content-Type",
        },
      });
    }
    if (!methods.includes(request.method)) {
      return new Response(null, {
        status: 405,
        headers: { ...privateHeaders, Allow: [...methods, "OPTIONS"].join(", ") },
      });
    }
    if (path === credentialPath) return issue(env);
    const nodes = env.TURN_KEY_ID && env.TURN_KEY_API_TOKEN
      ? { ...directory, turn_credentials_url: credentialPath } : directory;
    return new Response(request.method === "HEAD" ? null : JSON.stringify(nodes), {
      headers: {
        ...publicAccess,
        "Content-Type": "application/json; charset=utf-8",
        "Cache-Control": "public, max-age=300",
      },
    });
  },
};
