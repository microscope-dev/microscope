import axe from "axe-core";
import { expect, test } from "vitest";

import { EnrollCommand } from "../src/machines/NewKey";
import { render } from "./render";

test("the enroll command is read as its text, not renamed", async () => {
  const container = render(() => (
    <EnrollCommand
      minted={{ id: 1, name: "prod", org: null, enrollUrl: "https://mse_abc@example.test" }}
    />
  ));
  // A code element may not be named, so axe only flags a label on it for review.
  const results = await axe.run(container, {
    runOnly: { type: "rule", values: ["aria-prohibited-attr"] },
  });
  expect([...results.violations, ...results.incomplete].map((each) => each.id)).toEqual([]);
  expect(container.querySelector("code")?.textContent).toBe(
    "MICROSCOPE_ENROLL='https://mse_abc@example.test' microscope agent run",
  );
});
