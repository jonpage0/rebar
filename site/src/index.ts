export interface Env {
  readonly REBAR_REPO?: string;
}

type Route =
  | { readonly kind: "redirect_apex"; readonly target: string }
  | { readonly kind: "install" }
  | { readonly kind: "llms" }
  | { readonly kind: "rules" }
  | { readonly kind: "logo" }
  | { readonly kind: "home" }
  | { readonly kind: "not_found" };

const DEFAULT_REPO = "jonpage0/rebar";
const UPSTREAM_CACHE_SECONDS = 300;

const BASE_SECURITY_HEADERS: Readonly<Record<string, string>> = {
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};

const LOGO_SVG = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128" role="img" aria-label="Rebar">
  <defs>
    <linearGradient id="bg" x1="16" y1="8" x2="112" y2="120" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#1e293b"/>
      <stop offset="55%" stop-color="#0f172a"/>
      <stop offset="100%" stop-color="#090d16"/>
    </linearGradient>
    <linearGradient id="rim" x1="16" y1="8" x2="112" y2="120" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#fb923c" stop-opacity="0.55"/>
      <stop offset="50%" stop-color="#94a3b8" stop-opacity="0.3"/>
      <stop offset="100%" stop-color="#ea580c" stop-opacity="0.45"/>
    </linearGradient>
    <radialGradient id="glow" cx="64" cy="64" r="44" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#ea580c" stop-opacity="0.28"/>
      <stop offset="65%" stop-color="#f97316" stop-opacity="0.06"/>
      <stop offset="100%" stop-color="#0f172a" stop-opacity="0"/>
    </radialGradient>
    <linearGradient id="steelH" x1="18" y1="0" x2="110" y2="0" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#64748b"/>
      <stop offset="48%" stop-color="#cbd5e1"/>
      <stop offset="100%" stop-color="#475569"/>
    </linearGradient>
    <linearGradient id="steelV" x1="0" y1="18" x2="0" y2="110" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#94a3b8"/>
      <stop offset="50%" stop-color="#e2e8f0"/>
      <stop offset="100%" stop-color="#64748b"/>
    </linearGradient>
    <linearGradient id="rustTie" x1="36" y1="36" x2="92" y2="92" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#fdba74"/>
      <stop offset="45%" stop-color="#f97316"/>
      <stop offset="100%" stop-color="#c2410c"/>
    </linearGradient>
  </defs>
  <rect x="4" y="4" width="120" height="120" rx="28" fill="url(#bg)"/>
  <rect x="5" y="5" width="118" height="118" rx="27" fill="none" stroke="url(#rim)" stroke-width="2"/>
  <circle cx="64" cy="64" r="44" fill="url(#glow)"/>
  <g transform="rotate(-12 64 64)">
    <rect x="18" y="38" width="92" height="11" rx="5.5" fill="url(#steelH)"/>
    <rect x="18" y="79" width="92" height="11" rx="5.5" fill="url(#steelH)"/>
    <g stroke="#0f172a" stroke-opacity="0.45" stroke-width="2.2" stroke-linecap="round">
      <path d="M27 38.5L23 48.5M37 38.5L33 48.5M56 38.5L52 48.5M66 38.5L62 48.5M76 38.5L72 48.5M95 38.5L91 48.5M104 38.5L100 48.5"/>
      <path d="M27 79.5L23 89.5M37 79.5L33 89.5M56 79.5L52 89.5M66 79.5L62 89.5M76 79.5L72 89.5M95 79.5L91 89.5M104 79.5L100 89.5"/>
    </g>
    <rect x="38" y="18" width="11" height="92" rx="5.5" fill="url(#steelV)"/>
    <rect x="79" y="18" width="11" height="92" rx="5.5" fill="url(#steelV)"/>
    <g stroke="#0f172a" stroke-opacity="0.45" stroke-width="2.2" stroke-linecap="round">
      <path d="M38.5 27L48.5 23M38.5 36L48.5 32M38.5 57L48.5 53M38.5 67L48.5 63M38.5 76L48.5 72M38.5 96L48.5 92M38.5 104L48.5 100"/>
      <path d="M79.5 27L89.5 23M79.5 36L89.5 32M79.5 57L89.5 53M79.5 67L89.5 63M79.5 76L89.5 72M79.5 96L89.5 92M79.5 104L89.5 100"/>
    </g>
    <g stroke="url(#rustTie)" stroke-width="4.5" stroke-linecap="round">
      <line x1="36" y1="51" x2="51" y2="36"/>
      <line x1="77" y1="51" x2="92" y2="36"/>
      <line x1="36" y1="92" x2="51" y2="77"/>
      <line x1="77" y1="92" x2="92" y2="77"/>
    </g>
    <g fill="#fff7ed" fill-opacity="0.7">
      <circle cx="43.5" cy="43.5" r="2.1"/>
      <circle cx="84.5" cy="43.5" r="2.1"/>
      <circle cx="43.5" cy="84.5" r="2.1"/>
      <circle cx="84.5" cy="84.5" r="2.1"/>
    </g>
  </g>
