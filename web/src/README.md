# Adding a product

Each product under `/app` (Debugger, Dashboards, Machines, etc.) is a
module. The shell never names a product, so a new one needs no edits to the shell or to other
products.

1. Make a folder, such as `mock/`, with a `product.ts` that exports a `Product`
   (see `product.ts`):

   ```ts
   export const mockProduct: Product = {
     id: "mock",
     label: "Mock",
     base: "/app/mock",
     nav: { in: "cloud", icon: "Live" }, // or "everywhere" to show it under `microscope web` too
     cloudOnly: true, // or a pattern for just the pages that need services
     workspaces: [/^\/app\/mock\/explore$/u],
     routes: () => import("./routes"),
   };
   ```

   Keep `product.ts` small and import nothing heavy from it: it loads with the shell, while
   `routes.tsx` and the pages load only when someone opens the product.

2. Write `routes.tsx` exporting `routes`, with paths relative to `base` and pages through
   `lazy()`. Unknown paths under `base` show Page not found.

3. Add the module to `products.ts`. The list
   is checked at start: ids and bases must be unique and must not overlap.

4. List each page in `e2e/audit-pages.ts`, so the viewport audit (`e2e/audit.spec.ts`) checks
   it at desktop, tablet, and phone in light and dark. `test/audit-pages.test.ts` fails until
   every route has an entry.

The sidebar and Ctrl+K "Go to" come from `label` and `nav`. Icons live in `home/SymbolIcon.tsx`.

## Workspaces

Declare panes once with `definePanes({ product: mockProduct }, [...])` from `dock/Dock.tsx`,
and pass that registry to `createDock` with a `context` the panes render with. A dock can only
show panes from its registry, its presets may only use them, and its layout is stored under the
product's id. Put its menus in its toolbar with `WorkspaceMenus` from `shell/WorkspaceMenus.tsx`;
Ctrl+K lists what is in them.

## Shared parts

Use `<Visualization />` (`dashboards/Visualization.tsx` backed by `visualize/`) and the page frame `Page` from `ui/PageFrame.tsx`. It draws the title,
the way back up, and tabs, and starts every page at the same edge. Pass `width="form"` for settings. Dashboards are ordinary pages, not dock
workspaces. Use `links.ts` to open a live dashboard with `dashboardAt({ org, project, service,
machine, environment })`. The org, project and machine are numeric IDs; service and environment
are names. Omit the org for a personal fleet. Use `dashboardPage(id, org)` for a starter or saved
board, `sessionPage(id)` for an investigation and `capturePage(id)` for an uploaded capture.

`test/product.test.tsx` plugs a mock product into the real app and is a working example.

## Show times

`time/` holds the time picker, its parser, and the choice of local time or UTC. Format times with
`clock`, `stamp` or `exact` from `time/zone.ts` so they follow that choice.

Wrap a page in `EditorTime` from `dashboards/editor/time.ts` to show its time range in the panel
editor. The editor runs its query again when the page's time changes.

## Iterate on the debugger

Start a session with `microscope debug --web --no-open PROGRAM` and open the link it prints, which
sets the cookie. Then run `MICROSCOPE_SESSION_URL=http://127.0.0.1:7341 just web dev 127.0.0.1` and
open `http://127.0.0.1:3000/app/debug/s/local`. Vite reloads UI changes and the session keeps going.

## Iterate on dashboards

Run `just up` in the sibling `services` checkout, then `just checkout-example` in `microscope`.
Open the printed Service health link and sign in with the development seed. Each invocation makes a
fresh organization and records the Python workload through a real agent. Vite reloads UI changes.
After editing services, run `just build` there and send `kill -HUP PID` to the printed supervisor
PID to keep the same recording. Use loopback or HTTPS on a trusted private network so the browser
can open a local visualizer directory.

For a quick check, run `just web test dashboard` or `just web e2e dashboards.spec.ts`.
To compare the two readers, run `target/debug/microscope run -o /tmp/checkout -- python3 -B
tests/fixtures/telemetry/python/checkout.py`, then `target/debug/microscope web --run /tmp/checkout`.
Expect four logs (two linked) and four spans over 400 ms. CPU samples overlap
the request; the trace ID does not identify their cause.

## Chart goldens

The `matches the … golden` tests in `test/*.test.tsx` compare canvases with the PNGs in
`test/__screenshots__`, drawn in Chromium at a device pixel ratio of 1 with the bundled fonts.
They and the goldens in `e2e/visualizers.spec.ts` always use the Instrument theme, so a new default
theme does not change them.
After a deliberate change to how a chart draws, run
`cd web && ./node_modules/.bin/vitest run --project browser -u -t golden`, look at every PNG
that changed, and commit them with the change.

## Adding a theme or font

A theme is one block in `styles/themes.css` and one line in `appearance/library.ts`. Copy a block,
change its `--t-*` colors, and pick it in Account under Appearance, or with Theme and fonts in the
settings menu of `microscope web`. `styles/semantic.css` works out every other token, so components
need no changes. `just web test themes` fails if text is hard to read or if errors look
too much like other data, with the pair of colors to fix.

A font is its faces and a rule in `styles/fonts.css`, and a line in `appearance/library.ts`.

`DEFAULT_THEME` in `appearance/library.ts` is what people see until they pick a theme. The server
keeps the ids people picked and does not know the list.
