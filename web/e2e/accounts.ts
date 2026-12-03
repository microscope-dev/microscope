import { type ChildProcess, spawn } from "node:child_process";
import { createHmac, randomBytes } from "node:crypto";
import { createServer, type IncomingMessage, request as forward, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import * as path from "node:path";
import { createInterface } from "node:readline";

import type { Page } from "@playwright/test";

import { type App, cloudApp, expect, servicesBinary, test as cloudTest, unique } from "./support";

/** An email services sent through the fake Postmark. */
export interface Mail {
  to: string;
  subject: string;
  text: string;
}

/** Every email services sent. Tests take the ones meant for them by address. */
export class Outbox {
  readonly #unread: Mail[] = [];
  readonly #waiting: { to: string; subject: RegExp; resolve: (mail: Mail) => void }[] = [];

  add(mail: Mail): void {
    const at = this.#waiting.findIndex(
      (each) => each.to === mail.to && each.subject.test(mail.subject),
    );
    const waiter = this.#waiting[at];
    if (waiter) {
      this.#waiting.splice(at, 1);
      waiter.resolve(mail);
    } else {
      this.#unread.push(mail);
    }
  }

  /** The next email to an address with a matching subject, once it arrives. */
  next(to: string, subject: RegExp): Promise<Mail> {
    const at = this.#unread.findIndex((mail) => mail.to === to && subject.test(mail.subject));
    const found = this.#unread[at];
    if (found) {
      this.#unread.splice(at, 1);
      return Promise.resolve(found);
    }
    return new Promise((resolve) => {
      this.#waiting.push({ to, subject, resolve });
    });
  }
}

/** The one link in an email. */
export function linkIn(mail: Mail): string {
  const links = mail.text.match(/https?:\/\/\S+/gu) ?? [];
  expect(links, mail.text).toHaveLength(1);
  return links[0] ?? "";
}

/** The 6-digit login code in an email. */
export function codeIn(mail: Mail): string {
  const code = /^(\d{6})$/mu.exec(mail.text)?.[1];
  expect(code, mail.text).toBeDefined();
  return code ?? "";
}

async function body(request: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const chunk of request) {
    chunks.push(chunk as Buffer);
  }
  return JSON.parse(Buffer.concat(chunks).toString("utf8")) as unknown;
}

async function listen(server: Server): Promise<number> {
  await new Promise<void>((done) => {
    server.listen(0, "127.0.0.1", done);
  });
  return (server.address() as AddressInfo).port;
}

function close(server: Server): Promise<void> {
  return new Promise((done) => {
    server.close(() => done());
    server.closeAllConnections();
  });
}

const KMS_KEY = "projects/e2e/locations/local/keyRings/e2e/cryptoKeys/totp";

/**
 * Stands in for Postmark and Google Cloud KMS, so services sends real email and keeps real TOTP
 * secrets. The "encryption" prefixes the context, so a secret sealed for one account does not
 * open for another, which is all services relies on.
 */
async function startFakes(outbox: Outbox): Promise<{ args: string[]; stop(): Promise<void> }> {
  const server = createServer(async (request, response) => {
    const reply = (status: number, value: unknown) => {
      response.writeHead(status, { "Content-Type": "application/json" });
      response.end(JSON.stringify(value));
    };
    const url = request.url ?? "/";
    if (request.method === "POST" && url === "/email") {
      const mail = (await body(request)) as { To: string; Subject: string; TextBody: string };
      outbox.add({ to: mail.To, subject: mail.Subject, text: mail.TextBody });
      reply(200, { ErrorCode: 0, Message: "OK", MessageID: randomBytes(8).toString("hex") });
    } else if (url.endsWith("/service-accounts/default/token")) {
      reply(200, { access_token: "e2e", expires_in: 3600 });
    } else if (url === `/v1/${KMS_KEY}:encrypt`) {
      const sealing = (await body(request)) as {
        plaintext: string;
        additionalAuthenticatedData: string;
      };
      const context = Buffer.from(sealing.additionalAuthenticatedData, "base64");
      const plain = Buffer.from(sealing.plaintext, "base64");
      reply(200, {
        name: `${KMS_KEY}/cryptoKeyVersions/1`,
        ciphertext: Buffer.concat([context, plain]).toString("base64"),
      });
    } else if (url === `/v1/${KMS_KEY}:decrypt`) {
      const opening = (await body(request)) as {
        ciphertext: string;
        additionalAuthenticatedData: string;
      };
      const context = Buffer.from(opening.additionalAuthenticatedData, "base64");
      const sealed = Buffer.from(opening.ciphertext, "base64");
      if (sealed.subarray(0, context.length).equals(context)) {
        reply(200, { plaintext: sealed.subarray(context.length).toString("base64") });
      } else {
        reply(400, { error: "wrong context" });
      }
    } else {
      reply(404, { error: `no fake for ${url}` });
    }
  });
  const fakes = `http://127.0.0.1:${await listen(server)}/`;
  return {
    args: [
      "--postmark-server-token",
      "e2e",
      "--postmark-api-url",
      fakes,
      "--email-from",
      "Microscope <noreply@example.test>",
      "--totp-kms-key",
      KMS_KEY,
      "--totp-kms-api-url",
      fakes,
      "--totp-metadata-url",
      fakes,
    ],
    stop: () => close(server),
  };
}

