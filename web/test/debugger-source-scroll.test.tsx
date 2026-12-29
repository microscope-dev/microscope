import { expect, test } from "vitest";

import { createSourceEditor } from "../src/debugger/source/codemirror";

test("source scrolls to a line only when it is off screen, or in another file", async () => {
  const host = document.createElement("div");
  host.style.height = "300px";
  document.body.append(host);
  let toggled = 0;
  const editor = createSourceEditor(host, {
    label: "Source",
    onToggle: (line) => {
      toggled = line;
    },
    onCursor: () => {},
  });
  const text = Array.from({ length: 500 }, (_, line) => `line ${line + 1}`).join("\n");
  const reveal = async (line: number) => {
    editor.reveal(line);
    // CodeMirror scrolls when it next measures, in a frame.
    for (let frame = 0; frame < 2; frame += 1) {
      await new Promise((done) => {
        requestAnimationFrame(done);
      });
    }
    return host.querySelector(".cm-scroller")?.scrollTop ?? 0;
  };
  try {
    editor.setText(text, "/a.rs");
    const placed = await reveal(200);
    expect(placed).toBeGreaterThan(0);
    expect(await reveal(201)).toBe(placed);
    expect(await reveal(204)).toBe(placed);
    const textArea = host.querySelector<HTMLElement>(".cm-content");
    textArea?.focus();
    textArea?.dispatchEvent(new KeyboardEvent("keydown", { key: "F9", bubbles: true }));
    expect(toggled).toBe(204);
    const moved = await reveal(240);
    expect(moved).toBeGreaterThan(placed);

    editor.setText(text, "/b.rs");
    expect(await reveal(238)).not.toBe(moved);
  } finally {
    editor.destroy();
    host.remove();
  }
});
