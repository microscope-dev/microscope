(() => {
  const POOL = 4;
  const MAX_MODULES = 64;
  let url = null;
  let port = null;
  const pool = [];
  const modules = new Map();

  function spawn() {
    const worker = new Worker(url);
    const entry = { worker, digests: new Set(), busy: false, card: null, id: null, digest: null };
    worker.addEventListener("message", (event) => {
      const data = event.data;
      if (!pool.includes(entry)) return;
      const card = entry.card;
      const id = entry.id;
      const digest = entry.digest;
      if (data?.type === "drawn" && data.bytes instanceof Uint8Array) {
        if (digest !== null) entry.digests.add(digest);
        entry.busy = false;
        entry.card = null;
        entry.id = null;
        entry.digest = null;
        port.postMessage({ type: "drawn", card, id, bytes: data.bytes }, [data.bytes.buffer]);
      } else {
        const message = typeof data?.message === "string" ? data.message : "the visualizer failed";
        recycle(entry);
        port.postMessage({ type: "error", card, id, message });
      }
    });
    worker.addEventListener("error", (event) => {
      event.preventDefault();
      if (!pool.includes(entry)) return;
      const card = entry.card;
      const id = entry.id;
      const message = event.message || "the worker failed";
      recycle(entry);
      if (card !== null) {
        port.postMessage({ type: "error", card, id, message });
      }
    });
    pool.push(entry);
    return entry;
  }

  function recycle(entry) {
    const at = pool.indexOf(entry);
    if (at !== -1) pool.splice(at, 1);
    entry.worker.terminate();
    if (url !== null && POOL > pool.length) spawn();
  }

  function release(card) {
    for (const entry of pool.slice()) {
      if (entry.busy && entry.card === card) {
        recycle(entry);
      }
    }
  }

  function pick(digest) {
    const warm = pool.find((entry) => !entry.busy && entry.digests.has(digest));
    if (warm !== undefined) return warm;
    const idle = pool.find((entry) => !entry.busy);
    return idle === undefined ? spawn() : idle;
  }

  function remember(digest, wasm) {
    if (wasm instanceof Uint8Array) {
      if (modules.has(digest)) {
        modules.delete(digest);
      } else if (modules.size >= MAX_MODULES) {
        modules.delete(modules.keys().next().value);
      }
      modules.set(digest, wasm);
      return wasm;
    }
    return modules.get(digest) ?? null;
  }

  function receive(event) {
    const message = event.data;
    if (message?.type === "draw") {
      release(message.card);
      const bytes = remember(message.digest, message.wasm);
      const entry = pick(message.digest);
      entry.busy = true;
      entry.card = message.card;
      entry.id = message.id;
      entry.digest = message.digest;
      const needsWasm = !entry.digests.has(message.digest);
      const wasm = needsWasm ? bytes : null;
      const transfer = message.input instanceof Uint8Array ? [message.input.buffer] : [];
      entry.worker.postMessage(
        {
          type: "draw",
          id: message.id,
          name: message.name,
          digest: message.digest,
          wasm,
          input: message.input,
        },
        transfer,
      );
    } else if (message?.type === "release") {
      release(message.card);
    }
  }

  window.addEventListener("message", function hello(event) {
    if (
      event.source !== window.parent ||
      port !== null ||
      !(event.ports[0] instanceof MessagePort)
    ) {
      return;
    }
    window.removeEventListener("message", hello);
    url = URL.createObjectURL(new Blob([WORKER_SOURCE], { type: "text/javascript" }));
    while (POOL > pool.length) spawn();
    port = event.ports[0];
    port.addEventListener("message", receive);
    port.start();
    port.postMessage({ type: "ready" });
  });
})();
