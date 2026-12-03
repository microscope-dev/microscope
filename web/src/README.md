# Adding a product

Each product under `/app` (Debugger, Profiler, Machines, and later Metrics, Logs, Traces) is a
module. The shell never names a product, so a new one needs no edits to the shell or to other
products.

1. Make a folder, such as `metrics/`, with a `product.ts` that exports a `Product`
   (see `product.ts`):

   ```ts
   export const metricsProduct: Product = {
     id: "metrics",
     label: "Metrics",
     base: "/app/metrics",
     nav: "cloud", // or "everywhere" to show it under `microscope web` too
     cloudOnly: true, // or a pattern for just the pages that need services
     workspaces: [/^\/app\/metrics\/explore$/u],
     routes: () => import("./routes"),
   };
   ```

   Keep `product.ts` small and import nothing heavy from it: it loads with the shell, while
   `routes.tsx` and the pages load only when someone opens the product.

2. Write `routes.tsx` exporting `routes`, with paths relative to `base` and pages through
   `lazy()`. Unknown paths under `base` show Page not found.

3. Add the module to `products.ts`, replacing its placeholder in `pages/upcoming.tsx`. The list
   is checked at start: ids and bases must be unique and must not overlap.

4. List each page in `e2e/audit-pages.ts`, so the viewport audit (`e2e/audit.spec.ts`) checks
   it at desktop, tablet, and phone in light and dark. `test/audit-pages.test.ts` fails until
   every route has an entry.

The top bar, phone drawer, and Ctrl+K "Go to" come from `label` and `nav`.

## Workspaces

Declare panes once with `definePanes({ product: metricsProduct }, [...])` from `dock/Dock.tsx`,
and pass that registry to `createDock` with a `context` the panes render with. A dock can only
show panes from its registry, its presets may only use them, and its layout is stored under the
product's id. Give the workspace its menus with `useWorkspaceChrome` from `shell/chrome.ts`;
they show in the top bar, the drawer, and Ctrl+K.

## Shared parts

Use the fleet scope (`fleet/scope.ts`, `fleet/ScopeBar.tsx`) for org, time range, and filters,
the charts in `charts/`, and the page frame `AppPage`. Link into other products with `links.ts`,
such as `profilerAt({ range, filter, fn })` to open the Profiler at a spike.

`test/product.test.tsx` plugs a mock product into the real app and is a working example.

## Chart goldens

The `matches the … golden` tests in `test/*.test.tsx` compare canvases with the PNGs in
`test/__screenshots__`, drawn in Chromium at a device pixel ratio of 1 with the bundled fonts.
After a deliberate change to how a chart draws, run
`cd web && ./node_modules/.bin/vitest run --project browser -u -t golden`, look at every PNG
that changed, and commit them with the change.