</svg>
`;

export function resolveRoute(url: URL): Route {
  if (url.hostname === "www.rebar.fm") {
    const target = new URL(url.toString());
    target.hostname = "rebar.fm";
    return { kind: "redirect_apex", target: target.toString() };
  }

  switch (url.pathname) {
    case "/install":
    case "/install.sh":
      return { kind: "install" };
    case "/llms.txt":
      return { kind: "llms" };
    case "/rules.md":
      return { kind: "rules" };
    case "/logo.svg":
    case "/favicon.svg":
      return { kind: "logo" };
    case "/":
      return { kind: "home" };
    default:
      return { kind: "not_found" };
  }
}

function isCliClient(userAgent: string): boolean {
  const lower = userAgent.toLowerCase();
  return (
    lower.startsWith("curl/") ||
    lower.startsWith("wget/") ||
    lower.startsWith("httpie/") ||
    lower.startsWith("libcurl/")
  );
}

function resolveRepo(env: Env): string {
  const raw = env.REBAR_REPO?.trim();
  if (raw && /^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(raw)) {
    return raw;
  }
  return DEFAULT_REPO;
}

function buildTextHome(repo: string): string {
  return [
    "Rebar — LSP, AST, persistent eval, and transactional edits for AI coding agents",
    "",
    "Install (macOS & Linux):",
    "  curl -fsSL https://rebar.fm/install | sh",
    "",
    "Verify & update:",
    "  rebar doctor",
    "  rebar update",
    "",
    `Source:    https://github.com/${repo}`,
    "Agent doc: https://rebar.fm/llms.txt",
    "Rules:     https://rebar.fm/rules.md",
    "",
  ].join("\n");
}

