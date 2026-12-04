import { type ChildProcess, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

const webDir = path.join(import.meta.dirname, "..");
const defaultCapture = path.join(webDir, "test", "fixtures", "captures", "shop-head.usprof");

export interface SeedContext {
  origin: string;
  cookie: string;
  microscopeBinary: string;
  captureFile?: string;
}

export interface SeededCloud {
  orgId: number | null;
  captureId: number | null;
  stop(): Promise<void>;
}

async function apiPost(
  origin: string,
  cookie: string,
  route: string,
  body: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  const res = await fetch(`${origin}${route}`, {
    method: "POST",
    headers: { "Content-Type": "application/json", Cookie: cookie },
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    throw new Error(`POST ${route} failed (${res.status}): ${await res.text()}`);
  }
  const text = await res.text();
  return text ? (JSON.parse(text) as Record<string, unknown>) : {};
}

async function seedProject(origin: string, cookie: string, name: string): Promise<void> {
  await apiPost(origin, cookie, "/api/projects", { name });
}

async function seedOrg(origin: string, cookie: string, name: string): Promise<number | null> {
  const created = await apiPost(origin, cookie, "/api/orgs", { name });
  return typeof created.id === "number" ? created.id : null;
}

/** Uploads a fixture .usprof capture via the same policy -> init -> PUT -> commit flow as CLI. */
async function seedCapture(origin: string, cookie: string, file: string): Promise<number> {
  const bytes = await readFile(file);
  const policy = await apiPost(origin, cookie, "/api/captures/v1/policy", {});
  const name = path.basename(file);
  const init = await apiPost(origin, cookie, "/api/captures/v1/init", {
    project_id: policy.projectId,
    name,
    byte_len: bytes.length,
  });
  const target = String(init.uploadUrl);
  const put = await fetch(target.startsWith("/") ? `${origin}${target}` : target, {
    method: "PUT",
    headers: {
      "content-type": "application/octet-stream",
      ...(init.uploadHeaders as Record<string, string> | undefined),
    },
    body: bytes,
  });
  if (!put.ok) {
    throw new Error(`capture PUT failed (${put.status}): ${await put.text()}`);
  }
  const sha256 = createHash("sha256").update(bytes).digest("hex");
  const committed = await apiPost(origin, cookie, "/api/captures/v1/commit", {
    upload_id: init.uploadId,
    sha256,
    name,
  });
  return Number(committed.captureId);
}

/** Mints an enrollment key and runs a lightweight non-recording agent so a machine is online. */
async function seedAgent(
  origin: string,
  cookie: string,
  microscopeBinary: string,
): Promise<() => Promise<void>> {
  const key = await apiPost(origin, cookie, "/api/fleet/keys", {
    name: "seed-agent",
    tags: { environment: "dev", role: "web" },
  });
  const enrollUrl = String(key.enroll_url ?? "");
  if (!enrollUrl) {
    return async () => {};
  }

  const stateDir = await mkdtemp(path.join(tmpdir(), "microscope-seed-agent-"));
  const child: ChildProcess = spawn(microscopeBinary, ["agent", "run", "--config", "/dev/null"], {
    stdio: "ignore",
    env: {
      ...process.env,
      MICROSCOPE_ENROLL: enrollUrl,
      MICROSCOPE_STATE_DIR: stateDir,
      MICROSCOPE_TEST_DIE_WITH_PARENT: String(process.pid),
      MICROSCOPE_CLOUD_METADATA: "false",
      MICROSCOPE_RECORD_ENABLED: "false",
    },
  });

  // Give the agent a moment to complete enrollment before the browser opens /app.
  await new Promise<void>((resolve) => {
    const statusFile = path.join(stateDir, "status.json");
    const deadline = Date.now() + 5000;
    const poll = () => {
      if (Date.now() >= deadline || child.exitCode !== null) {
        clearInterval(timer);
        resolve();
        return;
      }
      readFile(statusFile, "utf8")
        .then((raw) => {
          const status = JSON.parse(raw) as { state?: string };
          if (status.state === "enrolled") {
            clearInterval(timer);
            resolve();
          }
          return null;
        })
        .catch(() => {
          // Status file not written yet.
        });
    };
    const timer = setInterval(poll, 150);
    poll();
  });

  return async () => {
    if (child.exitCode === null && child.signalCode === null) {
      await new Promise<void>((done) => {
        child.on("exit", () => done());
        child.kill("SIGKILL");
      });
    }
    await rm(stateDir, { recursive: true, force: true });
  };
}

/**
 * Populates a fresh cloud account with simple, disposable demo data (a project, an uploaded
 * capture, a second org, and one enrolled machine). Keep each helper independent so pieces are
 * easy to swap out as the API evolves.
 */
export async function seedCloud(ctx: SeedContext): Promise<SeededCloud> {
  await seedProject(ctx.origin, ctx.cookie, "demo");
  const captureId = await seedCapture(ctx.origin, ctx.cookie, ctx.captureFile ?? defaultCapture);
  const orgId = await seedOrg(ctx.origin, ctx.cookie, "Demo Org");
  const stopAgent = await seedAgent(ctx.origin, ctx.cookie, ctx.microscopeBinary);
  return { orgId, captureId, stop: stopAgent };
}
