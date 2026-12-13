import { describe, expect, test } from "bun:test";
import { type Fetcher, handleRequest } from "./index";

function makeFakeFetch(responses: Record<string, Response>): Fetcher {
  return async (url: string) => {
    const match = responses[url];
    if (!match) {
      return new Response("not found", { status: 404 });
    }
    return match.clone();
  };
}

describe("rebar.fm worker", () => {
  test("redirects www.rebar.fm to apex preserving path and query", async () => {
    const res = await handleRequest(
      new Request("https://www.rebar.fm/install?foo=1"),
      {},
      makeFakeFetch({}),
    );
    expect(res.status).toBe(301);
    expect(res.headers.get("Location")).toBe("https://rebar.fm/install?foo=1");
  });

  test("serves validated install.sh on /install and /install.sh", async () => {
    const script = "#!/bin/sh\nset -eu\necho hello\n";
    const fakeFetch = makeFakeFetch({
      "https://raw.githubusercontent.com/jonpage0/rebar/main/scripts/install.sh": new Response(
        script,
        { status: 200 },
      ),
    });

    for (const path of ["/install", "/install.sh"]) {
      const res = await handleRequest(new Request(`https://rebar.fm${path}`), {}, fakeFetch);
      expect(res.status).toBe(200);
      expect(res.headers.get("Content-Type")).toBe("text/plain; charset=utf-8");
      expect(await res.text()).toBe(script);
    }
  });

  test("fails closed with 502 if upstream /install returns HTML instead of #!/bin/sh", async () => {
    const fakeFetch = makeFakeFetch({
      "https://raw.githubusercontent.com/jonpage0/rebar/main/scripts/install.sh": new Response(
        "<html><body>Rate limited</body></html>",
        { status: 200 },
      ),
    });

    const res = await handleRequest(new Request("https://rebar.fm/install"), {}, fakeFetch);
    expect(res.status).toBe(502);
  });

  test("serves plain-text quickstart for curl and HTML page for browsers on /", async () => {
    const curlRes = await handleRequest(
      new Request("https://rebar.fm/", { headers: { "User-Agent": "curl/8.7.1" } }),
      {},
      makeFakeFetch({}),
    );
    expect(curlRes.status).toBe(200);
    expect(curlRes.headers.get("Content-Type")).toBe("text/plain; charset=utf-8");
    expect(await curlRes.text()).toContain("curl -fsSL https://rebar.fm/install | sh");

    const browserRes = await handleRequest(
      new Request("https://rebar.fm/", { headers: { "User-Agent": "Mozilla/5.0" } }),
      {},
      makeFakeFetch({}),
    );
    expect(browserRes.status).toBe(200);
    expect(browserRes.headers.get("Content-Type")).toBe("text/html; charset=utf-8");
    expect(await browserRes.text()).toContain("curl -fsSL https://rebar.fm/install | sh");
  });

  test("serves llms.txt, rules.md, logo.svg, 404, and 405", async () => {
    const fakeFetch = makeFakeFetch({
      "https://raw.githubusercontent.com/jonpage0/rebar/main/README.md": new Response("# Rebar\n", {
        status: 200,
      }),
      "https://raw.githubusercontent.com/jonpage0/rebar/main/rules/rebar.md": new Response(
        "## Coding with rebar\n",
        { status: 200 },
      ),
    });

    const llms = await handleRequest(new Request("https://rebar.fm/llms.txt"), {}, fakeFetch);
    expect(llms.status).toBe(200);
    expect(llms.headers.get("Content-Type")).toBe("text/markdown; charset=utf-8");
    expect(await llms.text()).toContain("# Rebar");

    const rules = await handleRequest(new Request("https://rebar.fm/rules.md"), {}, fakeFetch);
    expect(rules.status).toBe(200);
    expect(await rules.text()).toContain("Coding with rebar");

    const logo = await handleRequest(new Request("https://rebar.fm/logo.svg"), {}, fakeFetch);
    expect(logo.status).toBe(200);
    expect(logo.headers.get("Content-Type")).toBe("image/svg+xml; charset=utf-8");

    const missing = await handleRequest(new Request("https://rebar.fm/nope"), {}, fakeFetch);
    expect(missing.status).toBe(404);

    const post = await handleRequest(
      new Request("https://rebar.fm/install", { method: "POST" }),
      {},
      fakeFetch,
    );
    expect(post.status).toBe(405);
  });
});
