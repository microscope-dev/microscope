import { always, eventually, now } from "@antithesishq/bombadil";
import { isAction } from "@antithesishq/bombadil/actions";
import { actions, extract, getFingerprint, weighted } from "@antithesishq/bombadil/browser";
import {
  clicks,
  inputs,
  navigation,
  scroll,
  waitOnce,
} from "@antithesishq/bombadil/browser/defaults/actions";
import { noResourceLeak } from "@antithesishq/bombadil/browser/extras/resources";

export {
  noConsoleErrors,
  noHttpErrorCodes,
  noUncaughtExceptions,
  noUnhandledPromiseRejections,
} from "@antithesishq/bombadil/browser/defaults/properties";

const currentPath = extract((state) => state.window.location.pathname);

const horizontalOverflow = extract((state) => {
  const doc = state.document;
  const width = state.window.innerWidth;
  if (doc.documentElement.scrollWidth > width + 1) {
    return `documentElement ${doc.documentElement.scrollWidth}px > ${width}px`;
  }
  const main = doc.querySelector("main");
  if (main && main.scrollWidth > main.clientWidth + 1) {
    return `main ${main.scrollWidth}px > ${main.clientWidth}px`;
  }
  return null;
});

/** Mirrors e2e/audit.ts across arbitrary interactions and viewport resizes. */
export const noHorizontalOverflow = always(() => horizontalOverflow.current === null);

const offscreenOverlay = extract((state) => {
  const width = state.window.innerWidth;
  const height = state.window.innerHeight;
  for (const el of state.document.querySelectorAll('[role="menu"], [role="dialog"]')) {
    if (!el.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
      continue;
    }
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) {
      continue;
    }
    if (r.left < -2 || r.top < -2 || r.right > width + 2 || r.bottom > height + 2) {
      const role = el.getAttribute("role") ?? el.tagName;
      const label = el.getAttribute("aria-label") ?? "";
      return `${role} "${label}" rect=(${Math.round(r.left)},${Math.round(r.top)}..${Math.round(r.right)},${Math.round(r.bottom)}) viewport=${width}x${height}`;
    }
  }
  return null;
});

/** Open menus and dialogs must stay inside the viewport, even after resizes or clicks. */
export const noOffscreenOverlay = always(() => offscreenOverlay.current === null);

const brokenText = extract((state) => {
  const pattern = /\b(NaN|undefined|Infinity)\b|\[object Object\]/u;
  const selectors =
    "button, th, td, h1, h2, h3, output, [role='status'], [role='gridcell'], [role='treeitem'], [role='tab'], [role='menuitem']";
  for (const el of state.document.querySelectorAll(selectors)) {
    if (el.closest("code, pre, .cm-content")) {
      continue;
    }
    if (!el.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
      continue;
    }
    const text = (el.textContent ?? "").trim();
    if (pattern.test(text)) {
      return `${el.tagName.toLowerCase()}: "${text.slice(0, 80)}"`;
    }
  }
  return null;
});

/** UI controls, tables, and status readouts must never render NaN, undefined, or [object Object]. */
export const noBrokenText = always(() => brokenText.current === null);

const duplicateIds = extract((state) => {
  const seen = new Set<string>();
  const dupes: string[] = [];
  for (const el of state.document.querySelectorAll("[id]")) {
    const id = el.id;
    if (!id) {
      continue;
    }
    if (seen.has(id)) {
      dupes.push(id);
      if (dupes.length >= 3) {
        break;
      }
    } else {
      seen.add(id);
    }
  }
  return dupes;
});

/** Duplicate DOM ids break ARIA aria-controls/aria-labelledby and focus management. */
export const noDuplicateIds = always(() => duplicateIds.current.length === 0);

/** Redrawing a dashboard must not leave keyboard focus pointing at a missing row. */
const validVisualizationFocus = extract((state) => {
  for (const box of state.document.querySelectorAll(
    '[role="listbox"][aria-activedescendant^="visualization-option-"]',
  )) {
    const row = box.querySelector('[role="option"]');
    if (!row) return false;
    const position = Number(row.getAttribute("aria-posinset"));
    const count = Number(row.getAttribute("aria-setsize"));
    if (
      box.getAttribute("aria-activedescendant") !== row.id ||
      !(position >= 1 && position <= count)
    ) {
      return false;
    }
  }
  return true;
});

export const visualizationFocusInBounds = always(() => validVisualizationFocus.current);

const busyCount = extract((state) => state.document.querySelectorAll('[aria-busy="true"]').length);

/** Loading indicators and busy panes must settle within 5 seconds. */
export const loadingSettles = always(
  now(() => busyCount.current > 0).implies(
    eventually(() => busyCount.current === 0).within(5, "seconds"),
  ),
);

export const noEventListenerLeak = noResourceLeak({
  metric: "js_event_listeners",
  growthLimit: 2000,
  windowMillis: 30_000,
});

const visibleCanvases = extract((state) => {
  const result = [];
  for (const canvas of state.document.querySelectorAll("canvas")) {
    if (!canvas.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
      continue;
    }
    const rect = canvas.getBoundingClientRect();
    if (rect.width >= 20 && rect.height >= 20) {
      result.push({
        fingerprint: getFingerprint(canvas),
        left: Math.round(rect.left + 4),
        right: Math.round(rect.right - 4),
        top: Math.round(rect.top + 4),
        bottom: Math.round(rect.bottom - 4),
      });
    }
  }
  return result;
});

