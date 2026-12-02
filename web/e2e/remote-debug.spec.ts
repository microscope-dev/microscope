import { expect, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { expectAccessible, skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

test("a machine that has not opted in says remote debugging is off", async ({ page, auth }) => {
  const { agent, machine } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    const section = page.getByRole("region", { name: "Remote debugging" });
    await expect(section).toContainText("Off. remote debugging is off on this machine");
    await expect(section.getByRole("button", { name: "Start remote debug" })).toHaveCount(0);
    await expectAccessible(page);
  } finally {
    await agent.stop();
  }
});

test("an opted-in machine says it is ready", async ({ page, auth }) => {
  const { agent, machine } = await fleetOfOne(page, auth, { MICROSCOPE_DEBUG_ALLOW: "true" });
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    await expect(page.getByRole("region", { name: "Remote debugging" })).toContainText("Ready:");
  } finally {
    await agent.stop();
  }
});
