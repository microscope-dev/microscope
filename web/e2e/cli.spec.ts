import { spawn } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { createInterface } from "node:readline";

import { type APIRequestContext, request } from "@playwright/test";

import { type AuthApp, codeIn, expect, signedIn, test } from "./accounts";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  microscopeBinary,
  skipServices,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

/** The environment for one CLI run: its own credentials file and no inherited server or token. */
function cliEnv(credentials: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...process.env, MICROSCOPE_CREDENTIALS_FILE: credentials };
  delete env.MICROSCOPE_SERVER;
  delete env.MICROSCOPE_TOKEN;
  return env;
}

function run(args: string[], env: NodeJS.ProcessEnv): Promise<{ code: number; out: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(microscopeBinary, args, { env, stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    child.stdout.on("data", (chunk: Buffer) => {
      out += chunk.toString();
    });
    child.stderr.on("data", (chunk: Buffer) => {
      out += chunk.toString();
    });
    child.on("error", reject);
    child.on("exit", (code) => resolve({ code: code ?? -1, out }));
  });
}

/**
 * Runs the real `microscope auth login` and resolves with what it printed for the browser once it
 * has, plus a promise for its exit.
 */
async function startLogin(app: AuthApp, env: NodeJS.ProcessEnv) {
  const child = spawn(microscopeBinary, ["auth", "login", "--server", app.origin, "--no-browser"], {
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const log: string[] = [];
  const exited = new Promise<number>((resolve) => {
    child.on("exit", (code) => resolve(code ?? -1));
  });
  createInterface({ input: child.stdout }).on("line", (line) => log.push(line));
  const printed = await new Promise<{ url: string; code: string }>((resolve, reject) => {
    let url = "";
    createInterface({ input: child.stderr }).on("line", (line) => {
      log.push(line);
      if (line.startsWith("  http")) {
        url = line.trim();
      } else if (line.startsWith("Confirmation code: ")) {
        resolve({ url, code: line.slice("Confirmation code: ".length).trim() });
      }
    });
    child.on("exit", (code) =>
      reject(new Error(`microscope auth login exited with ${code}: ${log}`)),
    );
    child.on("error", reject);
  });
  return { ...printed, exited, log, kill: () => child.kill("SIGKILL") };
}

async function withCredentials<T>(body: (file: string) => Promise<T>): Promise<T> {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-cli-e2e-"));
  try {
    return await body(path.join(dir, "credentials.json"));
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

/**
 * What services says to the CLI token alone. services prefers a session cookie over a bearer
 * token, so this asks from a context with no cookies, as the CLI does.
 */
async function cliWhoami(app: AuthApp, token: string): Promise<number> {
  const bare: APIRequestContext = await request.newContext();
  try {
    const answer = await bare.get(`${app.origin}/api/cli/whoami`, {
      headers: { Authorization: `Bearer ${token}` },
    });
    return answer.status();
  } finally {
    await bare.dispose();
  }
}

test("microscope auth login is approved in the browser, then revoked from account settings", async ({
  page,
  auth,
}) => {
  const who = await signedIn(page, auth);
  await withCredentials(async (file) => {
    const env = cliEnv(file);
    const login = await startLogin(auth, env);
    try {
      expect(login.url).toBe(`${auth.origin}/app/cli-login?code=${login.code}`);
      await page.goto(login.url);
      await expect(page.getByRole("heading", { name: "Approve CLI login" })).toBeVisible();
      await expect(page.getByLabel("Confirmation code")).toHaveText(login.code);
      await expectAccessible(page);
      await page.getByRole("button", { name: "Approve" }).click();
      await expect(page.getByText("Your terminal is signed in")).toBeVisible();
      expect(await login.exited, login.log.join("\n")).toBe(0);
    } finally {
      login.kill();
    }

    const status = await run(["auth", "status"], env);
    expect(status.code, status.out).toBe(0);
    expect(status.out).toContain(`${who.username} <${who.email}> (${auth.origin})`);

    const { token } = JSON.parse(await readFile(file, "utf8")) as { token: string };
    expect(await cliWhoami(auth, token)).toBe(200);

    await page.goto(`${auth.origin}/app/account/sessions`);
    const rows = page.getByRole("list", { name: "CLI tokens" }).getByRole("listitem");
    await expect(rows).toHaveCount(1);
    await expectAccessible(page);
    await rows.getByRole("button", { name: /^Revoke/u }).click();
    await expect(page.getByText("No CLI logins")).toBeVisible();
    expect(await cliWhoami(auth, token)).toBe(401);
  });
});

test("a code that was already used or never existed is refused", async ({ page, auth }) => {
  await signedIn(page, auth);
  const start = await page.request.post(`${auth.origin}/api/cli/login/start`, {
    data: { label: "e2e" },
  });
  const { verify_url: url } = (await start.json()) as { verify_url: string };
  await page.goto(url);
  await page.getByRole("button", { name: "Approve" }).click();
  await expect(page.getByText("Your terminal is signed in")).toBeVisible();

  await page.goto(url);
  await page.getByRole("button", { name: "Approve" }).click();
  await expect(page.getByRole("alert")).toContainText("Login code is invalid, already used");

  // A different code can be typed instead.
  await page.getByRole("button", { name: "Type a different code" }).click();
  await page.getByLabel("Code from your terminal", { exact: true }).fill("nope");
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("alert")).toHaveText("Codes look like ABCD-1234.");
  // Copied from a terminal, with the spaces around it.
  await page.getByLabel("Code from your terminal", { exact: true }).fill("  zzzz-zzzz ");
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByLabel("Confirmation code")).toHaveText("ZZZZ-ZZZZ");
  await page.getByRole("button", { name: "Approve" }).click();
  await expect(page.getByRole("alert")).toContainText("Login code is invalid");
});

test("a token list that fails to reload after a revoke says so", async ({ page, auth }) => {
  await signedIn(page, auth);
  const start = await page.request.post(`${auth.origin}/api/cli/login/start`, {
    data: { label: "e2e" },
  });
  const started = (await start.json()) as { poll_token: string; user_code: string };
  await page.request.post(`${auth.origin}/api/cli/login/approve`, {
    data: { user_code: started.user_code },
  });
  await page.request.post(`${auth.origin}/api/cli/login/poll`, {
    data: { poll_token: started.poll_token },
  });

  await page.goto(`${auth.origin}/app/account/sessions`);
  const rows = page.getByRole("list", { name: "CLI tokens" }).getByRole("listitem");
  await expect(rows).toHaveCount(1);
  await page.route("**/api/cli/tokens", (route) =>
    route.request().method() === "GET"
      ? route.fulfill({ status: 500, json: { error: "internal error" } })
      : route.fallback(),
  );
  await rows.getByRole("button", { name: /^Revoke/u }).click();
  await expect(page.getByRole("alert")).toContainText("Could not reload your CLI tokens");
  await page.unroute("**/api/cli/tokens");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("No CLI logins")).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test("signed out, the approval page signs in and comes back with the code", async ({
  page,
  auth,
}) => {
  await page.goto(`${auth.origin}/app/cli-login?code=ABCD-2345`);
  await page.getByRole("link", { name: "Sign in", exact: true }).last().click();
  await expect(page).toHaveURL(
    `${auth.origin}/app/login?next=${encodeURIComponent("/app/cli-login?code=ABCD-2345")}`,
  );
});

test("signing out everywhere ends other sessions and revokes CLI tokens", async ({
  page,
  browser,
  auth,
}) => {
  const who = await signedIn(page, auth);
  const other = await browser.newContext();
  const otherPage = await other.newPage();
  // A second browser signs in as the same person.
  const login = await otherPage.request.post(`${auth.origin}/api/login`, {
    data: { username_or_email: who.username, password: who.password },
  });
  expect(login.status()).toBe(202);
  const { challenge } = (await login.json()) as { challenge: string };
  const code = codeIn(await auth.mail.next(who.email, /login code/u));
  expect(
    (
      await otherPage.request.post(`${auth.origin}/api/login/code`, { data: { challenge, code } })
    ).status(),
  ).toBe(200);

  const start = await page.request.post(`${auth.origin}/api/cli/login/start`, {
    data: { label: "e2e" },
  });
  const started = (await start.json()) as { poll_token: string; user_code: string };
  await page.request.post(`${auth.origin}/api/cli/login/approve`, {
    data: { user_code: started.user_code },
  });
  const polled = await page.request.post(`${auth.origin}/api/cli/login/poll`, {
    data: { poll_token: started.poll_token },
  });
  const { token } = (await polled.json()) as { token: string };
  expect(await cliWhoami(auth, token)).toBe(200);

  await page.goto(`${auth.origin}/app/account`);
  await expect(page.getByRole("region", { name: "Profile" }).getByText(who.email)).toBeVisible();
  await page.goto(`${auth.origin}/app/account/sessions`);
  await page.getByRole("button", { name: "Sign out everywhere" }).click();
  const dialog = page.getByRole("dialog", { name: "Sign out everywhere?" });
  await expectAccessible(page);
  await dialog.getByRole("button", { name: "Sign out everywhere" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/login`);

  expect((await page.request.get(`${auth.origin}/api/users/me`)).status()).toBe(401);
  expect((await otherPage.request.get(`${auth.origin}/api/users/me`)).status()).toBe(401);
  expect(await cliWhoami(auth, token)).toBe(401);
  await other.close();
});

test("preferences change the theme, density, and profiler units, and survive a reload", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/account`);
  const html = page.locator("html");

  const theme = page.getByRole("combobox", { name: "Theme" });
  const density = page.getByRole("combobox", { name: "Density" });
  const units = page.getByRole("combobox", { name: "Show weights as" });

  await theme.selectOption("dark");
  await expect(html).toHaveAttribute("data-theme", "dark");
  await expect(page.getByRole("status")).toContainText("Saved");
  await expectAccessible(page);
  await density.selectOption("comfortable");
  await expect(html).toHaveAttribute("data-density", "comfortable");
  await units.selectOption("samples");
  await expect(page.getByRole("status")).toContainText("Saved");

  await page.reload();
  await expect(html).toHaveAttribute("data-theme", "dark");
  await expect(html).toHaveAttribute("data-density", "comfortable");
  await expect(theme).toHaveValue("dark");
  await expect(units).toHaveValue("samples");

  await theme.selectOption("system");
  await expect(html).not.toHaveAttribute("data-theme");
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: account pages and CLI approval fit and pass axe`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    await signedIn(page, auth);
    for (const at of [
      "/app/account",
      "/app/account/sessions",
      "/app/cli-login?code=ABCD-2345",
      "/app/cli-login",
    ]) {
      await page.goto(`${auth.origin}${at}`);
      await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
      await expect(page.getByText(/^Loading/u)).toHaveCount(0);
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);
    }
  });
}
