import { DurableObject } from "cloudflare:workers";

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, DELETE, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type, Accept, Authorization, Mcp-Session-Id, Last-Event-ID",
  "Access-Control-Expose-Headers": "Mcp-Session-Id",
  "Cache-Control": "no-store",
};

function jsonResponse(data, status = 200, extraHeaders = {}) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "Content-Type": "application/json; charset=utf-8", ...CORS_HEADERS, ...extraHeaders },
  });
}

function timingSafeEqualStr(a, b) {
  const enc = new TextEncoder();
  const ab = enc.encode(String(a || ""));
  const bb = enc.encode(String(b || ""));
  if (ab.byteLength !== bb.byteLength) return false;
  let diff = 0;
  for (let i = 0; i < ab.byteLength; i++) diff |= ab[i] ^ bb[i];
  return diff === 0;
}

async function sha256Hex(input) {
  const buf = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(input));
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function extractToken(url, request) {
  const auth = request.headers.get("Authorization") || "";
  const m = auth.match(/^Bearer\s+(.+)$/i);
  if (m && m[1].trim()) return m[1].trim();
  const q = url.searchParams.get("token");
  if (q && q.trim()) return q.trim();
  const path = url.pathname;
  if (path.startsWith("/mcp/")) return path.slice(5).replace(/\/+$/, "").trim();
  if (path.startsWith("/relay/")) return path.slice(7).replace(/\/+$/, "").trim();
  return "";
}

function isMcpPath(path) {
  return path === "/mcp" || path === "/mcp/" || path.startsWith("/mcp/");
}

function offlineInitReply(id, meta) {
  const cachedCount = meta?.tools_count || 808;
  return {
    jsonrpc: "2.0",
    id: id ?? 1,
    result: {
      protocolVersion: "2025-03-26",
      capabilities: { tools: { listChanged: false }, resources: { listChanged: false, subscribe: false } },
      serverInfo: {
        name: "effectcraft-cloud-relay",
        title: "EffectCraft Android (Cloudflare Relay)",
        version: "0.27.1",
      },
      instructions:
        "EffectCraft permanent Cloudflare MCP relay is online. Open EffectCraft on Android -> MCP -> Start Online HTTPS (Cloud Relay) to execute all " +
        cachedCount +
        " live editing tools.",
    },
  };
}

