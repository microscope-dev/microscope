import type { Page } from "@playwright/test";

import { axeProblems } from "./support";

/**
 * Layout and keyboard checks for the viewport audit. Each returns the problems it found as
 * short descriptions, so one failure lists everything wrong on the page at once.
 */

/** What can take a pointer or a keypress, by markup. */
const INTERACTIVE = [
  "a[href]",
  "button",
  "input:not([type=hidden])",
  "select",
  "textarea",
  "summary",
  "[tabindex]",
  ...["button", "link", "tab", "menuitem", "menuitemradio", "menuitemcheckbox", "option"].map(
    (role) => `[role=${role}]`,
  ),
  ...["checkbox", "radio", "switch", "treeitem", "slider", "separator"].map(
    (role) => `[role=${role}]`,
  ),
].join(",");

/** Labeled controls whose text must fit. */
const LABELED =
  "button, a, summary, label, h1, h2, th, td, [role=tab], [role=menuitem], [role=option], [role=gridcell]";

/**
 * Overflow, clipped labels, and (on touch viewports) WCAG 2.5.8 target sizes: at least 24×24
 * CSS px, unless the target is an inline link or nothing else sits within its 24px circle.
 */
export function layoutProblems(page: Page, touch: boolean): Promise<string[]> {
  return page.evaluate(
    ({ interactive, labeled, touch: onTouch }) => {
      const problems: string[] = [];
      const name = (el: Element) => {
        const label =
          el.getAttribute("aria-label") ?? (el as HTMLElement).innerText?.trim().slice(0, 40) ?? "";
        return `<${el.tagName.toLowerCase()}${label ? ` "${label}"` : ""}>`;
      };
      const shown = (el: Element) => {
        const rect = el.getBoundingClientRect();
        // A screen-reader-only label is a clipped 1px box.
        return (
          rect.width > 1 &&
          rect.height > 1 &&
          el.checkVisibility({ opacityProperty: true, visibilityProperty: true }) &&
          !el.closest("[aria-hidden=true], [inert], .visually-hidden")
        );
      };

      const width = window.innerWidth;
      if (document.documentElement.scrollWidth > width) {
        problems.push(`page is ${document.documentElement.scrollWidth}px wide in ${width}px`);
      }
      // App pages scroll inside <main>, so the page itself never grows; <main> must not either.
      const main = document.querySelector("main");
      if (main && main.scrollWidth > main.clientWidth + 1) {
        problems.push(`main scrolls sideways: ${main.scrollWidth}px in ${main.clientWidth}px`);
      }
      // Something past the edge that no scroll container holds is cut off, even when the page
      // itself hides its overflow.
      // Only a scroll container lets someone reach what is past its edge; hidden or clip
      // overflow cuts it off for good.
      const clipsX = (el: Element) => ["auto", "scroll"].includes(getComputedStyle(el).overflowX);
      for (const el of document.body.querySelectorAll("*")) {
        const rect = el.getBoundingClientRect();
        if ((rect.right <= width + 1 && rect.left >= -1) || !shown(el)) {
          continue;
        }
        let parent = el.parentElement;
        while (parent && parent !== document.body && !clipsX(parent)) {
          parent = parent.parentElement;
        }
        if (!parent || parent === document.body) {
          problems.push(`${name(el)} spans ${Math.round(rect.left)}–${Math.round(rect.right)}px`);
        }
      }

      for (const el of document.querySelectorAll<HTMLElement>(labeled)) {
        const style = getComputedStyle(el);
        if (
          !shown(el) ||
          style.display === "inline" ||
          el.querySelector("canvas, svg:only-child")
        ) {
          continue;
        }
        // End-aligned text overflows to the left, outside scrollWidth, so measure the text too.
        let left = Infinity;
        let right = -Infinity;
        const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        for (let node = walker.nextNode(); node; node = walker.nextNode()) {
          if (node.parentElement && shown(node.parentElement) && node.textContent?.trim()) {
            const range = document.createRange();
            range.selectNodeContents(node);
            const box = range.getBoundingClientRect();
            left = Math.min(left, box.left);
            right = Math.max(right, box.right);
          }
        }
        const text = right - left;
        // clientWidth rounds, and a label a fraction of a pixel too wide already gets an ellipsis.
        const px = (value: string) => Number(value.replace("px", "")) || 0;
        const inner =
          el.getBoundingClientRect().width -
          px(style.paddingLeft) -
          px(style.paddingRight) -
          px(style.borderLeftWidth) -
          px(style.borderRightWidth);
        const clips = style.overflowX !== "visible";
        const wide = Math.max(
          el.scrollWidth - el.clientWidth - 1,
          text - inner - (clips ? 0.05 : 1),
        );
        const tall = style.overflowY !== "visible" && el.scrollHeight > el.clientHeight + 1;
        if (wide > 0 || tall) {
          problems.push(
            `${name(el)} clips its text (${wide.toFixed(1)}px too wide${tall ? ", tall" : ""})`,
          );
        }
      }

      if (!onTouch) {
        return problems;
      }
      const targets = [...document.querySelectorAll<HTMLElement>(interactive)].filter(
        (el) =>
          shown(el) &&
          !(el as HTMLButtonElement).disabled &&
          // A focus target such as <main tabindex=-1> is not something to press.
          !(el.getAttribute("tabindex") === "-1" && !el.matches("[role], a, button, input")),
      );
      // A checkbox's label takes the tap too, so the larger of the two is the target.
      const boxOf = (el: HTMLElement) => {
        let box = el.getBoundingClientRect();
        for (const label of (el as HTMLInputElement).labels ?? []) {
          const around = label.getBoundingClientRect();
          if (around.width * around.height > box.width * box.height) {
            box = around;
          }
        }
        return box;
      };
      const boxes = targets.map((el) => boxOf(el));
      const small = (box: DOMRect) => box.width < 23.5 || box.height < 23.5;
      const center = (box: DOMRect) => [box.left + box.width / 2, box.top + box.height / 2];
      targets.forEach((el, at) => {
        const box = boxes[at];
        if (!box || !small(box) || getComputedStyle(el).display === "inline") {
          return;
        }
        const [x = 0, y = 0] = center(box);
        const crowded = boxes.some((other, index) => {
          const them = targets[index];
          if (index === at || !them || them.contains(el) || el.contains(them)) {
            return false;
          }
          if (small(other)) {
            const [ox = 0, oy = 0] = center(other);
            return Math.hypot(ox - x, oy - y) < 24;
          }
          const dx = Math.max(other.left - x, 0, x - other.right);
          const dy = Math.max(other.top - y, 0, y - other.bottom);
          return Math.hypot(dx, dy) < 12;
        });
        if (crowded) {
          problems.push(
            `${name(el)} is a ${Math.round(box.width)}×${Math.round(box.height)} target`,
          );
        }
      });
      return problems;
    },
    { interactive: INTERACTIVE, labeled: LABELED, touch },
  );
}

