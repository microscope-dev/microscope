(() => {
  const MAX_MODULE_BYTES = 4 * 1024 * 1024;
  const MAX_ANSWER_BYTES = 64 * 1024 * 1024;
  const MAX_TEXT = 4096;
  const MAX_CACHED = 64;
  const lossy = new TextDecoder("utf-8");
  const cache = new Map();

  function compiled(digest, wasm) {
    const hit = cache.get(digest);
    if (hit !== undefined) {
      cache.delete(digest);
      cache.set(digest, hit);
      return hit;
    }
    if (!(wasm instanceof Uint8Array)) {
      throw new TypeError("missing WebAssembly module bytes");
    }
    if (wasm.byteLength === 0 || wasm.byteLength > MAX_MODULE_BYTES) {
      throw new Error(`WebAssembly module exceeds ${MAX_MODULE_BYTES} bytes`);
    }
    const module = new WebAssembly.Module(wasm);
    const imports = WebAssembly.Module.imports(module);
    if (imports.length > 0) {
      throw new Error(
        `visualizer modules may not import host functions (found \`${imports[0].module}.${imports[0].name}\`)`,
      );
    }
    const names = visualizerNames(module);
    const entry = { module, names };
    if (cache.size >= MAX_CACHED) {
      cache.delete(cache.keys().next().value);
    }
    cache.set(digest, entry);
    return entry;
  }

  function readPanic(instance, memory) {
    if (typeof instance.exports.last_panic !== "function") return null;
    try {
      const packed = BigInt.asUintN(64, instance.exports.last_panic());
      const ptr = Number(packed >> 32n);
      const len = Math.min(Number(packed & 0xffff_ffffn), MAX_TEXT);
      if (len === 0 || ptr + len > memory.buffer.byteLength) return null;
      const text = lossy.decode(new Uint8Array(memory.buffer, ptr, len)).trim();
      return text.length === 0 ? null : text;
    } catch {
      return null;
    }
  }

  function runDraw(id, name, digest, wasm, input) {
    const { module, names } = compiled(digest, wasm);
    const which = names.indexOf(name);
    if (which === -1) {
      throw new Error(`module does not export visualizer \`${name}\``);
    }
    const instance = new WebAssembly.Instance(module, {});
    const { memory, reserve, draw } = instance.exports;
    if (!(memory instanceof WebAssembly.Memory)) {
      throw new TypeError("module does not export `memory`");
    }
    if (typeof reserve !== "function") {
      throw new TypeError("module does not export `reserve`");
    }
    if (typeof draw !== "function") {
      throw new TypeError("module does not export `draw`");
    }
    const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
    const ptr = reserve(bytes.byteLength) >>> 0;
    if (ptr + bytes.byteLength > memory.buffer.byteLength) {
      throw new Error("`reserve` returned a slice outside guest memory");
    }
    new Uint8Array(memory.buffer, ptr, bytes.byteLength).set(bytes);
    let packed;
    try {
      packed = BigInt.asUintN(64, draw(which));
    } catch (error) {
      const panic = readPanic(instance, memory);
      throw new Error(panic ?? (error instanceof Error ? error.message : String(error)), {
        cause: error,
      });
    }
    const outPtr = Number(packed >> 32n);
    const outLen = Number(packed & 0xffff_ffffn);
    if (outLen > MAX_ANSWER_BYTES || outPtr + outLen > memory.buffer.byteLength) {
      throw new Error("answer slice lies outside guest memory");
    }
    const out = new Uint8Array(memory.buffer, outPtr, outLen).slice();
    self.postMessage({ type: "drawn", id, bytes: out }, [out.buffer]);
  }

  self.addEventListener("message", (event) => {
    const message = event.data;
    if (message?.type !== "draw") return;
    try {
      runDraw(message.id, message.name, message.digest, message.wasm, message.input);
    } catch (error) {
      const text = error instanceof Error ? error.message : String(error);
      // oxlint-disable-next-line unicorn/require-post-message-target-origin -- worker postMessage has no targetOrigin
      self.postMessage({ type: "error", id: message.id, message: text.slice(0, MAX_TEXT) });
    }
  });
})();
