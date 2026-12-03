import { useNavigate } from "@solidjs/router";
import { createMemo, createSignal, For, Match, onSettled, Show, Switch } from "solid-js";

import { getJson, isRecord } from "../api";
import { errorMessage } from "../auth/errors";
import { AppPage } from "../pages/Placeholder";
import { createLoad, shown as loadedValue } from "../profiler/async";
import { useRuntime } from "../runtime";
import { Button } from "../ui/Button";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { Tabs } from "../ui/Tabs";
import { useLocalConnection } from "./connection";
import { ConnectionBar } from "./ConnectionBar";
import { fetchReadyMachines } from "./remote";
import { RemoteStartForm } from "./RemoteStart";

import styles from "./panes.module.css";
import page from "./StartPage.module.css";

export interface ProcessRow {
  pid: number;
  name: string;
  command: string;
  threads: number;
  rssBytes: number;
  cpuPercent: number;
}

export function parseProcesses(body: unknown): ProcessRow[] {
  const list = isRecord(body) && Array.isArray(body.processes) ? body.processes : [];
  return list
    .filter((each) => isRecord(each))
    .map((each) => ({
      pid: Number(each.pid),
      name: String(each.name ?? ""),
      command: String(each.command ?? ""),
      threads: Number(each.threads ?? 0),
      rssBytes: Number(each.rssBytes ?? 0),
      cpuPercent: Number(each.cpuPercent ?? 0),
    }));
}

/** Splits a command line the way a shell would for plain words and quotes, without expansion. */
export function splitArgs(line: string): string[] {
  const out: string[] = [];
  let word = "";
  let quote: '"' | "'" | null = null;
  let started = false;
  for (let at = 0; at < line.length; at += 1) {
    const char = line.charAt(at);
    if (quote) {
      if (char === quote) {
        quote = null;
      } else if (char === "\\" && quote === '"' && at + 1 < line.length) {
        at += 1;
        word += line.charAt(at);
      } else {
        word += char;
      }
    } else if (char === '"' || char === "'") {
      quote = char;
      started = true;
    } else if (char === "\\" && at + 1 < line.length) {
      at += 1;
      word += line.charAt(at);
      started = true;
    } else if (/\s/u.test(char)) {
      if (started) {
        out.push(word);
        word = "";
        started = false;
      }
    } else {
      word += char;
      started = true;
    }
  }
  if (quote) {
    throw new Error("an argument has an unclosed quote");
  }
  if (started) {
    out.push(word);
  }
  return out;
}

/** Reads KEY=VALUE lines; blank lines are skipped. */
export function parseEnv(text: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [at, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (line === "") {
      continue;
    }
    const equals = line.indexOf("=");
    if (equals <= 0) {
      throw new Error(`environment line ${at + 1} is not KEY=VALUE`);
    }
    env[line.slice(0, equals)] = line.slice(equals + 1);
  }
  return env;
}

const megabytes = (bytes: number) => `${(bytes / 1_048_576).toFixed(1)} MB`;

type Mode = "launch" | "attach" | "core";

/** /app/debug/start: attach to a process on a machine through services. */
function CloudStart() {
  const machines = createLoad(
    () => true,
    () => fetchReadyMachines(),
  );
  return (
    <AppPage title="Start debugging">
      <p class={page.notice}>
        Attach a debugger to a process on one of your machines. Machines show here once their agent
        has opted in to remote debugging.
      </p>
      <Switch>
        <Match when={machines().kind === "error" && machines()}>
          {(failed) => (
            <ErrorState
              title="Could not list machines"
              error={new Error(errorMessage((failed() as { error: unknown }).error))}
            />
          )}
        </Match>
        <Match when={loadedValue(machines())}>
          {(ready) => (
            <Show
              when={ready().length > 0}
              fallback={
                <EmptyState title="No machine is ready for remote debugging">
                  <p>
                    Run the agent with <code>MICROSCOPE_DEBUG_ALLOW=true</code> and CAP_SYS_PTRACE,
                    then come back. <a href="/app/machines">See your machines</a>.
                  </p>
                </EmptyState>
              }
            >
              {/* The form hides its picker for one machine, so say which one it is. */}
              <Show when={ready().length === 1 && ready()[0]}>
                {(only) => (
                  <p>
                    On <strong>{only().hostname}</strong>
                  </p>
                )}
              </Show>
              <RemoteStartForm machines={ready()} />
            </Show>
          )}
        </Match>
        <Match when>
          <LoadingState label="Finding machines…" />
        </Match>
      </Switch>
    </AppPage>
  );
}

