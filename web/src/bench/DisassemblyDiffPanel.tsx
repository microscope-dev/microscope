import { For, Show } from "solid-js";

import { getJson, isRecord } from "../api";
import { createLoad, shown } from "../profiler/async";
import { ErrorState, LoadingState } from "../ui/States";
import { type DisasmDiffResponse, type DisasmSide, formatNs } from "./model";

import styles from "./bench.module.css";

interface Props {
  caseIndex: number;
  candidateIndex: number;
  symbol: string;
  baseSymbol?: string | undefined;
}

function parseDisasmDiff(raw: unknown): DisasmDiffResponse {
  if (!isRecord(raw) || typeof raw.symbol !== "string") {
    throw new Error("GET /api/bench/disassemble returned an unexpected payload");
  }
  return raw as unknown as DisasmDiffResponse;
}

async function fetchDisasm(
  params: {
    caseIndex: number;
    candidateIndex: number;
    symbol: string;
    baseSymbol?: string | undefined;
  },
  signal: AbortSignal,
): Promise<DisasmDiffResponse> {
  const query = new URLSearchParams({
    case: String(params.caseIndex),
    candidate: String(params.candidateIndex),
    symbol: params.symbol,
  });
  if (params.baseSymbol) {
    query.set("base_symbol", params.baseSymbol);
  }
  return parseDisasmDiff(await getJson(`/api/bench/disassemble?${query.toString()}`, { signal }));
}

function DisasmColumn(props: { title: string; side: DisasmSide | null; error: string | null }) {
  return (
    <div class={styles.disasmCol}>
      <div class={styles.disasmHeader}>
        <strong>{props.title}</strong>
        <Show when={props.side}>
          {(side) => (
            <span class={styles.muted}>
              {side().module}, {formatNs(side().weight)}
            </span>
          )}
        </Show>
      </div>
      <Show when={props.error}>{(err) => <p class={styles.disasmError}>{err()}</p>}</Show>
      <Show when={props.side}>
        {(side) => (
          <Show
            when={side().instructions.length > 0}
            fallback={<p class={styles.muted}>No instructions decoded.</p>}
          >
            <div
              class={styles.disasmList}
              role="region"
              // A scrolling box takes focus so the keyboard can scroll it.
              // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
              tabindex="0"
              aria-label={`${props.title} instructions`}
            >
              <For each={side().instructions}>
                {(inst) => {
                  const hot = inst.share_pct >= 5;
                  return (
                    <div class={`${styles.disasmRow} ${hot ? styles.disasmHot : ""}`}>
                      <span class={styles.disasmPct}>
                        {inst.own > 0 ? `${inst.share_pct.toFixed(1)}%` : ""}
                      </span>
                      <span class={styles.disasmAddr}>{inst.address}</span>
                      <code class={styles.disasmText}>{inst.text}</code>
                    </div>
                  );
                }}
              </For>
            </div>
          </Show>
        )}
      </Show>
    </div>
  );
}

export function DisassemblyDiffPanel(props: Props) {
  const loaded = createLoad(
    () => ({
      caseIndex: props.caseIndex,
      candidateIndex: props.candidateIndex,
      symbol: props.symbol,
      baseSymbol: props.baseSymbol,
    }),
    fetchDisasm,
  );

  const visible = () => shown(loaded());

  return (
    <section class={styles.card} aria-label="Disassembly diff">
      <div class={styles.cardHeader}>
        <h2>Disassembly diff: {props.symbol}</h2>
      </div>
      <Show when={loaded().kind === "loading" && !visible()}>
        <LoadingState label="Loading disassembly…" />
      </Show>
      <Show
        when={(() => {
          const s = loaded();
          return s.kind === "error" ? s.error : null;
        })()}
      >
        {(err) => <ErrorState title="Could not load disassembly" error={err()} />}
      </Show>
      <Show when={visible()}>
        {(diff) => (
          <div class={styles.disasmGrid}>
            <DisasmColumn title="Baseline" side={diff().before} error={diff().before_error} />
            <DisasmColumn title="Candidate" side={diff().after} error={diff().after_error} />
          </div>
        )}
      </Show>
    </section>
  );
}