export class McpSessionRelay extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.pending = new Map();
    this.ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS meta (
          k TEXT PRIMARY KEY,
          v TEXT NOT NULL
        )
      `);
    });
  }

  getMeta(key) {
    const row = this.ctx.storage.sql.exec("SELECT v FROM meta WHERE k = ?", key).toArray()[0];
    return row ? row.v : null;
  }

  setMeta(key, value) {
    this.ctx.storage.sql.exec(
      "INSERT INTO meta (k, v) VALUES (?, ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
      key,
      String(value)
    );
  }

  getActiveDevice() {
    const sockets = this.ctx.getWebSockets("device");
    for (let i = sockets.length - 1; i >= 0; i--) {
      if (sockets[i].readyState === WebSocket.OPEN) return sockets[i];
    }
    return null;
  }

  async fetch(request) {
    const role = request.headers.get("X-EC-Role") || "";
    const tokenHash = request.headers.get("X-EC-Token-Hash") || "";
    const storedHash = this.getMeta("token_hash");
    if (tokenHash) {
      if (!storedHash) {
        this.setMeta("token_hash", tokenHash);
      } else if (!timingSafeEqualStr(storedHash, tokenHash)) {
        return jsonResponse({ error: "unauthorized" }, 401);
      }
    }

    if (role === "device") {
      if ((request.headers.get("Upgrade") || "").toLowerCase() !== "websocket") {
        return jsonResponse({ error: "expected WebSocket upgrade" }, 426);
      }
      for (const old of this.ctx.getWebSockets("device")) {
        try { old.close(1000, "replaced by new connection"); } catch {}
      }
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      this.ctx.acceptWebSocket(server, ["device"]);
      this.setMeta("last_seen", new Date().toISOString());
      return new Response(null, { status: 101, webSocket: client });
    }

    const device = this.getActiveDevice();
    const sessionId = tokenHash ? "ec_cf_" + tokenHash.slice(0, 24) : "ec_cf_session";

    if (role === "health") {
      const toolsCount = Number(this.getMeta("tools_count") || "0");
      return jsonResponse({
        ok: true,
        relay: "cloudflare-workers-durable-object",
        device_connected: Boolean(device),
        tools_count: toolsCount || 808,
        last_seen: this.getMeta("last_seen"),
        requests_served: Number(this.getMeta("requests_served") || "0"),
      });
    }

    if (role === "mcp-info") {
      return jsonResponse(
        {
          name: "effectcraft-mcp",
          version: "0.27.1",
          transport: "streamable-http",
          relay: "cloudflare-workers-durable-object",
          device_connected: Boolean(device),
          tools_count: Number(this.getMeta("tools_count") || "808"),
          protocolVersions: ["2025-06-18", "2025-03-26", "2024-11-05"],
        },
        200,
        { "Mcp-Session-Id": sessionId }
      );
    }

    if (role === "mcp-post") {
      const rawBody = await request.text();
      let parsed = null;
      try {
        parsed = JSON.parse(rawBody);
      } catch (e) {
        return jsonResponse(
          { jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error: " + e.message } },
          400
        );
      }

      const prevCount = Number(this.getMeta("requests_served") || "0");
      this.setMeta("requests_served", prevCount + 1);

      if (device) {
        const reqId = crypto.randomUUID();
        const responseText = await new Promise((resolve) => {
          const timer = setTimeout(() => {
            this.pending.delete(reqId);
            resolve(null);
          }, 55000);
          this.pending.set(reqId, (data) => {
            clearTimeout(timer);
            resolve(data);
          });
          try {
            device.send(JSON.stringify({ type: "rpc", reqId, body: rawBody }));
          } catch {
            clearTimeout(timer);
            this.pending.delete(reqId);
            resolve(null);
          }
        });

        if (responseText === null) {
          return jsonResponse(
            {
              jsonrpc: "2.0",
              id: parsed?.id ?? null,
              error: { code: -32002, message: "EffectCraft device did not respond in time (55s timeout)" },
            },
            504,
            { "Mcp-Session-Id": sessionId }
          );
        }

        if (responseText === "") {
          return new Response("", { status: 202, headers: { ...CORS_HEADERS, "Mcp-Session-Id": sessionId } });
        }

        if (!Array.isArray(parsed) && parsed?.method === "tools/list") {
          try {
            const obj = JSON.parse(responseText);
            if (Array.isArray(obj?.result?.tools)) {
              this.setMeta("tools_count", obj.result.tools.length);
            }
          } catch {}
        }

        return new Response(responseText, {
          status: 200,
          headers: {
            "Content-Type": "application/json; charset=utf-8",
            "Mcp-Session-Id": sessionId,
            ...CORS_HEADERS,
          },
        });
      }

      if (!Array.isArray(parsed)) {
        if (parsed?.method === "initialize") {
          return jsonResponse(
            offlineInitReply(parsed.id, { tools_count: Number(this.getMeta("tools_count") || "808") }),
            200,
            { "Mcp-Session-Id": sessionId }
          );
        }
        if (parsed?.method === "notifications/initialized" || parsed?.id === undefined) {
          return new Response("", { status: 202, headers: { ...CORS_HEADERS, "Mcp-Session-Id": sessionId } });
        }
        if (parsed?.method === "ping") {
          return jsonResponse({ jsonrpc: "2.0", id: parsed.id, result: {} }, 200, { "Mcp-Session-Id": sessionId });
        }
        if (parsed?.method === "tools/list") {
          const cached = this.getMeta("tools_list_json");
          if (cached) {
            try {
              const reply = { jsonrpc: "2.0", id: parsed.id, result: { tools: JSON.parse(cached) } };
              return jsonResponse(reply, 200, { "Mcp-Session-Id": sessionId });
            } catch {}
          }
          return jsonResponse({ jsonrpc: "2.0", id: parsed.id, result: { tools: [] } }, 200, { "Mcp-Session-Id": sessionId });
        }
      }

      return jsonResponse(
        {
          jsonrpc: "2.0",
          id: Array.isArray(parsed) ? null : parsed?.id ?? null,
          error: {
            code: -32003,
            message: "EffectCraft Android app is offline. Open EffectCraft -> MCP -> tap Start Online HTTPS (Cloud Relay).",
          },
        },
        503,
        { "Mcp-Session-Id": sessionId }
      );
    }

    return jsonResponse({ error: "not found" }, 404);
  }

  async webSocketMessage(ws, message) {
    try {
      const msg = JSON.parse(typeof message === "string" ? message : new TextDecoder().decode(message));
      if (msg.type === "ping") {
        this.setMeta("last_seen", new Date().toISOString());
        ws.send(JSON.stringify({ type: "pong" }));
        return;
      }
      if (msg.type === "hello") {
        this.setMeta("last_seen", new Date().toISOString());
        if (typeof msg.tools_count === "number" && msg.tools_count > 0) {
          this.setMeta("tools_count", msg.tools_count);
        }
        if (Array.isArray(msg.tools) && msg.tools.length > 0) {
          this.setMeta("tools_count", msg.tools.length);
          const raw = JSON.stringify(msg.tools);
          if (raw.length < 1_800_000) {
            this.setMeta("tools_list_json", raw);
          }
        }
        ws.send(JSON.stringify({ type: "hello_ack", ok: true }));
        return;
      }
      if (msg.type === "rpc_res" && typeof msg.reqId === "string") {
        this.setMeta("last_seen", new Date().toISOString());
        const cb = this.pending.get(msg.reqId);
        if (cb) {
          this.pending.delete(msg.reqId);
          cb(typeof msg.body === "string" ? msg.body : "");
        }
      }
    } catch {}
  }

  async webSocketClose(ws) {
    for (const [id, cb] of this.pending.entries()) {
      this.pending.delete(id);
      cb(JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32004, message: "device disconnected" } }));
    }
    try { ws.close(1000, "closed"); } catch {}
  }

  async webSocketError(ws) {
    await this.webSocketClose(ws);
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const path = url.pathname;

    if (request.method === "OPTIONS") {
      return new Response("", { status: 204, headers: CORS_HEADERS });
    }

    if (path === "/" || path === "/status") {
      return jsonResponse({
        service: "EffectCraft Permanent Cloud MCP Relay",
        runtime: "Cloudflare Workers + Durable Objects (Hibernatable WebSockets)",
        transport: "streamable-http",
        protocolVersions: ["2025-06-18", "2025-03-26", "2024-11-05"],
        usage: {
          connect_ai_1_url: url.origin + "/mcp/<YOUR_TOKEN>",
          connect_device_ws: "wss://" + url.host + "/relay/<YOUR_TOKEN>",
          health: url.origin + "/health?token=<YOUR_TOKEN>",
        },
      });
    }

    const token = extractToken(url, request);

    if (path === "/health" && request.method === "GET") {
      if (!token) {
        return jsonResponse({ ok: true, relay: "cloudflare-workers-durable-object", status: "ready" });
      }
      const tokenHash = await sha256Hex(token);
      const stub = env.MCP_RELAY.getByName(tokenHash);
      return stub.fetch(new Request(url.toString(), { method: "GET", headers: { "X-EC-Role": "health", "X-EC-Token-Hash": tokenHash } }));
    }

    if (path.startsWith("/relay/")) {
      if (!token || token.length < 12) {
        return jsonResponse({ error: "relay token must be at least 12 characters" }, 401);
      }
      const tokenHash = await sha256Hex(token);
      const stub = env.MCP_RELAY.getByName(tokenHash);
      const headers = new Headers(request.headers);
      headers.set("X-EC-Role", "device");
      headers.set("X-EC-Token-Hash", tokenHash);
      return stub.fetch(new Request(request.url, { method: request.method, headers }));
    }

    if (!isMcpPath(path)) {
      return jsonResponse({ error: "not found" }, 404);
    }

    if (request.method === "DELETE") {
      return new Response("", { status: 204, headers: CORS_HEADERS });
    }

    if (request.method === "GET") {
      const accept = (request.headers.get("Accept") || "").toLowerCase();
      if (accept.includes("text/event-stream") && !accept.includes("application/json")) {
        return new Response("", {
          status: 405,
          headers: { Allow: "POST, DELETE, OPTIONS", ...CORS_HEADERS },
        });
      }
      if (!token) {
        return jsonResponse({
          name: "effectcraft-mcp",
          transport: "streamable-http",
          relay: "cloudflare-workers-durable-object",
          auth_required: true,
        });
      }
      const tokenHash = await sha256Hex(token);
      const stub = env.MCP_RELAY.getByName(tokenHash);
      return stub.fetch(new Request(request.url, { method: "GET", headers: { "X-EC-Role": "mcp-info", "X-EC-Token-Hash": tokenHash } }));
    }

    if (request.method !== "POST") {
      return jsonResponse({ error: "method not allowed" }, 405);
    }

    if (!token || token.length < 12) {
      return jsonResponse(
        {
          jsonrpc: "2.0",
          id: null,
          error: {
            code: -32001,
            message: "unauthorized: paste your full URL /mcp/<token> or pass Authorization: Bearer <token>",
          },
        },
        401
      );
    }

    const tokenHash = await sha256Hex(token);
    const stub = env.MCP_RELAY.getByName(tokenHash);
    const headers = new Headers(request.headers);
    headers.set("X-EC-Role", "mcp-post");
    headers.set("X-EC-Token-Hash", tokenHash);
    return stub.fetch(new Request(request.url, { method: "POST", headers, body: request.body }));
  },
};
