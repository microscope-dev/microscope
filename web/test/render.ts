import { type JSX, render as solidRender } from "@solidjs/web";
import axe from "axe-core";
import { flush } from "solid-js";
import { expect } from "vitest";

const mounted = new Set<() => void>();

/** Mounts a component into the page and flushes, so the DOM is current when it returns. */
export function render(ui: () => JSX.Element): HTMLElement {
  const container = document.createElement("div");
  document.body.append(container);
  const dispose = solidRender(ui, container);
  flush();
  mounted.add(() => {
    dispose();
    container.remove();
  });
  return container;
}

export function cleanup(): void {
  for (const unmount of mounted) {
    unmount();
  }
  mounted.clear();
}

/** Runs a state change and flushes Solid's queue. */
export function act(fn: () => void): void {
  fn();
  flush();
}

/** Jumps finite CSS transitions to their end, so computed colors are the settled ones. */
export function settleTransitions(): void {
  for (const animation of document.getAnimations()) {
    if (animation.effect?.getComputedTiming().iterations !== Infinity) {
      animation.finish();
    }
  }
}

/** Fails on any WCAG 2.1 A or AA violation axe finds in the whole document. */
export async function expectAccessible(): Promise<void> {
  settleTransitions();
  const results = await axe.run(document, {
    runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
  });
  const found = results.violations.map(
    (violation) =>
      `${violation.id}: ${violation.help}\n${violation.nodes.map((node) => `  ${node.html}`).join("\n")}`,
  );
  expect(found).toEqual([]);
}