function buildHtmlHome(repo: string): string {
  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Rebar — Structural Rust reinforcement for AI coding agents</title>
  <meta name="description" content="Standalone Rust MCP server and multi-harness installer for Antigravity, Claude Code, Codex, and OpenCode." />
  <link rel="icon" type="image/svg+xml" href="/logo.svg" />
  <style>
    :root { color-scheme: dark; --bg: #090d16; --panel: #0f172a; --border: #1e293b; --text: #e2e8f0; --muted: #94a3b8; --accent: #f97316; }
    * { box-sizing: border-box; }
    body { margin: 0; font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; background: var(--bg); color: var(--text); line-height: 1.6; }
    main { max-width: 760px; margin: 0 auto; padding: 64px 24px 80px; }
    header { display: flex; align-items: center; gap: 18px; margin-bottom: 24px; }
    header img { width: 56px; height: 56px; flex-shrink: 0; }
    h1 { margin: 0; font-size: 2rem; letter-spacing: -0.02em; }
    .tagline { margin: 4px 0 0; color: var(--muted); font-size: 1.05rem; }
    .card { background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 18px 20px; margin: 20px 0; }
    .label { font-size: 0.78rem; text-transform: uppercase; letter-spacing: 0.08em; color: var(--muted); margin-bottom: 8px; }
    .cmd-row { display: flex; align-items: center; gap: 12px; }
    pre { margin: 0; overflow-x: auto; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 0.92rem; color: #f8fafc; flex: 1; }
    button { background: #1e293b; color: var(--text); border: 1px solid #334155; border-radius: 8px; padding: 6px 12px; font-size: 0.84rem; cursor: pointer; flex-shrink: 0; }
    button:hover { border-color: var(--accent); color: #fff; }
    .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; margin: 24px 0; }
    .tile { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 14px 16px; }
    .tile strong { display: block; margin-bottom: 4px; font-size: 0.95rem; }
    .tile span { color: var(--muted); font-size: 0.88rem; }
    .links { display: flex; flex-wrap: wrap; gap: 16px; margin-top: 28px; font-size: 0.94rem; }
    a { color: #fb923c; text-decoration: none; }
    a:hover { text-decoration: underline; }
    code { font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 0.9em; color: #cbd5e1; }
  </style>
</head>
<body>
  <main>
    <header>
      <img src="/logo.svg" alt="Rebar logo" />
      <div>
        <h1>Rebar</h1>
        <p class="tagline">LSP, AST, persistent eval, and transactional edits for AI coding agents.</p>
      </div>
    </header>

    <p>One standalone Rust binary over stdio MCP for <strong>Antigravity</strong>, <strong>Claude Code</strong>, <strong>Codex</strong>, and <strong>OpenCode</strong>. Runs 100% locally with no Bun or Node dependency to run the server.</p>

    <div class="card">
      <div class="label">Install (macOS &amp; Linux)</div>
      <div class="cmd-row">
        <pre id="install-cmd">curl -fsSL https://rebar.fm/install | sh</pre>
        <button type="button" onclick="copyText('install-cmd', this)">Copy</button>
      </div>
    </div>

    <div class="card">
      <div class="label">Or paste into your coding agent</div>
      <div class="cmd-row">
        <pre id="agent-prompt">Install Rebar by running \`curl -fsSL https://rebar.fm/install | sh\`, then run \`rebar doctor\` and report detected harnesses and healthy language servers.</pre>
        <button type="button" onclick="copyText('agent-prompt', this)">Copy</button>
      </div>
    </div>

    <div class="grid">
      <div class="tile"><strong>LSP &amp; safe renames</strong><span><code>lsp</code>, <code>lsp_rename</code> — definitions, blast-radius impact, diagnostics, coverage-guarded renames.</span></div>
      <div class="tile"><strong>AST search &amp; rewrites</strong><span><code>ast_grep</code>, <code>ast_edit</code> — syntax-aware matches and previewed call-site transforms.</span></div>
      <div class="tile"><strong>Verified block edits</strong><span><code>snapshot_read</code>, <code>block_edit</code> — folded outlines, <code>sym:</code> edits, 2-line context echoes.</span></div>
      <div class="tile"><strong>Transactional undo</strong><span><code>undo</code>, <code>rebar undo</code> — durable SHA-256 rollback without <code>git checkout</code>.</span></div>
      <div class="tile"><strong>Persistent kernels</strong><span><code>eval</code> — stateful Python &amp; JS/Bun cells with searchable <code>res_N</code> handles.</span></div>
      <div class="tile"><strong>Self-updating CLI</strong><span><code>rebar doctor</code>, <code>rebar update</code>, <code>rebar config</code>, <code>rebar stats</code>.</span></div>
    </div>

    <div class="links">
      <a href="https://github.com/${repo}">GitHub</a>
      <a href="/install">install.sh</a>
      <a href="/llms.txt">llms.txt</a>
      <a href="/rules.md">rules.md</a>
    </div>
  </main>
  <script>
    function copyText(id, btn) {
      var text = document.getElementById(id).textContent;
      navigator.clipboard.writeText(text).then(function () {
        btn.textContent = "Copied";
        setTimeout(function () { btn.textContent = "Copy"; }, 1600);
      });
    }
  </script>
</body>
</html>
`;
}

export type Fetcher = (input: string, init?: RequestInit) => Promise<Response>;

async function proxyUpstream(options: {
  readonly url: string;
  readonly contentType: string;
  readonly method: string;
  readonly validateBody?: (body: string) => boolean;
  readonly fetcher: Fetcher;
}): Promise<Response> {
  const upstream = await options.fetcher(options.url, {
    redirect: "follow",
    headers: { "User-Agent": "rebar-fm-worker/1.0" },
  });

  if (!upstream.ok) {
    return new Response(`Upstream error (${upstream.status}) fetching ${options.url}\n`, {
      status: 502,
      headers: {
        ...BASE_SECURITY_HEADERS,
        "Content-Type": "text/plain; charset=utf-8",
        "Cache-Control": "no-store",
      },
    });
  }

  const body = await upstream.text();
  if (options.validateBody && !options.validateBody(body)) {
    return new Response("Upstream returned unexpected payload\n", {
      status: 502,
      headers: {
        ...BASE_SECURITY_HEADERS,
        "Content-Type": "text/plain; charset=utf-8",
        "Cache-Control": "no-store",
      },
    });
  }

  return new Response(options.method === "HEAD" ? null : body, {
    status: 200,
    headers: {
      ...BASE_SECURITY_HEADERS,
      "Content-Type": options.contentType,
      "Cache-Control": `public, max-age=${UPSTREAM_CACHE_SECONDS}`,
    },
  });
}

export async function handleRequest(
  request: Request,
  env: Env,
  fetcher: Fetcher = (input, init) => fetch(input, init),
): Promise<Response> {
  if (request.method !== "GET" && request.method !== "HEAD") {
    return new Response("Method Not Allowed\n", {
      status: 405,
      headers: {
        ...BASE_SECURITY_HEADERS,
        Allow: "GET, HEAD",
        "Content-Type": "text/plain; charset=utf-8",
      },
    });
  }

  const url = new URL(request.url);
  const route = resolveRoute(url);
  const repo = resolveRepo(env);

  switch (route.kind) {
    case "redirect_apex":
      return Response.redirect(route.target, 301);

    case "install":
      return proxyUpstream({
        url: `https://raw.githubusercontent.com/${repo}/main/scripts/install.sh`,
        contentType: "text/plain; charset=utf-8",
        method: request.method,
        validateBody: (text) => text.startsWith("#!/bin/sh\n"),
        fetcher,
      });

    case "llms":
      return proxyUpstream({
        url: `https://raw.githubusercontent.com/${repo}/main/README.md`,
        contentType: "text/markdown; charset=utf-8",
        method: request.method,
        fetcher,
      });

    case "rules":
      return proxyUpstream({
        url: `https://raw.githubusercontent.com/${repo}/main/rules/rebar.md`,
        contentType: "text/markdown; charset=utf-8",
        method: request.method,
        fetcher,
      });

    case "logo":
      return new Response(request.method === "HEAD" ? null : LOGO_SVG, {
        status: 200,
        headers: {
          ...BASE_SECURITY_HEADERS,
          "Content-Type": "image/svg+xml; charset=utf-8",
          "Cache-Control": "public, max-age=86400",
        },
      });

    case "home": {
      const userAgent = request.headers.get("User-Agent") ?? "";
      if (isCliClient(userAgent)) {
        return new Response(request.method === "HEAD" ? null : buildTextHome(repo), {
          status: 200,
          headers: {
            ...BASE_SECURITY_HEADERS,
            "Content-Type": "text/plain; charset=utf-8",
            "Cache-Control": "public, max-age=300",
          },
        });
      }
      return new Response(request.method === "HEAD" ? null : buildHtmlHome(repo), {
        status: 200,
        headers: {
          ...BASE_SECURITY_HEADERS,
          "Content-Type": "text/html; charset=utf-8",
          "Cache-Control": "public, max-age=300",
        },
      });
    }

    case "not_found":
      return new Response("Not Found\n", {
        status: 404,
        headers: {
          ...BASE_SECURITY_HEADERS,
          "Content-Type": "text/plain; charset=utf-8",
        },
      });

    default: {
      const _exhaustive: never = route;
      return _exhaustive;
    }
  }
}

export default {
  fetch(request: Request, env: Env): Promise<Response> {
    return handleRequest(request, env);
  },
};