function stopChild(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    child.on("exit", () => resolve());
    child.kill("SIGKILL");
  });
}

export interface Idp {
  base: string;
  entityId: string;
  ssoUrl: string;
}

/**
 * Runs services' mock identity provider behind a proxy on localhost. The page is on localhost
 * too, so the SAML form post back to services is same-site and carries the sign-in cookie, which
 * the dev cookie rewrite makes SameSite=Lax.
 *
 * services only takes a plain http SAML URL on an IP-literal loopback, so orgs get the proxy's
 * 127.0.0.1 address, which sends the browser on to the same path on localhost.
 */
async function startIdp(): Promise<Idp & { args: string[]; stop(): Promise<void> }> {
  let target = "";
  let base = "";
  const proxy = createServer((request, response) => {
    if (request.headers.host?.startsWith("127.0.0.1:")) {
      response.writeHead(302, { Location: `${base}${request.url ?? "/"}` });
      response.end();
      return;
    }
    const upstream = forward(
      `${target}${request.url ?? "/"}`,
      { method: request.method, headers: request.headers },
      (answer) => {
        response.writeHead(answer.statusCode ?? 502, answer.headers);
        answer.pipe(response);
      },
    );
    upstream.on("error", () => {
      response.writeHead(502);
      response.end();
    });
    request.pipe(upstream);
  });
  const port = await listen(proxy);
  base = `http://localhost:${port}`;

  const log: string[] = [];
  const child = spawn(
    path.join(path.dirname(servicesBinary), "mock-idp"),
    ["--listen", "127.0.0.1:0", "--base-url", base],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  createInterface({ input: child.stderr }).on("line", (line) => log.push(line));
  target = await new Promise<string>((resolve, reject) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      const said = JSON.parse(line) as { message?: string; address?: string };
      if (said.message === "listening" && said.address) {
        resolve(`http://${said.address}`);
      }
    });
    child.on("exit", (code) => reject(new Error(`mock-idp exited with ${code}: ${log}`)));
    child.on("error", reject);
  }).catch(async (error: unknown) => {
    await Promise.all([stopChild(child), close(proxy)]);
    throw error;
  });

  return {
    base,
    entityId: `${base}/saml`,
    ssoUrl: `http://127.0.0.1:${port}/saml/sso`,
    args: [
      "--sso-providers",
      "google,github,saml",
      "--google-client-id",
      "mock-client",
      "--google-client-secret",
      "mock-secret",
      "--google-issuer-url",
      `${base}/google`,
      "--github-client-id",
      "mock-client",
      "--github-client-secret",
      "mock-secret",
      "--github-url",
      `${base}/github/`,
      "--github-api-url",
      `${base}/github-api/`,
    ],
    stop: async () => {
      await stopChild(child);
      await close(proxy);
    },
  };
}

/** Services with everything on: email, TOTP, passkeys, and all three kinds of single sign-on. */
export interface AuthApp extends App {
  mail: Outbox;
  idp: Idp;
}

