import { bindings, defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "rebar-fm",
    entrypoint: "./src/index.ts",
    compatibilityDate: "2026-11-01",
    workersDev: true,
    domains: ["rebar.fm", "www.rebar.fm"],
    env: {
      REBAR_REPO: bindings.text("jonpage0/rebar"),
    },
  },
});
