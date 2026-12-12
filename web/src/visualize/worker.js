(() => {
  // Keep what this file needs before lockDown() removes everything not in KEEP.
  const post = self.postMessage.bind(self);
  const listen = self.addEventListener.bind(self);
  const later = self.setTimeout.bind(self);
  const { addEventListener } = EventTarget.prototype;
  const evaluate = self.eval;
  const { defineProperty, freeze, getOwnPropertyDescriptor, getPrototypeOf, keys } = Object;
  const { apply, deleteProperty, ownKeys } = Reflect;
  const Failure = Error;
  const { isArray } = Array;
  const { isFinite: finite, isInteger: integer } = Number;
  // A renderer can replace any prototype's methods, so the worker's own code calls these.
  const { then } = Promise.prototype;
  const { slice } = String.prototype;
  const Collection = Set;
  const { add: setAdd, has: setHas } = Set.prototype;
  const typedArray = getPrototypeOf(Uint8Array.prototype);
  const kindOf = getOwnPropertyDescriptor(typedArray, Symbol.toStringTag).get;
  const lengthOf = getOwnPropertyDescriptor(typedArray, "length").get;
  const widthOf = getOwnPropertyDescriptor(ImageBitmap.prototype, "width").get;
  const heightOf = getOwnPropertyDescriptor(ImageBitmap.prototype, "height").get;
  const { close: closeBitmap } = ImageBitmap.prototype;

  function assert(condition, message) {
    if (!condition) {
      throw new Failure(`assertion failed: ${message}`);
    }
  }

  const KEEP = new Set([
    "AggregateError",
    "Array",
    "ArrayBuffer",
    "AsyncDisposableStack",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Boolean",
    "DataView",
    "Date",
    "DisposableStack",
    "Error",
    "EvalError",
    "FinalizationRegistry",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "Function",
    "Infinity",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "Intl",
    "Iterator",
    "JSON",
    "Map",
    "Math",
    "NaN",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "RangeError",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "Set",
    "String",
    "SuppressedError",
    "Symbol",
    "SyntaxError",
    "TypeError",
    "URIError",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "WeakMap",
    "WeakRef",
    "WeakSet",
    "decodeURI",
    "decodeURIComponent",
    "encodeURI",
    "encodeURIComponent",
    "escape",
    "eval",
    "globalThis",
    "isFinite",
    "isNaN",
    "parseFloat",
    "parseInt",
    "undefined",
    "unescape",
    "clearInterval",
    "clearTimeout",
    "queueMicrotask",
    "setInterval",
    "setTimeout",
    "structuredClone",
    "console",
    "TextDecoder",
    "TextEncoder",
    "CanvasGradient",
    "CanvasPattern",
    "DOMMatrix",
    "DOMMatrixReadOnly",
    "DOMPoint",
    "DOMPointReadOnly",
    "DOMQuad",
    "DOMRect",
    "DOMRectReadOnly",
    "ImageBitmap",
    "ImageBitmapRenderingContext",
    "ImageData",
    "OffscreenCanvas",
    "OffscreenCanvasRenderingContext2D",
    "Path2D",
    "TextMetrics",
    "WebGL2RenderingContext",
    "WebGLActiveInfo",
    "WebGLBuffer",
    "WebGLContextEvent",
    "WebGLFramebuffer",
    "WebGLProgram",
    "WebGLQuery",
    "WebGLRenderbuffer",
    "WebGLRenderingContext",
    "WebGLSampler",
    "WebGLShader",
    "WebGLShaderPrecisionFormat",
    "WebGLSync",
    "WebGLTexture",
    "WebGLTransformFeedback",
    "WebGLUniformLocation",
    "WebGLVertexArrayObject",
    "microscope",
  ]);

  function lockDown() {
    let holder = globalThis;
    while (holder !== null && holder !== Object.prototype) {
      for (const name of ownKeys(holder)) {
        if (typeof name === "string" && KEEP.has(name)) {
          continue;
        }
        if (name === "constructor" && holder !== globalThis) {
          continue;
        }
        if (deleteProperty(holder, name)) {
          continue;
        }

        const kept = getOwnPropertyDescriptor(holder, name);
        if (kept === undefined || typeof kept.value === "number") {
          continue;
        }
        throw new Error(`the sandbox cannot remove ${String(name)}`);
      }
      holder = getPrototypeOf(holder);
    }
  }

  function place(error, file) {
    const stack = typeof error?.stack === "string" ? error.stack : "";
    const escaped = file.replaceAll(/[.*+?^${}()|[\]\\]/gu, "\\$&");
    const found = new RegExp(`${escaped}:(\\d+):(\\d+)`, "u").exec(stack);
    if (found) {
      return { file, line: Number(found[1]), column: Number(found[2]) };
    }

    if (typeof error?.lineNumber === "number") {
      return { file, line: error.lineNumber, column: (error.columnNumber ?? 0) + 1 };
    }
    return { file, line: null, column: null };
  }

  function failure(error, file) {
    let message;
    try {
      message =
        error instanceof Error ? `${error.name}: ${error.message}` : `threw ${String(error)}`;
    } catch {
      message = "threw a value that cannot be shown";
    }
    // A renderer's message could be any length, and the page shows it whole.
    return { message: apply(slice, message, [0, MOST_TEXT]), ...place(error, file) };
  }

  let drawer = null;
  let starter = null;
  let theme = freeze({});

  function shape(type) {
    return (properties) => ({ ...properties, type });
  }

  function same(a, b) {
    if (Object.is(a, b)) {
      return true;
    }
    if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) {
      return false;
    }
    if (ArrayBuffer.isView(a) || ArrayBuffer.isView(b)) {
      if (!ArrayBuffer.isView(a) || !ArrayBuffer.isView(b)) {
        return false;
      }
      if (getPrototypeOf(a) !== getPrototypeOf(b) || a.length !== b.length) {
        return false;
      }
      for (let i = 0; i < a.length; i++) {
        if (!Object.is(a[i], b[i])) {
          return false;
        }
      }
      return true;
    }
    if (Array.isArray(a) !== Array.isArray(b)) {
      return false;
    }
    const names = keys(a);
    if (names.length !== keys(b).length) {
      return false;
    }
    return names.every((name) => Object.hasOwn(b, name) && same(a[name], b[name]));
  }

  function oklab(color) {
    const digits = /^#([0-9a-f]{3}|[0-9a-f]{6})$/iu.exec(color)?.[1];
    if (digits === undefined) {
      throw new TypeError(`microscope.color.scale takes #rgb or #rrggbb colors, not ${color}`);
    }
    const full = digits.length === 3 ? [...digits].map((digit) => digit + digit).join("") : digits;
    const [r, g, b] = [0, 2, 4].map((at) => {
      const value = Number.parseInt(full.slice(at, at + 2), 16) / 255;
      return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
    });
    const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    return [
      0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
      1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
      0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
    ];
  }

  function hex([L, a, b]) {
    const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
    const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
    const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3;
    const linear = [
      4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
      -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
      -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ];
    return `#${linear
      .map((value) => {
        const clamped = Math.min(1, Math.max(0, value));
        const encoded =
          clamped <= 0.0031308 ? clamped * 12.92 : 1.055 * clamped ** (1 / 2.4) - 0.055;
        return Math.round(encoded * 255)
          .toString(16)
          .padStart(2, "0");
      })
      .join("")}`;
  }

  function scale(t, from, to) {
    const amount = Number.isFinite(t) ? Math.min(1, Math.max(0, t)) : 0;
    const start = oklab(from);
    const end = oklab(to);
    return hex(start.map((value, index) => value + (end[index] - value) * amount));
  }

  function image(properties) {
    const { canvas, ...rest } = properties ?? {};
    if (canvas === undefined) {
      return { ...rest, type: "image" };
    }
    if (!(canvas instanceof OffscreenCanvas)) {
      throw new TypeError("microscope.image's canvas must be an OffscreenCanvas");
    }
    return { ...rest, type: "image", rendered: canvas.transferToImageBitmap() };
  }

  const MOST_TEXT = 4096;
  const text = (value) => String(value).slice(0, MOST_TEXT);

  const asked = {
    __proto__: null,
    caption: null,
    hint: null,
    select: null,
    redraw: null,
    animate: null,
  };
  let handling = false;
  let flushLater = false;

  /** Coalesces outbound live messages per kind so rapid renderer calls do not trip Sandbox's rate watchdog. */
  function ask(kind, message) {
    assert(kind in asked, "asked for a known kind");
    if (starter === null) {
      return;
    }
    asked[kind] = message;
    if (!handling && !flushLater) {
      flushLater = true;
      later(flush, 0);
    }
  }

  const KINDS = freeze(["caption", "hint", "select", "redraw", "animate"]);

  function flush() {
    flushLater = false;

    for (let index = 0; index < KINDS.length; index++) {
      const kind = KINDS[index];
      const message = asked[kind];
      if (message !== null) {
        asked[kind] = null;
        post(message);
      }
    }
  }

  const microscope = freeze({
    draw(render) {
      if (typeof render !== "function") {
        throw new TypeError("microscope.draw takes a function");
      }
      if (drawer !== null || starter !== null) {
        throw new Error("a renderer calls microscope.draw or microscope.live once");
      }
      drawer = render;
    },
    live(start) {
      if (typeof start !== "function") {
        throw new TypeError("microscope.live takes a function");
      }
      if (drawer !== null || starter !== null) {
        throw new Error("a renderer calls microscope.draw or microscope.live once");
      }
      starter = start;
    },
    redraw() {
      ask("redraw", { type: "redraw" });
    },
    animate(on) {
      ask("animate", { type: "animate", on: on === true });
    },
    caption(value) {
      ask("caption", { type: "caption", text: text(value) });
    },
    hint(value) {
      ask("hint", {
        type: "hint",
        text: value === null || value === undefined ? null : text(value),
      });
    },
    select(path) {
      ask("select", { type: "select", path: text(path) });
    },
    picture: shape("picture"),
    rect: shape("rect"),
    circle: shape("circle"),
    line: shape("line"),
    polyline: shape("polyline"),
    polygon: shape("polygon"),
    path: shape("path"),
    text: shape("text"),
    group: shape("group"),
    image,
    get theme() {
      return theme;
    },
    same,
    color: freeze({ scale }),
  });

  let file = "renderer.js";

  function load(source, name) {
    file = `${name}.js`;
    try {
      evaluate(`${source}\n//# sourceURL=${file}`);
    } catch (error) {
      return failure(error, file);
    }
    if (drawer === null && starter === null) {
      return {
        message: "the renderer never calls microscope.draw or microscope.live",
        file,
        line: null,
        column: null,
      };
    }
    return null;
  }

  function given(context) {
    theme = freeze({ ...context.palette, series: freeze([...context.palette.series]) });
    const { palette: _, ...rest } = context;
    return freeze(rest);
  }

  let canvas = null;
  let handlers = null;

  // The page shows frames no bigger, as LiveDrawing sizes them.
  const MOST_LIVE_SIDE = 4096;

  let queue = Promise.resolve();

  function lost(event) {
    event.preventDefault?.();
    post({ type: "lost" });
  }

  async function live(message) {
    assert(starter !== null, "live message without microscope.live");
    assert(drawer === null, "live renderer also has microscope.draw");
    switch (message.type) {
      case "live-start": {
        canvas = new OffscreenCanvas(message.size.width, message.size.height);

        addEventListener.call(canvas, "webglcontextlost", lost);
        addEventListener.call(canvas, "contextlost", lost);
        handlers = (await starter(canvas, message.input, given(message.context))) ?? {};
        return;
      }
      case "update":
        await handlers?.update?.(message.input, given(message.context));
        return;
      case "resize":
        canvas.width = message.width;
        canvas.height = message.height;
        await handlers?.resize?.(message.width, message.height);
        return;
      case "pointer":
        await handlers?.pointer?.(freeze({ ...message.event }));
        return;
      case "key":
        await handlers?.key?.(freeze({ ...message.event }));
        return;
      case "frame": {
        await handlers?.frame?.(message.time);

        flush();
        let bitmap;
        try {
          bitmap = canvas.transferToImageBitmap();
        } catch {
          post({ type: "frame", bitmap: null });
          return;
        }
        const width = apply(widthOf, bitmap, []);
        const height = apply(heightOf, bitmap, []);
        if (width > MOST_LIVE_SIDE || height > MOST_LIVE_SIDE) {
          apply(closeBitmap, bitmap, []);
          const refused = `the canvas is ${width} × ${height}; a live drawing is at most ${MOST_LIVE_SIDE} pixels a side`;
          post({
            type: "error",
            id: null,
            error: { message: refused, file, line: null, column: null },
          });
          return;
        }
        post({ type: "frame", bitmap }, [bitmap]);
      }
    }
  }

  const LIVE = new Set(["live-start", "update", "resize", "pointer", "key", "frame"]);

  const MOST_SHAPES = 100_000;
  const MOST_POINTS = 4_000_000;
  const MOST_PIXELS = 16 * 1024 * 1024;
  const MOST_CHARACTERS = 8 * 1024 * 1024;
  const MOST_DEPTH = 32;
  const MOST_SIDE = 32_768;
  const MOST_KEYS = 64;
  const MOST_DASHES = 32;
  const MOST_BIGINT = 2n ** 64n;

  // Every property a picture or a shape may have; the page names any other, so the copy keeps
  // its name but not its value.
  const KNOWN = freeze({
    __proto__: null,
    ...Object.fromEntries(
      (
        "type width height shapes caption bands x y radius r x1 y1 x2 y2 points d text size weight " +
        "family anchor baseline scale rotate pixels columns rows rendered smooth " +
        "fill stroke strokeWidth opacity dash title select"
      )
        .split(" ")
        .map((name) => [name, true]),
    ),
  });
  const FLOATS = freeze({ __proto__: null, Float32Array, Float64Array });
  const BYTES = freeze({ __proto__: null, Uint8Array, Uint8ClampedArray });

  // Thrown, never by a renderer, when a picture breaks a budget; the reason is in refusal.
  const REFUSE = freeze({});
  let refusal = "";

  function refuse(message) {
    refusal = message;
    throw REFUSE;
  }

  /** Sets an array's element as its own, past any setter a renderer put on Array.prototype. */
  function put(list, index, value) {
    defineProperty(list, index, {
      __proto__: null,
      value,
      writable: true,
      enumerable: true,
      configurable: true,
    });
  }

  /** A list's length as a whole number, however the renderer made it. */
  function sizeOf(list) {
    const length = list.length;
    return typeof length === "number" && length >= 0 ? length - (length % 1) : 0;
  }

  function typedOf(value, allowed) {
    const kind = apply(kindOf, value, []);
    return kind === undefined ? undefined : allowed[kind];
  }

  /**
   * Copies a picture into fresh plain objects and arrays, reading each property once, under the
   * page's budgets. The page checks the copy again, but a picture this big would hold up its
   * thread just to arrive, and a getter could hand structured clone something other than what
   * was checked. Only the copy leaves the worker; its images move rather than copy.
   */
  function sanitize(value, rowCount) {
    const totals = { __proto__: null, shapes: 0, points: 0, pixels: 0, characters: 0 };
    const images = [];
    const moved = new Collection();

    const characters = (count) => {
      totals.characters += count;
      if (totals.characters > MOST_CHARACTERS) {
        refuse(`the picture holds more than ${MOST_CHARACTERS} characters of text`);
      }
    };
    const pixels = (count) => {
      totals.pixels += count;
      if (totals.pixels > MOST_PIXELS) {
        refuse(`the picture's images hold more than ${MOST_PIXELS} pixels`);
      }
    };
    const points = (count) => {
      totals.points += count;
      if (totals.points > MOST_POINTS) {
        refuse(`the picture has more than ${MOST_POINTS / 2} points`);
      }
    };

    // Anything else stands in as an empty object or array, which the page names as wrong.
    const scalar = (item) => {
      switch (typeof item) {
        case "string":
          characters(item.length);
          return item;
        case "number":
        case "boolean":
        case "undefined":
          return item;
        case "bigint":
          return item >= -MOST_BIGINT && item <= MOST_BIGINT ? item : {};
        default:
          return item === null ? null : isArray(item) ? [] : {};
      }
    };
    const numbers = (item, most, where) => {
      const length = sizeOf(item);
      if (length > most) {
        refuse(`${where}: \`dash\` must be an array of at most ${MOST_DASHES} lengths`);
      }
      const copy = [];
      for (let index = 0; index < length; index++) {
        put(copy, index, scalar(item[index]));
      }
      return copy;
    };
    const coordinates = (item) => {
      const Kind = typedOf(item, FLOATS);
      if (Kind !== undefined) {
        points(apply(lengthOf, item, []));
        return new Kind(item);
      }
      if (!isArray(item)) {
        return scalar(item);
      }
      const length = sizeOf(item);
      points(length);
      return numbers(item, length, "");
    };
    const bytes = (item) => {
      const Kind = typedOf(item, BYTES);
      if (Kind === undefined) {
        return scalar(item);
      }
      pixels(apply(lengthOf, item, []) / 4);
      return new Kind(item);
    };
    const bitmap = (item, where) => {
      let width;
      let height;
      try {
        width = apply(widthOf, item, []);
        height = apply(heightOf, item, []);
      } catch {
        return scalar(item);
      }
      if (width > MOST_SIDE || height > MOST_SIDE) {
        refuse(`${where}: the image is ${width} × ${height}, past ${MOST_SIDE} pixels a side`);
      }
      pixels(width * height);
      if (!apply(setHas, moved, [item])) {
        apply(setAdd, moved, [item]);
        put(images, images.length, item);
      }
      return item;
    };

    const bands = (items, width, height) => {
      const length = isArray(items) ? items.length : null;
      if (
        !integer(length) ||
        length < 0 ||
        length > MOST_SHAPES ||
        !finite(width) ||
        !finite(height)
      ) {
        refuse("invalid bands");
      }
      const copy = [];
      let bottom = 0;
      let count = 0;
      for (let i = 0; i < length; i++) {
        const band = items[i];
        if (!band || typeof band !== "object" || isArray(band) || keys(band).length !== 3) {
          refuse("invalid band");
        }
        const { top, end, spans } = band;
        const size = isArray(spans) ? spans.length : null;
        if (
          !finite(top) ||
          !finite(end) ||
          top < bottom ||
          top >= end ||
          end > height ||
          !integer(size) ||
          size < 1
        ) {
          refuse("invalid band");
        }
        bottom = end;
        count += size;
        if (count > MOST_SHAPES) {
          refuse(`more than ${MOST_SHAPES} spans`);
        }
        const line = [];
        let edge = 0;
        for (let j = 0; j < size; j++) {
          const span = spans[j];
          if (!isArray(span) || span.length !== 3) {
            refuse("expected a span [left, right, row]");
          }
          const left = span[0];
          const right = span[1];
          const row = span[2];
          if (
            !finite(left) ||
            !finite(right) ||
            left < edge ||
            left >= right ||
            right > width ||
            !integer(row) ||
            row < 0 ||
            row >= rowCount
          ) {
            refuse("invalid span");
          }
          edge = right;
          put(line, j, [left, right, row]);
        }
        put(copy, i, { __proto__: null, top, end, spans: line });
      }
      return copy;
    };

    let object = null;
    const list = (item, within, depth) => {
      if (!isArray(item)) {
        return scalar(item);
      }
      if (depth > MOST_DEPTH) {
        refuse(`${within}: groups nest more than ${MOST_DEPTH} deep`);
      }
      const length = sizeOf(item);
      totals.shapes += length;
      if (totals.shapes > MOST_SHAPES) {
        refuse(`the picture has more than ${MOST_SHAPES} shapes`);
      }
      const copy = [];
      for (let index = 0; index < length; index++) {
        const at = `${within ? `${within} › ` : ""}shape ${index}`;
        put(copy, index, object(item[index], at, at, depth));
      }
      return copy;
    };
    object = (item, at, within, depth) => {
      if (typeof item !== "object" || item === null || isArray(item)) {
        return scalar(item);
      }
      const names = keys(item);
      if (names.length > MOST_KEYS) {
        refuse(`${at} has more than ${MOST_KEYS} properties`);
      }
      const read = { __proto__: null };
      for (let index = 0; index < names.length; index++) {
        const name = names[index];
        characters(name.length);
        read[name] = item[name];
      }

      const type = read.type;
      const where = typeof type === "string" && type.length <= 16 ? `${at} (${type})` : at;
      const inner = within === "" ? "" : where;
      const copy = { __proto__: null };
      for (let index = 0; index < names.length; index++) {
        const name = names[index];
        const found = read[name];
        if (KNOWN[name] !== true) {
          copy[name] = null;
          continue;
        }
        switch (name) {
          case "bands":
            if (depth !== 0) {
              refuse("only a picture can have bands");
            }
            copy[name] = bands(found, read.width, read.height);
            break;
          case "shapes":
            copy[name] = list(found, inner, depth + 1);
            break;
          case "points":
            copy[name] = coordinates(found);
            break;
          case "pixels":
            copy[name] = bytes(found);
            break;
          case "rendered":
            copy[name] = bitmap(found, where);
            break;
          case "dash":
            copy[name] = isArray(found) ? numbers(found, MOST_DASHES, where) : scalar(found);
            break;
          default:
            copy[name] = scalar(found);
        }
      }
      return copy;
    };

    return { picture: object(value, "the picture", "", 0), images };
  }

  async function draw(id, input, context) {
    if (drawer === null) {
      assert(starter !== null, "draw without microscope.draw or microscope.live");

      post({ type: "live", id });
      return;
    }
    let picture;
    let rowCount;
    try {
      rowCount = isArray(input?.rows) ? input.rows.length : 0;
      picture = await drawer(input, given(context));
    } catch (error) {
      post({ type: "error", id, error: failure(error, file) });
      return;
    }
    let sent;
    try {
      sent = sanitize(picture, rowCount);
    } catch (error) {
      const message = error === REFUSE ? refusal : failure(error, file).message;
      post({ type: "error", id, error: { message, file, line: null, column: null } });
      return;
    }
    try {
      post({ type: "picture", id, picture: sent.picture, images: sent.images }, sent.images);
    } catch (error) {
      post({
        type: "error",
        id,
        error: {
          message: `the picture cannot be sent: ${error.message}`,
          file,
          line: null,
          column: null,
        },
      });
    }
  }

  let reported = false;
  function uncaught(error) {
    if (!reported) {
      reported = true;
      post({ type: "error", id: null, error: failure(error, file) });
    }
  }
  listen("error", (event) => {
    event.preventDefault();
    uncaught(event.error ?? event.message);
  });
  listen("unhandledrejection", (event) => {
    event.preventDefault();
    uncaught(event.reason);
  });

  let loaded = false;
  listen("message", (event) => {
    const message = event.data;
    reported = false;
    if (message?.type === "load" && !loaded) {
      loaded = true;
      post({ type: "loaded", error: load(message.source, message.name) });
    } else if (message?.type === "draw" && loaded && (drawer !== null || starter !== null)) {
      draw(message.id, message.input, message.context);
    } else if (message?.type === "ping") {
      // Chain pong onto queue so a hung async live handler trips the ping watchdog.
      queue = apply(then, queue, [() => post({ type: "pong" })]);
    } else if (apply(setHas, LIVE, [message?.type]) && loaded && starter !== null) {
      queue = apply(then, queue, [
        async () => {
          handling = true;
          try {
            await live(message);
          } catch (error) {
            post({ type: "error", id: null, error: failure(error, file) });
          } finally {
            handling = false;
            flush();
          }
        },
      ]);
    }
  });

  defineProperty(globalThis, "microscope", { value: microscope, enumerable: true });
  try {
    lockDown();
  } catch (error) {
    post({ type: "fatal", error: failure(error, "sandbox") });
    loaded = true;
  }
})();