const visibleSeparators = extract((state) => {
  const result = [];
  for (const sep of state.document.querySelectorAll('[role="separator"]')) {
    if (!sep.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
      continue;
    }
    const rect = sep.getBoundingClientRect();
    if (rect.width < 1 || rect.height < 1) {
      continue;
    }
    const vertical =
      sep.getAttribute("aria-orientation") === "vertical" || rect.height > rect.width;
    result.push({
      cx: Math.round(rect.left + rect.width / 2),
      cy: Math.round(rect.top + rect.height / 2),
      vertical,
      vw: state.window.innerWidth,
      vh: state.window.innerHeight,
    });
  }
  return result;
});

const canvasClicks = actions(() =>
  visibleCanvases.current.map((c) => ({
    Click: {
      fingerprint: c.fingerprint,
      point: {
        x: [c.left, c.right] as [number, number],
        y: [c.top, c.bottom] as [number, number],
      },
    },
  })),
);

const canvasDoubleClicks = actions(() =>
  visibleCanvases.current.map((c) => ({
    DoubleClick: {
      fingerprint: c.fingerprint,
      point: {
        x: [c.left, c.right] as [number, number],
        y: [c.top, c.bottom] as [number, number],
      },
    },
  })),
);

const canvasDrags = actions(() =>
  visibleCanvases.current.flatMap((c) => {
    const midY = Math.round((c.top + c.bottom) / 2);
    const span = c.right - c.left;
    if (span < 30) {
      return [];
    }
    const x1 = Math.round(c.left + span * 0.2);
    const x2 = Math.round(c.left + span * 0.8);
    return [
      {
        MouseDrag: {
          from: { x: x1, y: midY },
          to: { x: x2, y: midY },
          steps: [4, 10] as [number, number],
          delayMillis: [5, 20] as [number, number],
        },
      },
      {
        MouseDrag: {
          from: { x: x2, y: midY },
          to: { x: x1, y: midY },
          steps: [4, 10] as [number, number],
          delayMillis: [5, 20] as [number, number],
        },
      },
    ];
  }),
);

const separatorDrags = actions(() =>
  visibleSeparators.current.flatMap((s) => {
    if (s.vertical) {
      const leftTarget = Math.max(20, s.cx - Math.round(s.vw * 0.35));
      const rightTarget = Math.min(s.vw - 20, s.cx + Math.round(s.vw * 0.35));
      return [
        {
          MouseDrag: {
            from: { x: s.cx, y: s.cy },
            to: { x: leftTarget, y: s.cy },
            steps: [4, 8] as [number, number],
            delayMillis: [5, 15] as [number, number],
          },
        },
        {
          MouseDrag: {
            from: { x: s.cx, y: s.cy },
            to: { x: rightTarget, y: s.cy },
            steps: [4, 8] as [number, number],
            delayMillis: [5, 15] as [number, number],
          },
        },
      ];
    }
    const upTarget = Math.max(60, s.cy - Math.round(s.vh * 0.35));
    const downTarget = Math.min(s.vh - 20, s.cy + Math.round(s.vh * 0.35));
    return [
      {
        MouseDrag: {
          from: { x: s.cx, y: s.cy },
          to: { x: s.cx, y: upTarget },
          steps: [4, 8] as [number, number],
          delayMillis: [5, 15] as [number, number],
        },
      },
      {
        MouseDrag: {
          from: { x: s.cx, y: s.cy },
          to: { x: s.cx, y: downTarget },
          steps: [4, 8] as [number, number],
          delayMillis: [5, 15] as [number, number],
        },
      },
    ];
  }),
);

const viewportResizes = actions(() => [
  { SetViewport: { width: 375, height: 667 } },
  { SetViewport: { width: 520, height: 700 } },
  { SetViewport: { width: 768, height: 1024 } },
  { SetViewport: { width: 1024, height: 768 } },
  { SetViewport: { width: 1440, height: 900 } },
]);

/** Escape, Tab, Enter, End, Home, arrow keys, and debugger F5/F10/F11. */
const KEY_CODES = [27, 9, 13, 35, 36, 37, 38, 39, 40, 116, 121, 122] as const;

const keyboardActions = actions(() => KEY_CODES.map((code) => ({ PressKey: { code } })));

/**
 * Avoid ptrace-attaching to arbitrary host processes (which can freeze Chrome or Bombadil),
 * launching arbitrary binaries from /app/debug/start, or signing out of a cloud session.
 */
const safeClicks = clicks.filter((action) => {
  if (!isAction(action, "Click")) {
    return true;
  }
  const text = (action.Click.fingerprint.textContent ?? "").trim();
  if (/sign out|delete account|delete organization/iu.test(text)) {
    return false;
  }
  if (currentPath.current !== "/app/debug/start") {
    return true;
  }
  return text !== "Attach to a process" && text !== "Attach" && text !== "Launch";
});

export const allActions = weighted([
  [10, safeClicks],
  [4, inputs],
  [3, scroll],
  [3, canvasClicks],
  [2, canvasDrags],
  [1, canvasDoubleClicks],
  [2, separatorDrags],
  [2, viewportResizes],
  [2, keyboardActions],
  [1, navigation],
  [1, waitOnce],
]);
