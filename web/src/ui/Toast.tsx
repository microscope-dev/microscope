import { createSignal, For, Show } from "solid-js";

import styles from "./Toast.module.css";

export type ToastTone = "info" | "ok" | "err";

export async function copy(label: string, value: string) {
  try {
    await navigator.clipboard.writeText(value);
    toast({ message: `Copied ${label}.`, tone: "ok" });
  } catch {
    toast({ message: `Could not copy ${label}.`, tone: "err" });
  }
}

export interface ToastOptions {
  message: string;
  tone?: ToastTone;
  action?: { label: string; run: () => void };
  /** Milliseconds before it goes away by itself; 0 keeps it until dismissed. */
  timeout?: number;
}

interface Shown extends ToastOptions {
  id: number;
}

const DEFAULT_TIMEOUT = 6_000;

const [toasts, setToasts] = createSignal<readonly Shown[]>([]);
const timers = new Map<number, ReturnType<typeof setTimeout>>();
let next = 0;

export function dismissToast(id: number): void {
  clearTimeout(timers.get(id));
  timers.delete(id);
  setToasts((shown) => shown.filter((each) => each.id !== id));
}

export function toast(options: ToastOptions): number {
  next += 1;
  const id = next;
  setToasts((shown) => [...shown, { ...options, id }]);
  const timeout = options.timeout ?? DEFAULT_TIMEOUT;
  if (timeout > 0) {
    timers.set(
      id,
      setTimeout(() => dismissToast(id), timeout),
    );
  }
  return id;
}

export function clearToasts(): void {
  for (const id of timers.keys()) {
    clearTimeout(timers.get(id));
  }
  timers.clear();
  setToasts([]);
}

/** Where toasts show. Screen readers hear new ones through the polite live region. */
export function ToastRegion() {
  return (
    <section class={styles.region} aria-label="Notifications">
      <ol class={styles.list} aria-live="polite" aria-relevant="additions text">
        <For each={toasts()}>
          {(item) => (
            <li class={[styles.toast, styles[item.tone ?? "info"]]}>
              <span class={styles.message}>{item.message}</span>
              <Show when={item.action}>
                {(action) => (
                  <button
                    type="button"
                    class={styles.action}
                    onClick={() => {
                      action().run();
                      dismissToast(item.id);
                    }}
                  >
                    {action().label}
                  </button>
                )}
              </Show>
              <button
                type="button"
                class={styles.dismiss}
                aria-label="Dismiss notification"
                onClick={() => dismissToast(item.id)}
              >
                ×
              </button>
            </li>
          )}
        </For>
      </ol>
    </section>
  );
}
