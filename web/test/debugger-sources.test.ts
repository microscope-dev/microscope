import { describe, expect, test } from "vitest";

import {
  labelSources,
  mergeLoadedSource,
  parseLoadedSources,
  sortSources,
} from "../src/debugger/sources";

describe("debugger source picker ordering and labels", () => {
  test("lists program scripts first, then native sources, then node_modules, then runtime", () => {
    const parsed = parseLoadedSources({
      sources: [
        {
          name: "mod.rs",
          path: "/build/node/deps/v8/src/mod.rs",
          origin: "runtime",
          presentationHint: "deemphasize",
        },
        {
          name: "index.js",
          path: "/app/node_modules/fastify/index.js",
          origin: "node_modules",
          presentationHint: "deemphasize",
        },
        {
          name: "native.cc",
          path: "/app/native/native.cc",
        },
        {
          name: "orders.cjs",
          path: "/app/routes/orders.cjs",
          origin: "script",
          presentationHint: "normal",
        },
        {
          name: "server.cjs",
          path: "/app/server.cjs",
          origin: "script",
          presentationHint: "normal",
        },
      ],
    });

    expect(parsed.map((each) => each.path)).toEqual([
      "/app/routes/orders.cjs",
      "/app/server.cjs",
      "/app/native/native.cc",
      "/app/node_modules/fastify/index.js",
      "/build/node/deps/v8/src/mod.rs",
    ]);
    expect(parsed.filter((each) => !each.deemphasized)).toHaveLength(3);
  });

  test("merges loadedSource new, changed, and removed events in sorted order", () => {
    let list = parseLoadedSources({
      sources: [
        {
          name: "api.cc",
          path: "/build/node/deps/v8/src/api.cc",
          origin: "runtime",
          presentationHint: "deemphasize",
        },
      ],
    });
    list = mergeLoadedSource(list, "new", {
      name: "server.cjs",
      path: "/app/server.cjs",
      origin: "script",
      presentationHint: "normal",
    });
    expect(list.map((each) => each.path)).toEqual([
      "/app/server.cjs",
      "/build/node/deps/v8/src/api.cc",
    ]);

    list = mergeLoadedSource(list, "new", {
      name: "orders.cjs",
      path: "/app/routes/orders.cjs",
      origin: "script",
      presentationHint: "normal",
    });
    expect(list.map((each) => each.path)).toEqual([
      "/app/routes/orders.cjs",
      "/app/server.cjs",
      "/build/node/deps/v8/src/api.cc",
    ]);

    list = mergeLoadedSource(list, "removed", { path: "/app/routes/orders.cjs" });
    expect(list.map((each) => each.path)).toEqual([
      "/app/server.cjs",
      "/build/node/deps/v8/src/api.cc",
    ]);
  });

  test("shows relative folder paths and disambiguates duplicate basenames like mod.rs", () => {
    const sources = sortSources(
      parseLoadedSources({
        sources: [
          {
            name: "server.cjs",
            path: "/app/server.cjs",
            origin: "script",
            presentationHint: "normal",
          },
          {
            name: "orders.cjs",
            path: "/app/routes/orders.cjs",
            origin: "script",
            presentationHint: "normal",
          },
          {
            name: "mod.rs",
            path: "/build/node/deps/v8/src/mod.rs",
            origin: "runtime",
            presentationHint: "deemphasize",
          },
          {
            name: "mod.rs",
            path: "/build/node/deps/uv/src/mod.rs",
            origin: "runtime",
            presentationHint: "deemphasize",
          },
        ],
      }),
    );

    const program = sources.filter((each) => !each.deemphasized);
    expect(labelSources(program, program).map((each) => each.label)).toEqual([
      "routes/orders.cjs",
      "server.cjs",
    ]);

    // When runtime sources are toggled on, duplicate `src/mod.rs` entries widen to include v8/uv.
    expect(labelSources(sources, program).map((each) => each.label)).toEqual([
      "routes/orders.cjs",
      "server.cjs",
      "uv/src/mod.rs",
      "v8/src/mod.rs",
    ]);
  });

  test("keeps clean basenames when all program sources live in the same directory", () => {
    const sources = parseLoadedSources({
      sources: [
        { name: "basic.c", path: "/build/tests/fixtures/c/basic.c" },
        { name: "returns.c", path: "/build/tests/fixtures/c/returns.c" },
      ],
    });
    expect(labelSources(sources, sources).map((each) => each.label)).toEqual([
      "basic.c",
      "returns.c",
    ]);
  });
});
