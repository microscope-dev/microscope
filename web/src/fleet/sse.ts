/**
 * An incremental parser for server-sent events, per the HTML spec's event stream rules. Bytes
 * arrive in arbitrary chunks, so lines, events, and UTF-8 characters can split anywhere.
 */
export interface SseEvent {
  event: string;
  data: string;
}

export class SseParser {
  readonly #decoder = new TextDecoder();
  #buffer = "";
  /** A chunk ended on CR, so an LF at the start of the next one is the same line end. */
  #afterCr = false;
  #event = "";
  #data: string[] = [];

  /** Feeds bytes and returns the events they complete. */
  push(chunk: Uint8Array): SseEvent[] {
    let text = this.#decoder.decode(chunk, { stream: true });
    // An empty chunk, or one that only starts a character, must not forget a CR before it.
    if (text === "") {
      return [];
    }
    if (this.#afterCr && text.startsWith("\n")) {
      text = text.slice(1);
    }
    this.#afterCr = false;
    this.#buffer += text;

    const events: SseEvent[] = [];
    let start = 0;
    for (;;) {
      const lf = this.#buffer.indexOf("\n", start);
      const cr = this.#buffer.indexOf("\r", start);
      const end = cr === -1 ? lf : lf === -1 ? cr : Math.min(cr, lf);
      if (end === -1) {
        break;
      }
      const line = this.#buffer.slice(start, end);
      if (this.#buffer[end] === "\r") {
        if (end + 1 === this.#buffer.length) {
          this.#afterCr = true;
          start = end + 1;
        } else {
          start = this.#buffer[end + 1] === "\n" ? end + 2 : end + 1;
        }
      } else {
        start = end + 1;
      }
      const done = this.#line(line);
      if (done) {
        events.push(done);
      }
    }
    this.#buffer = this.#buffer.slice(start);
    return events;
  }

  #line(line: string): SseEvent | null {
    if (line === "") {
      if (this.#data.length === 0) {
        this.#event = "";
        return null;
      }
      const done = { event: this.#event || "message", data: this.#data.join("\n") };
      this.#event = "";
      this.#data = [];
      return done;
    }
    if (line.startsWith(":")) {
      return null;
    }
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) {
      value = value.slice(1);
    }
    if (field === "event") {
      this.#event = value;
    } else if (field === "data") {
      this.#data.push(value);
    }
    // id and retry are not used: a reconnect starts a fresh stream that sends everything again.
    return null;
  }
}
