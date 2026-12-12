import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readdirSync } from "node:fs";
import { readFile } from "node:fs/promises";
import {
  createServer,
  request as forward,
  type IncomingMessage,
  type ServerResponse,
} from "node:http";
import type { AddressInfo } from "node:net";
import * as path from "node:path";
import { createInterface } from "node:readline";

import { fromServices, toServices } from "../dev-cookies.ts";
import { serveFrame } from "../e2e/frame.ts";
import { seedCloud } from "./seed.ts";

const webDir = path.join(import.meta.dirname, "..");
const root = path.join(webDir, "..");
const builtWeb = path.join(root, "build", "web");
const microscopeBinary =
  process.env.MICROSCOPE_BINARY ?? path.join(root, "target", "debug", "microscope");
const servicesBinary =
  process.env.MICROSCOPE_SERVICES_BINARY ??
  path.join(root, "..", "services", "target", "debug", "microscope-services");

type Target = "dashboards" | "debugger" | "cloud";

interface Options {
  target: Target;
  timeLimit: string;
  outputPath: string | null;
  exitOnViolation: boolean;
  headed: boolean;
  allRoutes: boolean;
}

function parseArgs(argv: readonly string[]): Options {
  const opts: Options = {
    target: "dashboards",
    timeLimit: "60s",
    outputPath: null,
    exitOnViolation: false,
    headed: false,
    allRoutes: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--target") {
      const val = argv[++i];
      if (val !== "dashboards" && val !== "debugger" && val !== "cloud") {
        throw new Error(
          `--target must be "dashboards", "debugger", or "cloud", got ${String(val)}`,
        );
      }
      opts.target = val;
    } else if (arg === "--time-limit") {
      opts.timeLimit = argv[++i] ?? opts.timeLimit;
    } else if (arg === "--output-path") {
      opts.outputPath = argv[++i] ?? null;
    } else if (arg === "--exit-on-violation") {
      opts.exitOnViolation = true;
    } else if (arg === "--headed") {
      opts.headed = true;
    } else if (arg === "--all-routes") {
      opts.allRoutes = true;
    } else {
      throw new Error(`unknown argument: ${String(arg)}`);
    }
  }
  return opts;
}

function findChrome(): string {
  if (process.env.CHROME) {
    return process.env.CHROME;
  }
  const browsersPath = process.env.PLAYWRIGHT_BROWSERS_PATH;
  if (!browsersPath) {
    throw new Error("neither CHROME nor PLAYWRIGHT_BROWSERS_PATH is set");
  }
  const chromiumDir = readdirSync(browsersPath).find((entry) => entry.startsWith("chromium-"));
  if (!chromiumDir) {
    throw new Error(`no chromium-* directory found in ${browsersPath}`);
  }
  return path.join(browsersPath, chromiumDir, "chrome-linux64", "chrome");
}

interface RunningTarget {
  url: string;
  allowUrl: string | null;
  cookies: string[];
  stop(): Promise<void>;
}

async function startLocalApp(
  target: "dashboards" | "debugger",
  allRoutes: boolean,
): Promise<RunningTarget> {
  const args =
    target === "dashboards"
      ? [path.join(webDir, "test", "fixtures", "captures", "shop-head.usprof")]
      : ["--stop-at-entry", path.join(root, "build", "test-programs", "spin")];

  const child = spawn(microscopeBinary, ["web", "--no-open", "--port", "0", ...args], {
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      ...process.env,
      MICROSCOPE_CACHE_DIR: path.join(root, "target", "image-cache"),
    },
  });
  const stderrLog: string[] = [];
  createInterface({ input: child.stderr }).on("line", (line) => stderrLog.push(line));

  const controlUrl = await new Promise<string>((resolve, reject) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      if (line.startsWith("Open ")) {
        resolve(line.slice("Open ".length));
      }
    });
    child.on("exit", (code) => {
      reject(new Error(`microscope web exited with ${String(code)}: ${stderrLog.join("\n")}`));
    });
    child.on("error", reject);
  });

  const parsed = new URL(controlUrl);
  return {
    url: controlUrl,
    allowUrl: allRoutes ? null : `${parsed.origin}${parsed.pathname}*`,
    cookies: [],
    stop: () =>
      new Promise<void>((resolve) => {
        if (child.exitCode !== null || child.signalCode !== null) {
          resolve();
          return;
        }
        child.on("exit", () => resolve());
        child.kill("SIGTERM");
      }),
  };
}

const MIME: Record<string, string> = {
  ".js": "text/javascript",
  ".css": "text/css",
  ".svg": "image/svg+xml",
  ".woff2": "font/woff2",
  ".woff": "font/woff",
  ".map": "application/json",
  ".wasm": "application/wasm",
};

async function readJson(request: IncomingMessage): Promise<Record<string, unknown>> {
  const chunks: Buffer[] = [];
  for await (const chunk of request) {
    chunks.push(chunk as Buffer);
  }
  return JSON.parse(Buffer.concat(chunks).toString("utf8")) as Record<string, unknown>;
}

