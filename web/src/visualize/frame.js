(() => {
  let url;

  const cards = new Map();
  let port = null;

  function assert(condition, message) {
    if (!condition) {
      throw new Error(`assertion failed: ${message}`);
    }
  }

  function release(card) {
    cards.get(card)?.terminate();
    cards.delete(card);
  }

  function start(card, renderer) {
    assert(!cards.has(card), "a card's worker starts once it has none");
    const worker = new Worker(url);
    worker.addEventListener("message", (event) => {
      if (cards.get(card) !== worker) {
        return;
      }
      const data = event.data;
      port.postMessage({ ...data, card }, moving(data));
      // A draw's worker lives for that draw alone, so nothing it left behind runs on.
      if (data?.type === "visualization" || (data?.type === "error" && data.id !== null)) {
        release(card);
      }
    });
    worker.addEventListener("error", (event) => {
      event.preventDefault();
      if (cards.get(card) === worker) {
        port.postMessage({
          type: "error",
          card,
          id: null,
          error: {
            message: event.message || "the worker failed",
            file: null,
            line: null,
            column: null,
          },
        });
      }
    });
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker's postMessage takes no target origin
    worker.postMessage({ type: "load", source: renderer.source, name: renderer.name });
    cards.set(card, worker);
    return worker;
  }

  /** The images a message carries, which move to the page rather than copy. */
  function moving(data) {
    return Array.isArray(data?.images)
      ? data.images.filter((image) => image instanceof ImageBitmap)
      : [];
  }

  function receive(event) {
    const message = event.data;
    if (message?.type === "draw") {
      release(message.card);
      const worker = start(message.card, message.renderer);
      const { id, input, context } = message;
      // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker's postMessage takes no target origin
      worker.postMessage({ type: "draw", id, input, context });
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
    // Keep the SES distribution intact and out of the application's realm.
    url = URL.createObjectURL(
      new Blob([event.data.ses, "\n;", WORKER_SOURCE], { type: "text/javascript" }),
    );
    port = event.ports[0];
    port.addEventListener("message", receive);
    port.start();
    port.postMessage({ type: "ready" });
  });
})();
