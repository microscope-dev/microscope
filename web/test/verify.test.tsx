import { flush } from "solid-js";
import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { asVerified, VerifyDialog } from "../src/account/Verify";
import { ApiError } from "../src/api";
import { Dismissed, FormError, useAction } from "../src/auth/forms";
import { cleanup, render } from "./render";

const notVerified = () => new ApiError(403, "POST /x: 403", "confirm it is you first");

/** Answers POST /api/users/me/verify: 204 for the right password, 403 for any other. */
function fakeVerify(password: string) {
  return vi.spyOn(window, "fetch").mockImplementation((_url, init) => {
    const sent = JSON.parse(String(init?.body)) as { password: string };
    return Promise.resolve(
      sent.password === password
        ? new Response(null, { status: 204 })
        : Response.json({ error: "password is wrong" }, { status: 403 }),
    );
  });
}

const settle = async () => {
  await vi.waitFor(() => {
    flush();
  });
};

afterEach(() => {
  vi.restoreAllMocks();
});

describe("asVerified", () => {
  test("asks for the password once services wants it, then runs the change again", async () => {
    const verify = fakeVerify("right");
    render(() => <VerifyDialog />);
    let calls = 0;
    const change = asVerified(() => {
      calls += 1;
      return calls === 1 ? Promise.reject(notVerified()) : Promise.resolve("changed");
    });

    const dialog = page.getByRole("dialog", { name: "Confirm it is you" });
    await expect.element(dialog).toBeVisible();
    await userEvent.fill(page.getByLabelText("Password", { exact: true }), "wrong");
    await userEvent.click(page.getByRole("button", { name: "Confirm" }));
    await expect.element(dialog.getByRole("alert")).toHaveTextContent("Password is wrong.");
    expect(calls).toBe(1);

    await userEvent.fill(page.getByLabelText("Password", { exact: true }), "right");
    await userEvent.click(page.getByRole("button", { name: "Confirm" }));
    await expect(change).resolves.toBe("changed");
    expect(calls).toBe(2);
    expect(verify).toHaveBeenCalledTimes(2);
    await expect.element(dialog).not.toBeInTheDocument();
  });

  test("other errors pass straight through without a dialog", async () => {
    render(() => <VerifyDialog />);
    const refused = new ApiError(409, "DELETE /x: 409", "this is the only way to sign in");
    await expect(asVerified(() => Promise.reject(refused))).rejects.toBe(refused);
    await settle();
    expect(document.querySelector("dialog[open]")).toBeNull();
  });

  test("closing the dialog cancels quietly: the form shows no error", async () => {
    render(() => {
      const action = useAction(async () => {
        await asVerified(() => Promise.reject(notVerified()));
      });
      return (
        <>
          <button type="button" onClick={() => void action.start()}>
            Change
          </button>
          <FormError error={action.error()} />
          <VerifyDialog />
        </>
      );
    });
    await userEvent.click(page.getByRole("button", { name: "Change" }));
    await expect.element(page.getByRole("dialog")).toBeVisible();
    await userEvent.click(page.getByRole("button", { name: "Close" }));
    await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
    await settle();
    expect(document.querySelector("[role=alert]")?.textContent).toBe("");
  });

  test("a second change that asks while one waits cancels the first, so neither hangs", async () => {
    fakeVerify("right");
    render(() => <VerifyDialog />);
    let second = 0;
    const first = asVerified(() => Promise.reject(notVerified()));
    await expect.element(page.getByRole("dialog")).toBeVisible();
    const later = asVerified(() => {
      second += 1;
      return second === 1 ? Promise.reject(notVerified()) : Promise.resolve("second");
    });
    await expect(first).rejects.toBeInstanceOf(Dismissed);

    await userEvent.fill(page.getByLabelText("Password", { exact: true }), "right");
    await userEvent.click(page.getByRole("button", { name: "Confirm" }));
    await expect(later).resolves.toBe("second");
  });

  test("leaving the page cancels the waiting change and leaves no dialog behind", async () => {
    render(() => <VerifyDialog />);
    const waiting = asVerified(() => Promise.reject(notVerified()));
    await expect.element(page.getByRole("dialog")).toBeVisible();
    cleanup();
    await expect(waiting).rejects.toBeInstanceOf(Dismissed);

    render(() => <VerifyDialog />);
    await settle();
    expect(document.querySelector("dialog[open]")).toBeNull();
  });
});