export async function authApp(args: readonly string[] = []): Promise<AuthApp> {
  const mail = new Outbox();
  const fakes = await startFakes(mail);
  const idp = await startIdp();
  const app = await cloudApp({
    host: "localhost",
    args: [...fakes.args, ...idp.args, ...args],
  }).catch(async (error: unknown) => {
    await Promise.all([fakes.stop(), idp.stop()]);
    throw error;
  });
  return {
    origin: app.origin,
    mail,
    idp: { base: idp.base, entityId: idp.entityId, ssoUrl: idp.ssoUrl },
    stop: async () => {
      await app.stop();
      await Promise.all([fakes.stop(), idp.stop()]);
    },
  };
}

export const PASSWORD = "correct horse battery staple";

export interface Person {
  username: string;
  email: string;
  password: string;
}

export function person(): Person {
  const username = unique("e2e_");
  return { username, email: `${username}@example.test`, password: PASSWORD };
}

/** Signs up through the API and follows the confirmation email. Leaves the page signed out. */
export async function confirmedAccount(page: Page, app: AuthApp): Promise<Person> {
  const who = person();
  const made = await page.request.post(`${app.origin}/api/users`, { data: who });
  expect(made.status(), await made.text()).toBe(201);
  const token = new URL(linkIn(await app.mail.next(who.email, /Confirm/u))).hash.slice(
    "#token=".length,
  );
  const confirmed = await page.request.post(`${app.origin}/api/email-confirmations`, {
    data: { token },
  });
  expect(confirmed.status(), await confirmed.text()).toBe(204);
  return who;
}

/** Signs in through the API with the password and the emailed code, setting the page's cookie. */
export async function signInByApi(page: Page, app: AuthApp, who: Person): Promise<void> {
  const login = await page.request.post(`${app.origin}/api/login`, {
    data: { username_or_email: who.username, password: who.password },
  });
  expect(login.status(), await login.text()).toBe(202);
  const { challenge } = (await login.json()) as { challenge: string };
  const code = codeIn(await app.mail.next(who.email, /login code/u));
  const done = await page.request.post(`${app.origin}/api/login/code`, {
    data: { challenge, code },
  });
  expect(done.status(), await done.text()).toBe(200);
}

/** A signed-in account, for tests that start past the sign-in pages. */
export async function signedIn(page: Page, app: AuthApp): Promise<Person> {
  const who = await confirmedAccount(page, app);
  await signInByApi(page, app, who);
  return who;
}

const BASE32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/** The TOTP code for a base32 secret, `offset` 30-second steps from now. */
export function totp(secret: string, offset = 0): string {
  let bits = "";
  for (const char of secret) {
    bits += BASE32.indexOf(char).toString(2).padStart(5, "0");
  }
  const key = Buffer.from(bits.match(/.{8}/gu)?.map((byte) => Number.parseInt(byte, 2)) ?? []);
  const counter = Buffer.alloc(8);
  counter.writeBigUInt64BE(BigInt(Math.floor(Date.now() / 30_000) + offset));
  const hash = createHmac("sha1", key).update(counter).digest();
  const at = (hash.at(-1) ?? 0) & 0x0f;
  return String((hash.readUInt32BE(at) & 0x7f_ff_ff_ff) % 1_000_000).padStart(6, "0");
}

/** Turns on TOTP through the API and returns the secret and the recovery codes. */
export async function totpByApi(page: Page, app: AuthApp, who: Person) {
  const started = await page.request.post(`${app.origin}/api/users/me/totp`, {
    data: { password: who.password },
  });
  expect(started.status(), await started.text()).toBe(200);
  const { secret } = (await started.json()) as { secret: string };
  const confirmed = await page.request.post(`${app.origin}/api/users/me/totp/confirm`, {
    data: { code: totp(secret) },
  });
  expect(confirmed.status(), await confirmed.text()).toBe(200);
  const { recovery_codes: codes } = (await confirmed.json()) as { recovery_codes: string[] };
  return { secret, codes };
}

export const test = cloudTest.extend<Record<never, never>, { auth: AuthApp }>({
  auth: [
    async ({}, use) => {
      // Remote debug sessions end in seconds rather than minutes once no one uses them or their
      // pages or machine go away, so remote-debug.spec.ts needs no services of its own.
      const app = await authApp([
        "--remote-debug-idle-secs",
        "8",
        // A loaded browser can take over a second to open the session's first tab.
        "--remote-debug-grace-secs",
        "3",
        "--remote-debug-silence-secs",
        "2",
      ]);
      await use(app);
      await app.stop();
    },
    { scope: "worker" },
  ],
});

export { expect };
