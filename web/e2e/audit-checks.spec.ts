import { expect, test } from "@playwright/test";

import { keyboardProblems, layoutProblems, themedProblems } from "./audit";

/** The audit's own checks, on small pages made to break them one way each. */

test("a control past the edge of a hidden-overflow box is cut off, but not in a scroller", async ({
  page,
}) => {
  for (const overflow of ["hidden", "clip", "auto"]) {
    await page.setContent(
      `<div style="overflow-x: ${overflow}"><button style="margin-left: 110vw">Cut</button></div>`,
    );
    const cut = (await layoutProblems(page, false)).filter((each) => each.includes("spans"));
    expect(cut, overflow).toHaveLength(overflow === "auto" ? 0 : 1);
  }
});

test("Tab that cannot leave the last control is a trap", async ({ page }) => {
  for (const trap of [false, true]) {
    await page.setContent(`
      <button>First</button>
      <input aria-label="Last">
      <script>
        document.querySelector("input").addEventListener("keydown", (event) => {
          if (${trap} && event.key === "Tab") event.preventDefault();
        });
      </script>`);
    const problems = await keyboardProblems(page);
    expect(problems).toEqual(trap ? ['Tab cannot leave <input "Last">'] : []);
  }
});

test("a focus ring missing in one theme only is caught in that theme", async ({ page }) => {
  await page.setContent(`
    <html lang="en"><head><title>Rings</title><style>
      @media (prefers-color-scheme: light) { button:focus-visible { outline: none; } }
    </style></head><body><main><button>Go</button></main></body></html>`);
  const rings = (await themedProblems(page, false)).filter((each) => each.includes("focus"));
  expect(rings).toEqual(['light: <button "Go"> shows no focus indicator']);
});
