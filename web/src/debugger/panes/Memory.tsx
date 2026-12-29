import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import { isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { toast } from "../../ui/Toast";
import {
  base64,
  BLOCK_BYTES,
  dumpRows,
  END,
  hex,
  parseAddress,
  parseBytes,
  printable,
  readAs,
  ROW,
  rowStart,
  viewBase,
} from "../memory";
import type { DebugSession } from "../session";

import styles from "../panes.module.css";
import own from "./Memory.module.css";

/** Rows above and below the target the view can scroll through: 64 KiB in all. */
const SPAN = 2048;
/** Rows fetched per request. */
const BLOCK = BLOCK_BYTES / ROW;
const OVERSCAN = 8;
const STEPS: Record<string, number> = {
  ArrowLeft: -1,
  ArrowRight: 1,
  ArrowUp: -ROW,
  ArrowDown: ROW,
};

interface Block {
  /** The epoch of the latest read. */
  epoch: number;
  /**
   * What the last finished read got, or null before the first. One that failed has no bytes, and
   * its rows show as unreadable.
   */
  bytes: Uint8Array | null;
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** Turns what was typed into an address: hex as is, anything else evaluated in the frame. */
async function resolve(session: DebugSession, text: string): Promise<bigint> {
  const typed = parseAddress(text);
  if (typed !== null) {
    return typed;
  }
  const frame = session.frame();
  const reply = await session.request("evaluate", {
    expression: text,
    context: "watch",
    ...(frame ? { frameId: frame.id } : {}),
  });
  const body = isRecord(reply.body) ? reply.body : {};
  const reference = typeof body.memoryReference === "string" ? body.memoryReference : null;
  const value = typeof body.result === "string" ? parseAddress(body.result) : null;
  // A pointer shows the memory it points at; anything else, the memory it lives in.
  const at = value ?? (reference === null ? null : parseAddress(reference));
  if (at === null) {
    throw new Error(`${text} has no address to show`);
  }
  return at;
}

export function MemoryPane(props: { session: DebugSession }) {
  const s = props.session;
  const [target, setTarget] = createSignal<bigint | null>(null);
  const [failure, setFailure] = createSignal("");
  const [blocks, setBlocks] = createSignal<ReadonlyMap<bigint, Block>>(new Map());
  const [selected, setSelected] = createSignal<bigint | null>(null);
  const [width, setWidth] = createSignal(4);
  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewport, setViewport] = createSignal(320);
  const [rowHeight, setRowHeight] = createSignal(20);
  let scroller: HTMLDivElement | undefined;
  let sizer: HTMLDivElement | undefined;
  // Rows follow the density setting, so their height is measured, not assumed.
  // Returns the height too: a signal read right after its write still gives the old value.
  const measure = () => {
    const height = sizer?.offsetHeight ?? 0;
    if (height > 0) {
      setRowHeight(height);
    }
    return height > 0 ? height : rowHeight();
  };
  let input: HTMLInputElement | undefined;

  /** The first row the view can show, so the target sits SPAN rows in where it can. */
  const base = createMemo(() => {
    const at = target();
    return at === null ? 0n : viewBase(at, SPAN * ROW);
  });
  const total = createMemo(() => {
    const room = (END - base()) / BigInt(ROW);
    return Number(room < BigInt(SPAN * 2) ? room : BigInt(SPAN * 2));
  });

  // The latest place asked for; an expression that resolves after a newer ask is dropped.
  let asked = 0;
  const go = (text: string) => {
    setFailure("");
    asked += 1;
    const mine = asked;
    const load = async () => {
      try {
        const at = await resolve(s, text);
        if (mine !== asked) {
          return;
        }
        setTarget(at);
        setSelected(at);
        setBlocks(new Map());
        // After the view is shown, so the rows have their real height.
        requestAnimationFrame(() => {
          const height = measure();
          if (scroller) {
            const row = Number((rowStart(at) - base()) / BigInt(ROW));
            scroller.scrollTop = Math.max(0, row * height - scroller.clientHeight / 3);
          }
        });
      } catch (error) {
        if (mine === asked) {
          setFailure(message(error));
        }
      }
    };
    load().catch(() => {});
  };

  // Go to what the session asks for, such as a value's Mem button.
  createEffect(s.memoryAt, (text) => {
    if (text !== "") {
      if (input) {
        input.value = text;
      }
      go(text);
    }
  });

  // Every stop can change memory, so what was read is read again, and shows until then. A program
  // that ended has none.
  createEffect(s.epoch, () => {
    if (untrack(s.status) !== "stopped") {
      setBlocks(new Map());
    }
  });

  const first = () => Math.max(0, Math.floor(scrollTop() / rowHeight()) - OVERSCAN);
  const last = () =>
    Math.min(total(), Math.ceil((scrollTop() + viewport()) / rowHeight()) + OVERSCAN);

  // Fetch the blocks the visible rows need.
  createEffect(
    () => {
      const epoch = s.epoch();
      if (target() === null || s.status() !== "stopped") {
        return { epoch, missing: [] as bigint[] };
      }
      const starts: bigint[] = [];
      for (let block = Math.floor(first() / BLOCK); block * BLOCK < last(); block++) {
        starts.push(base() + BigInt(block * BLOCK * ROW));
      }
      return { epoch, missing: starts.filter((each) => blocks().get(each)?.epoch !== epoch) };
    },
    ({ epoch, missing }) => {
      for (const start of missing) {
        setBlocks((now) =>
          new Map(now).set(start, { epoch, bytes: now.get(start)?.bytes ?? null }),
        );
        const got = (bytes: Uint8Array) =>
          setBlocks((now) =>
            now.get(start)?.epoch === epoch ? new Map(now).set(start, { epoch, bytes }) : now,
          );
        s.request("readMemory", { memoryReference: hex(start), count: BLOCK * ROW }).then(
          (reply) => got(reply.bytes ?? new Uint8Array()),
          () => {
            // Refused because the program moved on, it says nothing about the memory.
            if (s.status() === "stopped") {
              got(new Uint8Array());
            }
          },
        );
      }
    },
  );

  const rows = createMemo(() => {
    const out = [];
    for (let row = first(); row < last(); row++) {
      const block = Math.floor(row / BLOCK);
      const start = base() + BigInt(block * BLOCK * ROW);
      const found = blocks().get(start);
      const bytes = found?.bytes ?? new Uint8Array();
      const offset = (row - block * BLOCK) * ROW;
      const [dumped] = dumpRows(start + BigInt(offset), bytes.subarray(offset), 1);
      if (dumped) {
        out.push({ index: row, ...dumped, loading: !found?.bytes });
      }
    }
    return out;
  });

  const byteAt = (address: bigint): number | null => {
    const offset = address - base();
    if (offset < 0n) {
      return null;
    }
    const block = offset / BigInt(BLOCK * ROW);
    const found = blocks().get(base() + block * BigInt(BLOCK * ROW));
    const index = Number(offset % BigInt(BLOCK * ROW));
    return found?.bytes?.[index] ?? null;
  };

  const readings = createMemo(() => {
    const at = selected();
    if (at === null) {
      return [];
    }
    const bytes: number[] = [];
    for (let each = 0; each < width(); each++) {
      const byte = byteAt(at + BigInt(each));
      if (byte === null) {
        return [];
      }
      bytes.push(byte);
    }
    return readAs(bytes);
  });

  const writable = () => s.canControl() && !s.core() && s.shownStatus() === "stopped";

  const write = (event: SubmitEvent) => {
    event.preventDefault();
    const at = selected();
    const form = event.currentTarget as HTMLFormElement;
    const text = new FormData(form).get("bytes");
    const bytes = typeof text === "string" ? parseBytes(text) : null;
    if (at === null || bytes === null) {
      toast({ message: "Type bytes as hex pairs, such as de ad be ef", tone: "err" });
      return;
    }
    const send = async () => {
      try {
        await s.request("writeMemory", { memoryReference: hex(at), data: base64(bytes) });
        form.reset();
        toast({ message: `Wrote ${bytes.length} bytes at ${hex(at)}`, tone: "ok" });
      } catch (error) {
        toast({ message: message(error), tone: "err" });
      }
    };
    send().catch(() => {});
  };

  const onKey = (event: KeyboardEvent) => {
    const step = STEPS[event.key];
    const at = selected();
    if (step === undefined || at === null) {
      return;
    }
    event.preventDefault();
    const next = at + BigInt(step);
    if (next < base() || next >= base() + BigInt(total() * ROW)) {
      return;
    }
    setSelected(next);
    // Keep the selected byte on screen, or its row is not drawn and nothing is announced.
    if (scroller) {
      const height = rowHeight();
      const top = Number((rowStart(next) - base()) / BigInt(ROW)) * height;
      if (top < scroller.scrollTop) {
        scroller.scrollTop = top;
      } else if (top + height > scroller.scrollTop + scroller.clientHeight) {
        scroller.scrollTop = top + height - scroller.clientHeight;
      }
    }
  };

  onSettled(() => {
    if (!scroller) {
      return;
    }
    const observer = new ResizeObserver(() => {
      if (scroller) {
        setViewport(scroller.clientHeight);
      }
      measure();
    });
    observer.observe(scroller);
    if (sizer) {
      observer.observe(sizer);
    }
    return () => observer.disconnect();
  });

  return (
    <div class={styles.pane}>
      <form
        class={styles.toolbar}
        onSubmit={(event) => {
          event.preventDefault();
          const text = new FormData(event.currentTarget).get("at");
          if (typeof text === "string" && text.trim() !== "") {
            go(text.trim());
          }
        }}
      >
        <input
          ref={(node) => {
            input = node;
          }}
          class={[styles.input, styles.grow, styles.mono]}
          name="at"
          aria-label="Address or expression"
          placeholder="0x7ffd… or an expression, such as &record"
          autocomplete="off"
        />
        <Button type="submit" disabled={s.shownStatus() !== "stopped"}>
          Go
        </Button>
      </form>
      <Show when={failure()}>
        <p class={[styles.empty, styles.error]} role="alert">
          {failure()}
        </p>
      </Show>
      <Show when={target() === null && !failure()}>
        <p class={styles.empty}>
          {s.shownStatus() === "stopped"
            ? "Type an address or an expression, or press Mem on a value."
            : "Memory shows when the program stops."}
        </p>
      </Show>
      <div
        ref={(node) => {
          scroller = node;
        }}
        class={[styles.scroll, own.dump]}
        hidden={target() === null}
        tabindex="0"
        role="grid"
        aria-label="Memory"
        aria-activedescendant={selected() === null ? undefined : `mem-${selected()?.toString(16)}`}
        onScroll={(event) => setScrollTop(event.currentTarget.scrollTop)}
        onKeyDown={onKey}
      >
        <div style={{ height: `${total() * rowHeight()}px`, position: "relative" }}>
          <div
            ref={(node) => {
              sizer = node;
            }}
            class={own.line}
            style={{ visibility: "hidden" }}
            aria-hidden="true"
          >
            0
          </div>
          <For each={rows()} keyed={(row) => row.index}>
            {(row) => (
              <div
                class={own.line}
                role="row"
                style={{ top: `${row().index * rowHeight()}px` }}
                data-address={hex(row().address)}
              >
                <span class={own.address} role="rowheader">
                  {row().address.toString(16).padStart(12, "0")}
                </span>
                <span class={own.hex}>
                  <For each={row().bytes}>
                    {(byte, column) => {
                      const address = () => row().address + BigInt(column());
                      const chosen = () => {
                        const at = selected();
                        return at !== null && address() >= at && address() < at + BigInt(width());
                      };
                      return (
                        // The grid keeps focus and takes the keys; a click only picks a byte.
                        // A cell that took focus would lose it once scrolled out and unmade.
                        // oxlint-disable-next-line jsx-a11y/click-events-have-key-events
                        <span
                          id={`mem-${address().toString(16)}`}
                          role="gridcell"
                          tabindex="-1"
                          class={[
                            own.byte,
                            { [own.chosen ?? ""]: chosen(), [own.unread ?? ""]: byte === null },
                          ]}
                          aria-selected={chosen() ? "true" : "false"}
                          onMouseDown={(event) => event.preventDefault()}
                          onClick={() => {
                            setSelected(address());
                            scroller?.focus();
                          }}
                        >
                          {byte === null
                            ? row().loading
                              ? "··"
                              : "??"
                            : byte.toString(16).padStart(2, "0")}
                        </span>
                      );
                    }}
                  </For>
                </span>
                <span class={own.ascii} aria-hidden="true">
                  {row()
                    .bytes.map((byte) => printable(byte))
                    .join("")}
                </span>
              </div>
            )}
          </For>
        </div>
      </div>
      <Show when={target() !== null && selected() !== null}>
        <div class={own.inspector}>
          <label class={styles.subtle}>
            Read
            <select
              class={styles.input}
              value={String(width())}
              onChange={(event) => setWidth(Number(event.currentTarget.value))}
            >
              <For each={[1, 2, 4, 8]}>{(each) => <option value={each}>{each} bytes</option>}</For>
            </select>
            at <span class={styles.mono}>{hex(selected() ?? 0n)}</span>
          </label>
          <Show
            when={readings().length > 0}
            fallback={<span class={styles.error}>These bytes cannot be read.</span>}
          >
            <dl class={own.readings} aria-label="Selected bytes">
              <For each={readings()}>
                {(reading) => (
                  <div>
                    <dt>{reading.as}</dt>
                    <dd class={styles.mono}>{reading.text}</dd>
                  </div>
                )}
              </For>
            </dl>
          </Show>
          <Show when={writable()}>
            <form class={own.write} onSubmit={write}>
              <input
                class={[styles.input, styles.mono]}
                name="bytes"
                aria-label="Bytes to write"
                placeholder="de ad be ef"
                autocomplete="off"
              />
              <Button type="submit">Write</Button>
            </form>
          </Show>
        </div>
      </Show>
    </div>
  );
}
