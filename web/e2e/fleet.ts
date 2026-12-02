import { type ChildProcess, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtemp, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import { type AuthApp, signedIn } from "./accounts";
import { keyByApi, oneMachine, type RunningAgent, runAgent } from "./agents";
import { orgByApi, projectByApi } from "./orgs";
import { root, unique } from "./support";

const HOT_CALLS = path.join(root, "build", "test-programs", "hot-calls");

/** A real agent recording a busy program into an org's `services` project. */
export interface RecordingFleet {
  org: number;
  hostname: string;
  agent: RunningAgent;
  stop(): Promise<void>;
}

/**
 * Starts hot-calls under a name only this test uses, and an agent that records it in short
 * chunks, so its samples reach services within a few seconds.
 */
export async function recordingFleet(page: Page, app: AuthApp): Promise<RecordingFleet> {
  await signedIn(page, app);
  const org = await orgByApi(page, app, unique("Fleet "));
  await projectByApi(page, app, org, "services");
  const key = await keyByApi(page, app, org, { environment: "prod" });

  // The kernel keeps 15 bytes of a process name, so the name stays short.
  const name = `hc${randomBytes(4).toString("hex")}`;
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-e9-"));
  await symlink(HOT_CALLS, path.join(dir, name));
  const program: ChildProcess = spawn(path.join(dir, name), [], { stdio: "ignore" });

  const agent = await runAgent(key.enroll, {
    MICROSCOPE_RECORD_ENABLED: "true",
    MICROSCOPE_RECORD_PROCESS: name,
    MICROSCOPE_RECORD_SERVICE: "hot-calls",
    MICROSCOPE_RECORD_PROJECT: "services",
    MICROSCOPE_RECORD_PRESET: "dev",
    MICROSCOPE_RECORD_CHUNK_MS: "1500",
    MICROSCOPE_RECORD_POST_MS: "1000",
  });
  const stop = async () => {
    await agent.stop();
    program.kill("SIGKILL");
    await rm(dir, { recursive: true, force: true });
  };
  try {
    const machine = await oneMachine(page, app, org, agent);
    return { org, hostname: machine.hostname, agent, stop };
  } catch (error) {
    await stop();
    throw error;
  }
}
