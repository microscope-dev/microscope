import type { Codec } from "../url";

/** A drawing kept on screen: an expression and the renderer that draws it. */
export interface Pin {
  path: string;
  renderer: string;
}

// encodeURIComponent leaves ~ as it is, so each is spelled out.
const ESCAPES: Record<string, string> = { "%": "%25", ",": "%2C", "~": "%7E" };

const escapePart = (part: string) => part.replaceAll(/[%,~]/gu, (char) => ESCAPES[char] ?? char);

function unescapePart(part: string): string | null {
  try {
    return decodeURIComponent(part);
  } catch {
    return null;
  }
}

export const pinKey = (pin: Pin) => `${pin.path}~${pin.renderer}`;

/**
 * Pins as path~renderer joined by commas, so a link opens the same drawings. Expressions hold
 * commas and tildes often (calls, bit flips), so those and % are percent-escaped in each part.
 * Order is kept; a pin given twice is kept once.
 */
export function pins(): Codec<readonly Pin[]> {
  return {
    fallback: [],
    parse: (raw) => {
      if (raw === "") {
        return [];
      }
      const parsed: Pin[] = [];
      const seen = new Set<string>();
      for (const each of raw.split(",")) {
        const [rawPath, rawRenderer, extra] = each.split("~");
        if (rawPath === undefined || rawRenderer === undefined || extra !== undefined) {
          return null;
        }
        const path = unescapePart(rawPath);
        const renderer = unescapePart(rawRenderer);
        if (!path || !renderer) {
          return null;
        }
        const pin = { path, renderer };
        if (!seen.has(pinKey(pin))) {
          seen.add(pinKey(pin));
          parsed.push(pin);
        }
      }
      return parsed;
    },
    format: (value) =>
      value.map((pin) => `${escapePart(pin.path)}~${escapePart(pin.renderer)}`).join(","),
    equal: (a, b) =>
      a.length === b.length &&
      a.every((pin, at) => pin.path === b[at]?.path && pin.renderer === b[at]?.renderer),
  };
}