async function startCloudApp(): Promise<RunningTarget> {
  const emails: { to: string; subject: string; text: string }[] = [];
  const emailWaiters: ((mail: { to: string; subject: string; text: string }) => void)[] = [];
  const nextEmail = (to: string, subject: RegExp) =>
    new Promise<{ to: string; subject: string; text: string }>((resolve) => {
      const idx = emails.findIndex((m) => m.to === to && subject.test(m.subject));
      if (idx >= 0) {
        const [found] = emails.splice(idx, 1);
        if (found) {
          resolve(found);
          return;
        }
      }
      emailWaiters.push((mail) => {
        if (mail.to === to && subject.test(mail.subject)) {
          resolve(mail);
        }
      });
    });

  const fakeServer = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    if (req.method === "POST" && req.url === "/email") {
      const body = await readJson(req);
      const mail = {
        to: String(body.To ?? ""),
        subject: String(body.Subject ?? ""),
        text: String(body.TextBody ?? ""),
      };
      const idx = emailWaiters.findIndex((fn) => {
        fn(mail);
        return false;
      });
      if (idx < 0) {
        emails.push(mail);
      }
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({ ErrorCode: 0, Message: "OK", MessageID: randomBytes(8).toString("hex") }),
      );
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((done) => {
    fakeServer.listen(0, "127.0.0.1", done);
  });
  const fakesUrl = `http://127.0.0.1:${(fakeServer.address() as AddressInfo).port}/`;

  let apiOrigin = "";
  const webServer = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    const url = new URL(req.url ?? "/", "http://page");
    if (url.pathname.startsWith("/api/")) {
      const headers = { ...req.headers };
      if (typeof headers.cookie === "string") {
        headers.cookie = toServices(headers.cookie);
      }
      const upstream = forward(
        `${apiOrigin}${req.url ?? "/"}`,
        { method: req.method, headers },
        (answer) => {
          const cookies = answer.headers["set-cookie"]?.map(fromServices);
          res.writeHead(answer.statusCode ?? 502, {
            ...answer.headers,
            ...(cookies ? { "set-cookie": cookies } : {}),
          });
          answer.pipe(res);
        },
      );
      upstream.on("error", () => {
        res.writeHead(502, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: "services is down" }));
      });
      req.pipe(upstream);
      return;
    }
    const isApp = url.pathname === "/app" || url.pathname.startsWith("/app/");
    const file = isApp ? "/index.html" : path.posix.normalize(url.pathname);
    try {
      if (file === "/visualizer-frame.bin") {
        res.writeHead(404);
        res.end();
        return;
      }
      if (file === "/visualizer-frame") return await serveFrame(res, builtWeb);
      const body = await readFile(path.join(builtWeb, file));
      res.writeHead(200, { "Content-Type": MIME[path.extname(file)] ?? "text/html" });
      res.end(body);
    } catch {
      res.writeHead(404);
      res.end();
    }
  });
  await new Promise<void>((done) => {
    webServer.listen(0, "127.0.0.1", done);
  });
  const origin = `http://127.0.0.1:${(webServer.address() as AddressInfo).port}`;

  const child = spawn(
    servicesBinary,
    [
      "--listen",
      "127.0.0.1:0",
      "--insecure-fast-password-hashing",
      "--database-min-connections",
      "0",
      "--database-max-connections",
      "4",
      "--shutdown-delay-secs",
      "0",
      "--leader-lease-secs",
      "3",
      "--ingest-fold-ms",
      "100",
      "--loader-wait-ms",
      "100",
      "--public-url",
      `${origin}/app/`,
      "--agent-token-keys",
      `1:${randomBytes(32).toString("base64url")}`,
      "--postmark-server-token",
      "bombadil",
      "--postmark-api-url",
      fakesUrl,
      "--email-from",
      "Microscope <noreply@example.test>",
      "--storage-bucket",
      process.env.STORAGE_BUCKET ?? "dev",
      "--storage-endpoint",
      process.env.STORAGE_ENDPOINT ?? "http://127.0.0.1:8333",
      "--storage-access-key",
      process.env.STORAGE_ACCESS_KEY ?? "microscope",
      "--storage-secret-key",
      process.env.STORAGE_SECRET_KEY ?? "microscope-dev-secret",
      "--storage-allow-http",
      // The dev ClickHouse from services' compose.yaml, which holds recorded data.
      "--clickhouse-url",
      process.env.CLICKHOUSE_URL ?? "http://127.0.0.1:8123",
      "--clickhouse-writer-password",
      process.env.CLICKHOUSE_WRITER_PASSWORD ?? "microscope-dev",
      "--clickhouse-reader-password",
      process.env.CLICKHOUSE_READER_PASSWORD ?? "microscope-dev",
    ],
    {
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        ...process.env,
        DATABASE_URL:
          process.env.DATABASE_URL ?? "postgresql://postgres:postgres@127.0.0.1:5432/services",
        RUST_LOG: "info",
      },
    },
  );
  const serviceLog: string[] = [];
  createInterface({ input: child.stderr }).on("line", (line) => serviceLog.push(`stderr: ${line}`));
  apiOrigin = await new Promise<string>((resolve, reject) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      serviceLog.push(line);
      let fields: { message?: string; address?: string } | undefined;
      try {
        fields = (JSON.parse(line) as { fields?: typeof fields }).fields;
      } catch {
        return;
      }
      if (fields?.message === "listening" && fields.address) {
        resolve(`http://${fields.address}`);
      }
    });
    child.on("exit", (code) => {
      reject(
        new Error(`microscope-services exited with ${String(code)}: ${serviceLog.join("\n")}`),
      );
    });
    child.on("error", reject);
  });

  const stop = async () => {
    if (child.exitCode === null && child.signalCode === null) {
      await new Promise<void>((resolve) => {
        const killer = setTimeout(() => {
          if (child.exitCode === null && child.signalCode === null) {
            child.kill("SIGKILL");
          }
        }, 3_000);
        killer.unref();
        child.on("exit", () => {
          clearTimeout(killer);
          resolve();
        });
        child.kill("SIGINT");
      });
    }
    await new Promise<void>((done) => {
      webServer.close(() => done());
      webServer.closeAllConnections();
    });
    await new Promise<void>((done) => {
      fakeServer.close(() => done());
      fakeServer.closeAllConnections();
    });
  };

  try {
    const suffix = randomBytes(4).toString("hex");
    const username = `fuzz_${suffix}`;
    const email = `${username}@example.test`;
    const password = "correct horse battery staple";

    const confirmPromise = nextEmail(email, /Confirm/u);
    const made = await fetch(`${origin}/api/users`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ username, email, password }),
    });
    if (made.status !== 201) {
      throw new Error(`create user failed: ${made.status} ${await made.text()}`);
    }
    const confirmMail = await confirmPromise;
    const confirmLink = /https?:\/\/\S+/u.exec(confirmMail.text)?.[0] ?? "";
    const token = new URL(confirmLink).hash.slice("#token=".length);
    const confirmed = await fetch(`${origin}/api/email-confirmations`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ token }),
    });
    if (confirmed.status !== 204) {
      throw new Error(`confirm failed: ${confirmed.status} ${await confirmed.text()}`);
    }

    const codePromise = nextEmail(email, /login code/u);
    const login = await fetch(`${origin}/api/login`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ username_or_email: username, password }),
    });
    if (login.status !== 202) {
      throw new Error(`login failed: ${login.status} ${await login.text()}`);
    }
    const { challenge } = (await login.json()) as { challenge: string };
    const codeMail = await codePromise;
    const code = /^(\d{6})$/mu.exec(codeMail.text)?.[1] ?? "";
    const done = await fetch(`${origin}/api/login/code`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ challenge, code }),
    });
    if (done.status !== 200) {
      throw new Error(`login/code failed: ${done.status} ${await done.text()}`);
    }
    const setCookies = done.headers.getSetCookie();
    const cookieHeader = setCookies.map((c) => c.split(";")[0] ?? "").join("; ");
    const seeded = await seedCloud({ origin, cookie: cookieHeader, microscopeBinary });

    return {
      url: `${origin}/app`,
      allowUrl: null,
      cookies: setCookies.map((c) => c.split(";")[0] ?? "").filter((c) => c !== ""),
      stop: async () => {
        await seeded.stop();
        await stop();
      },
    };
  } catch (err) {
    await stop();
    throw err;
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const chrome = findChrome();
  const target =
    opts.target === "cloud"
      ? await startCloudApp()
      : await startLocalApp(opts.target, opts.allRoutes);
  const specPath = path.join(import.meta.dirname, "spec.ts");

  const bombadilArgs = [
    "browser",
    "test",
    ...(opts.headed ? [] : ["--headless"]),
    "--no-sandbox",
    "--time-limit",
    opts.timeLimit,
    ...(target.allowUrl ? ["--allow-url", target.allowUrl] : []),
    ...target.cookies.flatMap((c) => ["--cookie", c]),
    ...(opts.exitOnViolation ? ["--exit-on-violation"] : []),
    ...(opts.outputPath ? ["--output-path", opts.outputPath, "--output-path-overwrite"] : []),
    target.url,
    specPath,
  ];

  const onSignal = () => {
    void target.stop().finally(() => process.exit(130));
  };
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);

  try {
    const bombadilEnv: NodeJS.ProcessEnv = { ...process.env, CHROME: chrome };
    // Avoid Chromium hanging on desktop keyring D-Bus calls in headless mode.
    delete bombadilEnv.DBUS_SESSION_BUS_ADDRESS;
    const code = await new Promise<number>((resolve, reject) => {
      const child = spawn("bombadil", bombadilArgs, {
        cwd: webDir,
        stdio: "inherit",
        env: bombadilEnv,
      });
      child.on("exit", (exitCode) => resolve(exitCode ?? 1));
      child.on("error", reject);
    });
    process.exitCode = code;
  } finally {
    await target.stop();
  }
}

await main();
