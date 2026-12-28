export const SECTION_NAME = "microscope.visualizers";

export function isVisualizerName(name: string): boolean;

/** Lists visualizers exported by a compiled Wasm module without running it. */
export function visualizerNames(module: WebAssembly.Module): string[];
