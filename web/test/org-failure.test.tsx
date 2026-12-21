import { createSignal, Show } from "solid-js";
import { expect, test } from "vitest";
import { page } from "vitest/browser";

import { ApiError } from "../src/api";
import { OrgFailure } from "../src/machines/parts";
import { act, render } from "./render";

test("why an organization did not load follows the error", async () => {
  const [error, setError] = createSignal<unknown>(new ApiError(500, "boom"));
  render(() => (
    <Show when={{ error: error() }}>
      {(failed) => (
        <OrgFailure error={failed().error}>
          <a href="/app/machines/keys">See your own keys</a>
        </OrgFailure>
      )}
    </Show>
  ));
  await expect.element(page.getByText("Could not load the organization")).toBeVisible();
  act(() => setError(new ApiError(404, "no such organization")));
  await expect.element(page.getByText("You are not in this organization")).toBeVisible();
  await expect.element(page.getByRole("link", { name: "See your own keys" })).toBeVisible();
  await expect.element(page.getByText("Could not load the organization")).not.toBeInTheDocument();
});
