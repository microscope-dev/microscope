/// <reference lib="webworker" />
import { decodeRows } from "./sql";

declare const self: DedicatedWorkerGlobalScope;
self.addEventListener(
  "message",
  (event: MessageEvent<{ id: number; text: string; local: boolean }>) => {
    const { id, text, local } = event.data;
    try {
      self.postMessage({ id, result: decodeRows(text, local) }, []);
    } catch (error) {
      self.postMessage({ id, error: String(error) }, []);
    }
  },
);