/** /app/debug/start: in microscope web, launch, attach, or open a core; in the cloud, remote. */
export function StartPage() {
  const runtime = useRuntime();
  return (
    <Show when={runtime.mode === "local"} fallback={<CloudStart />}>
      <LocalStart />
    </Show>
  );
}

/** Launch a program, attach to a process, or open a core dump, through microscope web. */
function LocalStart() {
  const runtime = useRuntime();
  const navigate = useNavigate();
  const role = runtime.mode === "local" ? runtime.local.role : null;
  const connection = useLocalConnection(role);

  const [mode, setMode] = createSignal<Mode>("launch");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");

  const [program, setProgram] = createSignal("");
  const [args, setArgs] = createSignal("");
  const [cwd, setCwd] = createSignal("");
  const [env, setEnv] = createSignal("");
  const [stopOnEntry, setStopOnEntry] = createSignal(false);

  const [core, setCore] = createSignal("");
  const [coreProgram, setCoreProgram] = createSignal("");

  const [processes, setProcesses] = createSignal<ProcessRow[] | null>(null);
  const [processError, setProcessError] = createSignal<unknown>(null);
  const [search, setSearch] = createSignal("");

  // Only the latest listing lands; an older one, or one for a page that has gone, is dropped.
  let listing: AbortController | null = null;
  const loadProcesses = () => {
    listing?.abort();
    const mine = new AbortController();
    listing = mine;
    setProcessError(null);
    const load = async () => {
      try {
        const body = await getJson("/api/processes", { signal: mine.signal });
        if (!mine.signal.aborted) {
          setProcesses(parseProcesses(body));
        }
      } catch (failure) {
        if (!mine.signal.aborted) {
          setProcessError(failure);
        }
      }
    };
    load().catch(() => {});
  };
  onSettled(() => {
    if (role === "control") {
      loadProcesses();
    }
    return () => listing?.abort();
  });

  const shown = createMemo(() => {
    const all = processes() ?? [];
    const needle = search().trim().toLowerCase();
    if (needle === "") {
      return all;
    }
    return all.filter(
      (each) =>
        String(each.pid) === needle ||
        each.name.toLowerCase().includes(needle) ||
        each.command.toLowerCase().includes(needle),
    );
  });

  const start = async (command: "launch" | "attach", body: Record<string, unknown>) => {
    const transport = connection.transport();
    if (!transport) {
      setError("Not connected to microscope web yet.");
      return;
    }
    setBusy(true);
    setError("");
    try {
      // A big program can take a while to index; the hub answers once it is loaded.
      await transport.request(command, body, { timeoutMs: 300_000 });
      navigate("/app/debug/s/local");
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setBusy(false);
    }
  };

  const launch = (event: SubmitEvent) => {
    event.preventDefault();
    try {
      const body: Record<string, unknown> = {
        program: program().trim(),
        args: splitArgs(args()),
        env: parseEnv(env()),
        stopOnEntry: stopOnEntry(),
      };
      if (cwd().trim() !== "") {
        body.cwd = cwd().trim();
      }
      start("launch", body).catch(() => {});
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    }
  };

  const openCore = (event: SubmitEvent) => {
    event.preventDefault();
    start("attach", {
      coreFile: core().trim(),
      ...(coreProgram().trim() === "" ? {} : { program: coreProgram().trim() }),
    }).catch(() => {});
  };

  const controls = () => {
    const state = connection.state();
    return state.kind === "open" && state.hello.role === "control";
  };
  const loaded = () => {
    const status = connection.status();
    return status === "loaded" || status === "running" || status === "stopped";
  };

  return (
    <AppPage title="Start debugging">
      <ConnectionBar connection={connection} />
      <Show when={loaded()}>
        <p class={page.notice}>
          A program is already loaded. <a href="/app/debug/s/local">Open its session</a>.
        </p>
      </Show>
      <Show
        when={role === "control"}
        fallback={
          <p class={styles.empty}>
            Only the link that controls the session can start a program. Open the link microscope
            web printed.
          </p>
        }
      >
        <Tabs
          label="How to start"
          tabs={[
            { id: "launch", label: "Launch" },
            { id: "attach", label: "Attach to a process" },
            { id: "core", label: "Open a core dump" },
          ]}
          selected={mode()}
          onSelect={(id) => {
            setMode(id as Mode);
            setError("");
          }}
        >
          <Show when={mode() === "launch"}>
            <form class={page.form} onSubmit={launch} aria-label="Launch a program">
              <label class={page.field}>
                <span>Program</span>
                <input
                  class={styles.input}
                  required
                  value={program()}
                  onInput={(event) => setProgram(event.currentTarget.value)}
                  placeholder="./target/debug/app"
                  spellcheck={false}
                />
              </label>
              <label class={page.field}>
                <span>Arguments</span>
                <input
                  class={styles.input}
                  value={args()}
                  onInput={(event) => setArgs(event.currentTarget.value)}
                  placeholder={'--port 9000 "two words"'}
                  spellcheck={false}
                />
              </label>
              <label class={page.field}>
                <span>Working directory</span>
                <input
                  class={styles.input}
                  value={cwd()}
                  onInput={(event) => setCwd(event.currentTarget.value)}
                  placeholder="Where microscope web started"
                  spellcheck={false}
                />
              </label>
              <label class={page.field}>
                <span>Environment (KEY=VALUE per line)</span>
                <textarea
                  class={[styles.input, page.area]}
                  value={env()}
                  onInput={(event) => setEnv(event.currentTarget.value)}
                  rows={3}
                  spellcheck={false}
                />
              </label>
              <label class={page.check}>
                <input
                  type="checkbox"
                  checked={stopOnEntry()}
                  onChange={(event) => setStopOnEntry(event.currentTarget.checked)}
                />
                <span>Stop at entry</span>
              </label>
              <div>
                <Button type="submit" variant="primary" disabled={busy() || !controls()}>
                  {busy() ? "Loading…" : "Launch"}
                </Button>
              </div>
            </form>
          </Show>
          <Show when={mode() === "attach"}>
            <div class={page.form}>
              <div class={page.row}>
                <label class={[page.field, page.grow]}>
                  <span>Search processes</span>
                  <input
                    class={styles.input}
                    type="search"
                    value={search()}
                    onInput={(event) => setSearch(event.currentTarget.value)}
                    placeholder="Name, command, or PID"
                  />
                </label>
                <Button onClick={loadProcesses}>Refresh</Button>
              </div>
              <Show when={processError()}>
                {(failure) => (
                  <ErrorState
                    title="Could not list processes"
                    error={failure()}
                    onRetry={loadProcesses}
                  />
                )}
              </Show>
              <Show
                when={processes()}
                fallback={
                  <Show when={!processError()}>
                    <LoadingState label="Listing processes…" />
                  </Show>
                }
              >
                <Show
                  when={shown().length > 0}
                  fallback={<p class={styles.empty}>No process matches “{search()}”.</p>}
                >
                  <ul class={[styles.list, page.processes]} aria-label="Processes">
                    <For each={shown().slice(0, 300)}>
                      {(each) => (
                        <li>
                          <button
                            type="button"
                            class={styles.row}
                            disabled={busy() || !controls()}
                            onClick={() =>
                              start("attach", { pid: each.pid, stopOnEntry: true }).catch(() => {})
                            }
                          >
                            <span class={[styles.mono, page.pid]}>{each.pid}</span>
                            <span class={page.name}>{each.name}</span>
                            <span
                              class={[styles.grow, styles.subtle, styles.mono]}
                              title={each.command}
                            >
                              {each.command}
                            </span>
                            <span class={styles.subtle}>{each.cpuPercent}% CPU</span>
                            <span class={[styles.subtle, page.wide]}>
                              {megabytes(each.rssBytes)}
                            </span>
                          </button>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
              </Show>
            </div>
          </Show>
          <Show when={mode() === "core"}>
            <form class={page.form} onSubmit={openCore} aria-label="Open a core dump">
              <label class={page.field}>
                <span>Core dump</span>
                <input
                  class={styles.input}
                  required
                  value={core()}
                  onInput={(event) => setCore(event.currentTarget.value)}
                  placeholder="core.1234"
                  spellcheck={false}
                />
              </label>
              <label class={page.field}>
                <span>Program (when the core does not name it)</span>
                <input
                  class={styles.input}
                  value={coreProgram()}
                  onInput={(event) => setCoreProgram(event.currentTarget.value)}
                  spellcheck={false}
                />
              </label>
              <div>
                <Button type="submit" variant="primary" disabled={busy() || !controls()}>
                  {busy() ? "Opening…" : "Open"}
                </Button>
              </div>
            </form>
          </Show>
        </Tabs>
        <Show when={error()}>
          <p class={[page.notice, styles.error]} role="alert">
            {error()}
          </p>
        </Show>
      </Show>
    </AppPage>
  );
}
