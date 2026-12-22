import { createMemo, createSignal, onCleanup, Show, untrack } from "solid-js";

import { errorMessage } from "../../auth/errors";
import { createLoad, shown } from "../../profiler/async";
import { Segmented } from "../../ui/Segmented";
import { Sandbox } from "../../visualize/sandbox";
import { profileScope } from "../focus";
import type { Frame } from "../model";
import { createProfiles } from "../profiles";
import { duration } from "../requests/span";
import type { Scope } from "../sql";
import { Visualization } from "../Visualization";
import { isOwn, ownCode } from "./code";
import type { Span } from "./model";

import styles from "./trace.module.css";

/**
 * What a span's service ran on its machine while the span was open. Samples carry no span of
 * their own, and are tagged with the agent's environment, which need not be the span's.
 */
export function SpanCpu(props: { scope: Scope; epoch: bigint; span: Span }) {
  const { span, epoch } = props;
  const profiles = createProfiles();
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => {
    profiles.dispose();
    sandbox.dispose();
  });
  const [code, setCode] = createSignal<"own" | "all">("own");

  const scope = profileScope(
    { ...untrack(() => props.scope), ...(span.host ? { host: span.host } : {}) },
    {
      span: {
        service: span.service,
        fromNs: String(epoch + BigInt(span.start)),
        toNs: String(epoch + BigInt(span.end)),
      },
    },
  );
  const sampled = BigInt(scope.fromNs ?? "0") < BigInt(scope.toNs ?? "0");
  const state = createLoad(
    () => (sampled ? scope : null),
    async (request, signal) => {
      const all = await profiles.read(request, signal);
      const own = ownCode(all, (index) => {
        const tree = profiles.analysis(all.frames[index] as Frame)?.tree;
        const key = tree?.keys[tree.key[index] ?? -1];
        return key !== undefined && isOwn(key);
      });
      return { all, own };
    },
  );
  const status = () => {
    const current = state();
    if (!sampled) return "No CPU samples";
    return current.kind === "error" ? errorMessage(current.error) : "Loading…";
  };
  return (
    <Show
      when={shown(state())}
      fallback={
        <div class={styles.none} role="status">
          {status()}
        </div>
      }
    >
      {(profile) => {
        const total = createMemo(() =>
          profile().all.frames.reduce(
            (sum, { parent, inclusive }) => (parent === null ? sum + inclusive : sum),
            0,
          ),
        );
        const tree = () => (code() === "own" && profile().own) || profile().all;
        return (
          <Show when={total() > 0} fallback={<div class={styles.none}>No CPU samples</div>}>
            <div class={styles.cpu}>
              <div class={styles.between}>
                <span>
                  {duration(total())} in {span.service}
                  {span.host ? ` on ${span.host}` : ""} during this span
                </span>
                <Show when={profile().own}>
                  <Segmented
                    label="Frames"
                    value={code()}
                    options={[
                      { value: "own", label: "Your code" },
                      { value: "all", label: "All frames" },
                    ]}
                    onChange={setCode}
                  />
                </Show>
              </div>
              <Show when={profile().all.truncated || profile().all.resolution === "coarse"}>
                <div class={styles.muted}>Some samples are missing.</div>
              </Show>
              <Visualization sandbox={sandbox} data={tree()} view="flame" select={() => {}} />
            </div>
          </Show>
        );
      }}
    </Show>
  );
}