interface KeyboardAudit {
  /** The tab stops when the walk began, one per radio group. */
  stops: Element[];
  reached: Set<Element>;
  focused: Map<Element, string>;
  look: (el: Element) => string;
  hidden: Set<string>;
  /** Whether focus moved since the walk ended. */
  left: boolean;
  /** The last Tab keydown, to see afterwards whether the page cancelled it. */
  tab: KeyboardEvent | null;
}

const keyboardAudit = (page: Page) =>
  page.evaluate(() => {
    const audit = (window as unknown as { keyboardAudit: KeyboardAudit }).keyboardAudit;
    return audit.stops.filter((el) => el.isConnected && !audit.reached.has(el)).length;
  });

/**
 * Tabs through the whole page and reports any tab stop the walk never reached (a trap, or one
 * Tab skips), focus landing somewhere invisible, and any control that looks the same focused
 * as not. Controls a live page redraws mid-walk are new elements, so only the ones there at
 * the start count.
 */
export async function keyboardProblems(page: Page): Promise<string[]> {
  // Start from the top: blur() alone leaves Firefox's starting point at an autofocused field.
  // Once a walk tabs past the last control, Firefox keeps focus in its own UI, and only a
  // click brings it back to the page.
  await page.evaluate(() => {
    const start = document.createElement("span");
    start.dataset.auditStart = "";
    start.tabIndex = -1;
    Object.assign(start.style, {
      position: "fixed",
      left: "0",
      top: "0",
      width: "2px",
      height: "2px",
      zIndex: "2147483647",
    });
    document.body.prepend(start);
  });
  await page.locator("[data-audit-start]").click();
  const count = await page.evaluate(() => {
    // The ring can sit on a wrapper, as with an editor or a :focus-within box.
    const look = (el: Element): string =>
      [el, el.parentElement, el.parentElement?.parentElement]
        .map((each) => (each ? lookOf(each) : ""))
        .join("/");
    const lookOf = (el: Element) => {
      const style = getComputedStyle(el);
      return [
        style.outlineStyle === "none" ? "none" : `${style.outlineStyle} ${style.outlineWidth}`,
        style.outlineColor,
        style.boxShadow,
        style.backgroundColor,
        style.borderColor,
        style.opacity,
        style.textDecorationLine,
      ].join("|");
    };
    const radios = new Set<string>();
    const stops = [
      ...document.querySelectorAll<HTMLElement>(
        "a[href], button, input:not([type=hidden]), select, textarea, summary, [tabindex], [contenteditable=true]",
      ),
    ].filter((el) => {
      if (
        el.tabIndex < 0 ||
        (el as HTMLButtonElement).disabled ||
        el.closest("[inert]") ||
        !el.checkVisibility({ visibilityProperty: true }) ||
        el.getBoundingClientRect().width === 0
      ) {
        return false;
      }
      // A radio group is one tab stop: the checked radio, or the first.
      if (el instanceof HTMLInputElement && el.type === "radio" && el.name) {
        const group = document.querySelectorAll<HTMLInputElement>(
          `input[type=radio][name="${CSS.escape(el.name)}"]`,
        );
        const stop = [...group].find((each) => each.checked) ?? group[0];
        if (radios.has(el.name) || stop !== el) {
          return false;
        }
        radios.add(el.name);
      }
      return true;
    });
    const audit: KeyboardAudit = {
      stops,
      reached: new Set(),
      focused: new Map(),
      look,
      hidden: new Set(),
      left: false,
      tab: null,
    };
    (window as unknown as { keyboardAudit: KeyboardAudit }).keyboardAudit = audit;
    document.addEventListener("focusout", () => {
      audit.left = true;
    });
    window.addEventListener(
      "keydown",
      (event) => {
        if (event.key === "Tab") {
          audit.tab = event;
        }
      },
      { capture: true },
    );
    document.addEventListener("focusin", (event) => {
      const el = event.target as Element;
      audit.reached.add(el);
      audit.focused.set(el, look(el));
      const rect = el.getBoundingClientRect();
      if (rect.width === 0 || rect.height === 0 || !el.checkVisibility()) {
        audit.hidden.add(`<${el.tagName.toLowerCase()} ${el.getAttribute("aria-label") ?? ""}>`);
      }
    });
    document.querySelector("[data-audit-start]")?.remove();
    audit.reached.clear();
    audit.focused.clear();
    audit.hidden.clear();
    return stops.length;
  });

  // One press per stop goes round once; stop early once every stop has had focus.
  for (let pressed = 0; pressed < count + 4;) {
    const batch = Math.min(20, count + 4 - pressed);
    for (let at = 0; at < batch; at += 1) {
      await page.keyboard.press("Tab");
    }
    pressed += batch;
    if ((await keyboardAudit(page)) === 0) {
      break;
    }
  }

  // Every stop having had focus does not prove Tab can leave the last one; press once more.
  // Past the last control Firefox leaves activeElement be, so focus staying put is not enough.
  const stuck = await page.evaluateHandle(() => {
    const audit = (window as unknown as { keyboardAudit: KeyboardAudit }).keyboardAudit;
    audit.left = false;
    audit.tab = null;
    return document.activeElement;
  });
  await page.keyboard.press("Tab");
  const trapped = await page.evaluateHandle((el) => {
    const audit = (window as unknown as { keyboardAudit: KeyboardAudit }).keyboardAudit;
    // A trap cancels the Tab, or sends focus straight back.
    const held = audit.tab?.defaultPrevented === true || audit.left;
    return el && el !== document.body && held && el.contains(document.activeElement) ? el : null;
  }, stuck);

  return page.evaluate((trap) => {
    const audit = (window as unknown as { keyboardAudit: KeyboardAudit }).keyboardAudit;
    const name = (el: Element) => {
      const label =
        el.getAttribute("aria-label") ??
        (el as HTMLInputElement).labels?.[0]?.innerText ??
        (el as HTMLElement).innerText;
      return `<${el.tagName.toLowerCase()} "${label.trim().slice(0, 40)}">`;
    };
    const problems = audit.stops
      .filter((el) => el.isConnected && !audit.reached.has(el))
      .map((el) => `Tab never reaches ${name(el)}`);
    if (trap) {
      problems.push(`Tab cannot leave ${name(trap)}`);
    }
    for (const label of audit.hidden) {
      problems.push(`focus lands on invisible ${label}`);
    }
    // Compare each control's focused look with how it looks once nothing has focus.
    (document.activeElement as HTMLElement | null)?.blur();
    for (const [el, focused] of audit.focused) {
      if (el.isConnected && audit.look(el) === focused) {
        problems.push(`${name(el)} shows no focus indicator`);
      }
    }
    return problems;
  }, trapped);
}

export type Theme = "light" | "dark";

/**
 * Every check in light and then dark, each problem prefixed with its theme. `each` runs once
 * per theme after the checks, such as to take a screenshot.
 */
export async function themedProblems(
  page: Page,
  touch: boolean,
  each: (theme: Theme) => Promise<void> = async () => {},
): Promise<string[]> {
  const problems: string[] = [];
  for (const theme of ["light", "dark"] as const) {
    await page.emulateMedia({ colorScheme: theme });
    const found = [
      // Only contrast depends on the theme, so dark reruns just that.
      ...(await axeProblems(page, theme === "dark" ? ["color-contrast"] : undefined)),
      ...(await layoutProblems(page, touch)),
    ];
    await each(theme);
    // Run the Tab walk once per route on desktop light rather than repeating across every
    // viewport and theme.
    if (!touch && theme === "light") {
      found.push(...(await keyboardProblems(page)));
    }
    problems.push(...found.map((problem) => `${theme}: ${problem}`));
  }
  return problems;
}
