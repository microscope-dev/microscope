/**
 * Canvas helpers. Charts draw in device pixels with an identity transform, so every hairline
 * can be placed on an exact pixel instead of being smeared across two.
 */

/** Resizes the backing store to the CSS size times the pixel ratio, and resets the context. */
export function fit(
  canvas: HTMLCanvasElement,
  cssWidth: number,
  cssHeight: number,
  dpr: number,
): CanvasRenderingContext2D | null {
  const width = Math.max(1, Math.round(cssWidth * dpr));
  const height = Math.max(1, Math.round(cssHeight * dpr));
  if (canvas.width !== width || canvas.height !== height) {
    canvas.width = width;
    canvas.height = height;
  }
  const ctx = canvas.getContext("2d");
  ctx?.setTransform(1, 0, 0, 1, 0, 0);
  return ctx;
}

/**
 * Snaps a coordinate so a line of this width covers whole pixels: odd widths sit on pixel
 * centers (floor + 0.5), even widths on pixel edges.
 */
export function snap(value: number, lineWidth: number): number {
  return lineWidth % 2 === 1 ? Math.floor(value) + 0.5 : Math.round(value);
}

/** The width of a 1 CSS pixel line, in whole device pixels. */
export const hairline = (dpr: number) => Math.max(1, Math.round(dpr));

export function devicePixelRatioNow(): number {
  return Math.max(1, window.devicePixelRatio || 1);
}

/** Resolves on the next animation frame, after any pending chart draw. */
export function nextFrame(): Promise<void> {
  return new Promise((resolve) => {
    requestAnimationFrame(() => resolve());
  });
}
