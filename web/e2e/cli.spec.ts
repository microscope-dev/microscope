import { spawn } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { createInterface } from "node:readline";

import { type APIRequestContext, request } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { microscopeBinary, skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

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
    await rows.getByRole("button", { name: /^Revoke/u }).click();
    await expect(page.getByText("No CLI logins")).toBeVisible();
    expect(await cliWhoami(auth, token)).toBe(401);
  });
});

test("an invalid CLI code is refused inline", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/cli-login`);
  await page.getByLabel("Code from your terminal", { exact: true }).fill("nope");
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("alert")).toHaveText("Codes look like ABCD-1234.");
  await page.getByLabel("Code from your terminal", { exact: true }).fill("ZZZZ-ZZZZ");
  await page.getByRole("button", { name: "Continue" }).click();
  await page.getByRole("button", { name: "Approve" }).click();
  await expect(page.getByRole("alert")).toContainText("Login code is invalid");
});

test("account preferences persist and sign out everywhere ends the session", async ({
  page,
  auth,
}) => {
  const who = await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/account`);
  await expect(page.getByRole("region", { name: "Profile" }).getByText(who.email)).toBeVisible();

  const theme = page.getByRole("combobox", { name: "Theme" });
  await theme.selectOption("dark");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await expect(page.getByRole("status")).toContainText("Saved");
  await page.reload();
  await expect(theme).toHaveValue("dark");

  await page.goto(`${auth.origin}/app/account/sessions`);
  await page.getByRole("button", { name: "Sign out everywhere" }).click();
  await page
    .getByRole("dialog", { name: "Sign out everywhere?" })
    .getByRole("button", { name: "Sign out everywhere" })
    .click();
  await expect(page).toHaveURL(`${auth.origin}/app/login`);
  expect((await page.request.get(`${auth.origin}/api/users/me`)).status()).toBe(401);
});
