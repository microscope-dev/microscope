import { afterEach, expect, test, vi } from "vitest";

import { keepInView } from "../src/debugger/panes/keepInView";

let stop = () => {};

afterEach(() => {
  stop();
  document.body.replaceChildren();
});

/** A short scroller holding a card and, below it, the one to keep in view. */
function build() {
  const scroller = document.createElement("div");
  scroller.style.cssText = "height: 200px; overflow: auto";
  const [above, card] = [document.createElement("div"), document.createElement("div")];
  above.style.height = "30px";
  card.style.height = "80px";
  scroller.append(above, card);
  document.body.append(scroller);
  const inView = () => {
    const [box, frame] = [card.getBoundingClientRect(), scroller.getBoundingClientRect()];
    return box.top >= frame.top && box.bottom <= frame.bottom;
  };
  return { above, card, inView };
}

const frames = async (count: number) => {
  for (let i = 0; i < count; i += 1) {
    await new Promise(requestAnimationFrame);
  }
};

test("something above that grows does not push it out of view, however often", async () => {
  const { above, card, inView } = build();
  stop = keepInView(card);
  for (const height of ["400px", "900px"]) {
    above.style.height = height;
    expect(inView()).toBe(false);
    await expect.poll(inView).toBe(true);
  }
});

test("it comes fully into view when it grows itself", async () => {
  const { above, card, inView } = build();
  above.style.height = "110px";
  stop = keepInView(card);
  await frames(2);
  card.style.height = "180px";
  await expect.poll(inView).toBe(true);
});

test("one too tall to fit shows its start and settles", async () => {
  const { above, card } = build();
  above.style.height = "400px";
  card.style.height = "500px";
  stop = keepInView(card);
  await frames(4);
  const scroller = card.parentElement as HTMLElement;
  expect(scroller.scrollTop).toBe(400);
  const scrolled = vi.spyOn(card, "scrollIntoView");
  await frames(4);
  expect(scrolled).not.toHaveBeenCalled();
});

test.each([
  ["a click", new PointerEvent("pointerdown", { bubbles: true })],
  ["the wheel", new WheelEvent("wheel", { bubbles: true })],
  ["a key", new KeyboardEvent("keydown", { key: "PageUp", bubbles: true })],
])("%s hands scrolling back to the person", async (_, event) => {
  const { above, card, inView } = build();
  stop = keepInView(card);
  await frames(2);
  document.body.dispatchEvent(event);
  above.style.height = "400px";
  await frames(4);
  expect(inView()).toBe(false);
});
