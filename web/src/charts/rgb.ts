let pen: CanvasRenderingContext2D | null = null;

/**
 * Any CSS color as sRGB bytes. Themes mix colors in OKLab, which getComputedStyle and a canvas
 * both keep as oklab(…), so draw the color and read it back.
 */
export function rgbOf(color: string): readonly [number, number, number] {
  pen ??= document.createElement("canvas").getContext("2d", { willReadFrequently: true });
  if (pen === null) {
    throw new Error("this browser has no 2D canvas");
  }
  pen.clearRect(0, 0, 1, 1);
  pen.fillStyle = "#000000";
  pen.fillStyle = color;
  pen.fillRect(0, 0, 1, 1);
  const [r = 0, g = 0, b = 0] = pen.getImageData(0, 0, 1, 1).data;
  return [r, g, b];
}
