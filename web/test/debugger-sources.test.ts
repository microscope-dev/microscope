import { describe, expect, test } from "vitest";

import {
  labelSources,
  mergeLoadedSources,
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

  test("replaying a launch snapshot leaves the explorer unchanged", () => {
    const sources = Array.from({ length: 500 }, (_, i) => ({ path: `/app/lib${i}.rs` }));
    const current = parseLoadedSources({ sources });
    const replay = sources.map((source) => ({ reason: "new", source }));
    expect(
      mergeLoadedSources(current, [
        ...replay,
        { reason: "removed", source: { path: "/missing" } },
        { reason: "changed", source: {} },
      ]),
    ).toBe(current);
  });

  test("applies a burst in order and sorts the resulting scripts, native and runtime files", () => {
    const runtime = {
      path: "/build/node/deps/v8/src/api.cc",
      origin: "runtime",
      presentationHint: "deemphasize",
    };
    const server = { path: "/app/server.cjs", origin: "script" };
    const orders = { path: "/app/routes/orders.cjs", origin: "script" };
    const current = parseLoadedSources({ sources: [runtime, { path: "/app/native.cc" }] });
    const list = mergeLoadedSources(current, [
      { reason: "new", source: server },
      { reason: "new", source: orders },
      { reason: "changed", source: { ...server, name: "renamed.cjs" } },
      { reason: "removed", source: orders },
      { reason: "new", source: orders },
    ]);
    expect(list.map((each) => each.name)).toEqual([
      "orders.cjs",
      "renamed.cjs",
      "native.cc",
      "api.cc",
    ]);
    const removed = mergeLoadedSources(list, [{ reason: "removed", source: orders }]);
    expect(removed.map((each) => each.path)).toEqual([server.path, "/app/native.cc", runtime.path]);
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
