export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === "OPTIONS" && url.pathname.startsWith("/api/shares")) {
      return new Response(null, { status: 204, headers: corsHeaders(url) });
    }

    if (url.pathname === "/api/shares" && request.method === "POST") {
      return json({ error: "Share creation has been disabled" }, 410, {}, url);
    }

    const match = url.pathname.match(/^\/api\/shares\/([A-Za-z0-9_-]{20,32})$/);
    if (match && request.method === "GET") {
      return getShare(match[1], env, url);
    }
    if (match && request.method === "DELETE") {
      return deleteShare(request, match[1], env, url);
    }

    if (request.method !== "GET" && request.method !== "HEAD") {
      return json({ error: "Method not allowed" }, 405, {}, url);
    }

    if (url.pathname.startsWith("/s/")) {
      // Fetch the root document to avoid Pages redirecting /index.html to /,
      // which would discard the share id from the browser URL.
      const indexUrl = new URL("/", url);
      const indexResponse = await env.ASSETS.fetch(new Request(indexUrl, request));
      return new Response(indexResponse.body, {
        status: indexResponse.status,
        headers: indexResponse.headers,
      });
    }

    return env.ASSETS.fetch(request);
  },
};

async function getShare(id, env, url) {
  const record = await env.SHARES.get(`share:${id}`, "json");
  if (!record || record.expiresAt <= Date.now()) {
    return json({ error: "Share not found or expired" }, 404, {}, url);
  }

  return json(
    {
      encrypted: record.encrypted,
      createdAt: record.createdAt,
      expiresAt: record.expiresAt,
    },
    200,
    { "Cache-Control": "private, no-store" },
    url,
  );
}

async function deleteShare(request, id, env, url) {
  const deleteToken = request.headers.get("x-delete-token");
  if (!deleteToken || deleteToken.length > 64) {
    return json({ error: "Invalid delete token" }, 401, {}, url);
  }

  const record = await env.SHARES.get(`share:${id}`, "json");
  if (!record) {
    return new Response(null, { status: 204, headers: corsHeaders(url) });
  }

  const suppliedHash = await sha256(deleteToken);
  if (!timingSafeEqual(suppliedHash, record.deleteTokenHash)) {
    return json({ error: "Invalid delete token" }, 403, {}, url);
  }

  await env.SHARES.delete(`share:${id}`);
  return new Response(null, { status: 204, headers: corsHeaders(url) });
}

async function sha256(value) {
  const bytes = new TextEncoder().encode(value);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return base64Url(new Uint8Array(digest));
}

function base64Url(bytes) {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function timingSafeEqual(left, right) {
  if (typeof left !== "string" || typeof right !== "string" || left.length !== right.length) {
    return false;
  }
  let result = 0;
  for (let index = 0; index < left.length; index += 1) {
    result |= left.charCodeAt(index) ^ right.charCodeAt(index);
  }
  return result === 0;
}

function json(body, status, extraHeaders = {}, url = null) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
      "X-Content-Type-Options": "nosniff",
      ...(url ? corsHeaders(url) : {}),
      ...extraHeaders,
    },
  });
}

function corsHeaders(url) {
  return {
    "Access-Control-Allow-Origin": url.origin,
    Vary: "Origin",
    "Access-Control-Allow-Methods": "GET, DELETE, OPTIONS",
    "Access-Control-Allow-Headers": "X-Delete-Token",
  };
}
