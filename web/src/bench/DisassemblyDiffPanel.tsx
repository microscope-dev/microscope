import { createEffect, createSignal, For, Show } from "solid-js";

import { getJson } from "../api";
import { type DisasmDiffResponse, type DisasmSide, formatNs } from "./model";

import styles from "./bench.module.css";

interface Props {
  caseIndex: number;
  candidateIndex: number;
  symbol: string;
  baseSymbol?: string | undefined;
}

async function fetchDisasm(params: {
  caseIndex: number;
  candidateIndex: number;
  symbol: string;
  baseSymbol?: string | undefined;
}): Promise<DisasmDiffResponse> {
  const query = new URLSearchParams({
    case: String(params.caseIndex),
    candidate: String(params.candidateIndex),
    symbol: params.symbol,
  });
  if (params.baseSymbol) {
    query.set("base_symbol", params.baseSymbol);
  }
  return (await getJson(`/api/bench/disassemble?${query.toString()}`)) as DisasmDiffResponse;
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
          <div class={styles.disasmList}>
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
        )}
      </Show>
    </div>
  );
}

export function DisassemblyDiffPanel(props: Props) {
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal("");
  const [data, setData] = createSignal<DisasmDiffResponse | null>(null);

  createEffect(
    () => ({
      caseIndex: props.caseIndex,
      candidateIndex: props.candidateIndex,
      symbol: props.symbol,
      baseSymbol: props.baseSymbol,
    }),
    (params) => {
      let cancelled = false;
      setLoading(true);
      setError("");
      setData(null);
      const load = async () => {
        try {
          const result = await fetchDisasm(params);
          if (!cancelled) setData(result);
        } catch (reason: unknown) {
          if (!cancelled) setError(String(reason));
        } finally {
          if (!cancelled) setLoading(false);
        }
      };
      void load();
      return () => {
        cancelled = true;
      };
    },
  );

  return (
    <section class={styles.card} aria-label="Disassembly diff">
      <div class={styles.cardHeader}>
        <h2>Disassembly diff: {props.symbol}</h2>
      </div>
      <Show when={loading()}>
        <p class={styles.muted}>Loading disassembly…</p>
      </Show>
      <Show when={error()}>{(err) => <p role="alert">{err()}</p>}</Show>
      <Show when={data()}>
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
