export const SECTION_NAME = "microscope.visualizers";

const MAX_VISUALIZERS_PER_MODULE = 128;
const SECTION_DECODER = new TextDecoder("utf-8", { fatal: true });

export function isVisualizerName(name) {
  if (name.length === 0 || name.length > 128) return false;
  const parts = name.split("/");
  if (parts.length > 2) return false;
  return parts.every((part) => /^[a-z0-9][a-z0-9_-]{0,63}$/u.test(part));
}

/** Lists visualizers exported by a compiled Wasm module without running it. */
export function visualizerNames(module) {
  const sections = WebAssembly.Module.customSections(module, SECTION_NAME);
  if (sections.length === 0) {
    throw new Error(`missing \`${SECTION_NAME}\` custom section`);
  }
  if (sections.length > 1) {
    throw new Error(`duplicate \`${SECTION_NAME}\` custom section`);
  }
  const text = SECTION_DECODER.decode(sections[0]);
  const names = [];
  const seen = new Set();
  for (const raw of text.split(/\r?\n/u)) {
    const trimmed = raw.trim();
    if (trimmed === "") continue;
    if (!isVisualizerName(trimmed)) {
      throw new Error(`invalid visualizer name \`${trimmed}\` in \`${SECTION_NAME}\``);
    }
    if (seen.has(trimmed)) {
      throw new Error(`duplicate visualizer name \`${trimmed}\` in \`${SECTION_NAME}\``);
    }
    if (names.length >= MAX_VISUALIZERS_PER_MODULE) {
      throw new Error(`module exports more than ${MAX_VISUALIZERS_PER_MODULE} visualizers`);
    }
    seen.add(trimmed);
    names.push(trimmed);
  }
  if (names.length === 0) {
    throw new Error(`\`${SECTION_NAME}\` custom section lists no visualizers`);
  }
  return names;
}
