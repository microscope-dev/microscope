import { createEffect, createSignal, For, onSettled, Show } from "solid-js";

import { isRecord } from "../../api";
import type { DebugSession } from "../session";

import styles from "../panes.module.css";
import own from "./Disassembly.module.css";

export interface Instruction {
  address: string;
  bytes: string;
  text: string;
  /** Set on the first instruction of each source line, so the listing shows where code came from. */
  where: string | null;
}

/** Reads a `disassemble` answer, marking where each run of instructions for one source line starts. */
function parseInstructions(body: unknown): Instruction[] {
  const list = isRecord(body) && Array.isArray(body.instructions) ? body.instructions : [];
  let file = "";
  let lastKey = "";
  const out: Instruction[] = [];
  for (const each of list) {
    if (!isRecord(each) || typeof each.address !== "string") {
      continue;
    }
    const location = isRecord(each.location) ? each.location : null;
    if (location && typeof location.path === "string") {
      file = location.path.split("/").at(-1) ?? location.path;
    } else if (location && typeof location.name === "string") {
      file = location.name;
    }
    const line = typeof each.line === "number" ? each.line : 0;
    const key = line > 0 && file ? `${file}:${line}` : "";
    out.push({
      address: each.address,
      bytes: typeof each.instructionBytes === "string" ? each.instructionBytes : "",
      text: typeof each.instruction === "string" ? each.instruction : "",
      where: key !== "" && key !== lastKey ? key : null,
    });
    if (key !== "") {
      lastKey = key;
    }
  }
  return out;
}

/** Addresses compare by value, since the server may pad them differently. */
const sameAddress = (a: string, b: string) => {
  try {
    return BigInt(a) === BigInt(b);
  } catch {
    return a === b;
  }
};

export function DisassemblyPane(props: { session: DebugSession }) {
  const s = props.session;
  const [rows, setRows] = createSignal<Instruction[]>([]);
  const [failure, setFailure] = createSignal("");
  const [loading, setLoading] = createSignal(false);
  let list: HTMLOListElement | undefined;

  const pc = () => s.shownFrame()?.pc ?? null;

  createEffect(
    () => [s.frame()?.pc ?? null, s.held(), s.epoch()] as const,
    ([address, held]) => {
      if (held) {
        return;
      }
      setFailure("");
      if (address === null) {
        setRows([]);
        setLoading(false);
        return;
      }
      let current = true;
      setLoading(true);
      const load = async () => {
        try {
          const reply = await s.request("disassemble", {
            memoryReference: address,
            instructionOffset: -32,
            instructionCount: 128,
            resolveSymbols: true,
          });
          if (current) {
            setRows(parseInstructions(reply.body));
          }
        } catch (error) {
          if (current) {
            setRows([]);
            setFailure(error instanceof Error ? error.message : String(error));
          }
        } finally {
          if (current) {
            setLoading(false);
          }
        }
      };
      load().catch(() => {});
      return () => {
        current = false;
      };
    },
  );

  const centerPc = () => {
    list?.querySelector("[aria-current='true']")?.scrollIntoView({ block: "center" });
  };
  createEffect(rows, centerPc);
  // A pane in a background tab has no size when its rows arrive, so center again once it shows.
  const seen = new IntersectionObserver((entries) => {
    if (entries.some((entry) => entry.isIntersecting)) {
      centerPc();
    }
  });
  onSettled(() => () => seen.disconnect());

  // Interpreted and awaited frames have no program counter, so no instructions to show.
  const empty = () => {
    if (s.shownStatus() === "stopped") {
      return loading() || s.shownFrame() === null
        ? "Loading instructions…"
        : "No instructions to show for this frame.";
    }
    return "Stop the program to see its instructions.";
  };

  const marked = (address: string) =>
    s.instructions().find((each) => sameAddress(each.address, address));

  return (
    <div class={styles.pane}>
      <Show when={failure()}>
        <p class={[styles.empty, styles.error]} role="alert">
          {failure()}
        </p>
      </Show>
      <Show
        when={rows().length > 0}
        fallback={
          <Show when={!failure()}>
            <p class={styles.empty}>{empty()}</p>
          </Show>
        }
      >
        <ol
          ref={(element) => {
            // The list is made again at every stop; watch only the one on the page.
            if (list) {
              seen.unobserve(list);
            }
            list = element;
            seen.observe(element);
          }}
          class={[styles.list, styles.scroll, styles.mono]}
          aria-label="Instructions"
        >
          <For each={rows()}>
            {(row) => {
              const here = () => pc() !== null && sameAddress(row.address, pc() ?? "");
              const mark = () => marked(row.address);
              return (
                <>
                  <Show when={row.where}>{(where) => <li class={own.where}>{where()}</li>}</Show>
                  <li class={own.row} aria-current={here() ? "true" : undefined}>
                    <button
                      type="button"
                      class={own.gutter}
                      disabled={!s.canControl()}
                      aria-pressed={mark() === undefined ? "false" : "true"}
                      aria-label={`Breakpoint at ${row.address}`}
                      onClick={() => s.toggleInstruction(row.address)}
                    >
                      <span
                        class={mark() ? (mark()?.verified ? own.bound : own.pending) : own.none}
                      />
                    </button>
                    <span class={own.address}>{row.address}</span>
                    <span class={[own.bytes, styles.subtle]}>{row.bytes}</span>
                    <span class={styles.grow}>{row.text}</span>
                  </li>
                </>
              );
            }}
          </For>
        </ol>
      </Show>
    </div>
  );
}
