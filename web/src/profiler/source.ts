/**
 * Where a capture's answers come from. Every capture opens in the browser's engine Worker;
 * services' query endpoint answers the same questions for one too big to open here.
 */
import { CaptureError, EngineClient } from "./engine/client";
import type { Summary } from "./model";

export interface SourceAnswer<T> {
  value: T;
  binary: Uint8Array;
}

export interface CaptureSource {
  /** Answers like CaptureView: `profile` names this capture, `base` another in the session. */
  query<T>(method: string, params: Record<string, unknown>): Promise<SourceAnswer<T>>;
}

export interface FileInfo {
  bytes: number | null;
  chunks: number;
  truncated: boolean;
}

/** One capture open in a workspace. */
export interface Capture {
  /** What queries call it, such as in a diff's base. */
  id: string;
  name: string;
  file: FileInfo;
  summary: Summary;
  source: CaptureSource;
}

/** A capture to open: its name and a way to get its bytes. */
export interface Input {
  name: string;
  bytes: () => Promise<ArrayBuffer>;
}

/** A capture that could not be opened, named so the page can say which. */
export class OpenError extends Error {
  readonly capture: string;

  constructor(capture: string, cause: unknown) {
    super(cause instanceof Error ? cause.message : String(cause));
    this.name = "OpenError";
    this.capture = capture;
  }
}

/**
 * Opens captures in slots 0, 1, ... of the engine, closing any slot left over from before.
 * With two, the first is the base and the second the head.
 */
export async function openInEngine(
  engine: EngineClient,
  inputs: readonly Input[],
  previous: number,
): Promise<Capture[]> {
  // Slots differ, so the captures open side by side; the Worker still decodes one at a time.
  const opened = await Promise.all(
    inputs.map(async (input, slot): Promise<Capture> => {
      const id = `capture-${slot}`;
      try {
        const bytes = await input.bytes();
        const file = await engine.open(slot, { id, name: input.name }, bytes);
        const source: CaptureSource = {
          query: async <T>(method: string, params: Record<string, unknown>) => {
            const answer = await engine.query<T>(slot, method, params);
            return { value: answer.value, binary: answer.binary };
          },
        };
        const summary = await source.query<Summary>("profile", {});
        return { id, name: input.name, file: file.value, summary: summary.value, source };
      } catch (error) {
        throw new OpenError(input.name, error);
      }
    }),
  );
  const stale = Array.from({ length: Math.max(0, previous - inputs.length) }, (_, at) =>
    engine.close(inputs.length + at).catch(() => false),
  );
  await Promise.all(stale);
  return opened;
}

export { CaptureError };
