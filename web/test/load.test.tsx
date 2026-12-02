import { createSignal, flush } from "solid-js";
import { expect, test } from "vitest";

import { Loaded, useLoad } from "../src/account/Frame";
import { createLoad } from "../src/profiler/async";
import { act, cleanup, render } from "./render";

function deferred() {
  let resolve: (value: string) => void = () => {
    throw new Error("not ready");
  };
  const promise = new Promise<string>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

test("useLoad keeps the latest answer when an older one arrives after it", async () => {
  const answers = [deferred(), deferred(), deferred()];
  let calls = 0;
  let reload: () => Promise<void> = () => Promise.resolve();
  const container = render(() => {
    const load = useLoad(() => {
      const next = answers[calls];
      calls += 1;
      if (!next) {
        throw new Error("too many fetches");
      }
      return next.promise;
    });
    reload = load.reload;
    return (
      <Loaded load={load} what="text">
        {(text) => <p>{text()}</p>}
      </Loaded>
    );
  });
  await Promise.resolve();
  answers[0]?.resolve("first");
  await answers[0]?.promise;
  await Promise.resolve();
  flush();
  expect(container.textContent).toBe("first");

  const older = reload();
  const newer = reload();
  answers[2]?.resolve("newer");
  await newer;
  answers[1]?.resolve("older");
  await answers[1]?.promise;
  await Promise.resolve();
  flush();
  expect(container.textContent).toBe("newer");
  // The older reload still resolves, once the newer one has landed.
  await older;
  expect(calls).toBe(3);
});

test("createLoad aborts a load once its answer cannot be shown", () => {
  const signals: AbortSignal[] = [];
  const [key, setKey] = createSignal(1);
  render(() => {
    createLoad(key, (_each, signal) => {
      signals.push(signal);
      return new Promise<never>(() => {});
    });
    return null;
  });
  expect(signals.map((each) => each.aborted)).toEqual([false]);
  act(() => setKey(2));
  expect(signals.map((each) => each.aborted)).toEqual([true, false]);
  cleanup();
  expect(signals.map((each) => each.aborted)).toEqual([true, true]);
});
