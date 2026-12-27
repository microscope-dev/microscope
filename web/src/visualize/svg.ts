import { assert } from "./assert";
import { type OnHover, type OnSelect, pixelIndex, pixelName, type Tip } from "./draw";
import { isLine, type Visualization, type Shape, type Style } from "./visualization";

import styles from "./visualization.module.css";

const SVG = "http://www.w3.org/2000/svg";
const HTML = "http://www.w3.org/1999/xhtml";

export function buildSvg(
  visualization: Visualization,
  onSelect?: OnSelect,
  tip?: Tip,
  singleFocus = false,
  onHover?: OnHover,
): SVGSVGElement {
  assert(
    visualization.width > 0 && Number.isFinite(visualization.width),
    `visualization width ${visualization.width} is positive and finite`,
  );
  assert(
    visualization.height > 0 && Number.isFinite(visualization.height),
    `visualization height ${visualization.height} is positive and finite`,
  );
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("viewBox", `0 0 ${visualization.width} ${visualization.height}`);
  svg.setAttribute("width", String(visualization.width));
  svg.setAttribute("height", String(visualization.height));
  svg.setAttribute("role", "img");
  if (visualization.caption !== undefined) {
    svg.setAttribute("aria-label", visualization.caption);
  }
  svg.setAttribute("class", styles.visualization ?? "");
  svg.dataset.visualization = "svg";
  svg.style.fill = "var(--ink-primary)";
  svg.style.stroke = "none";
  svg.style.fontSize = "12px";
  for (const shape of visualization.shapes) {
    svg.append(element(shape, { onSelect, onHover, tip, owned: false, singleFocus }));
  }
  // An image holds nothing to press; a visualization whose parts open is a group of buttons.
  if (svg.querySelector("[role=button]") !== null) {
    svg.setAttribute("role", "group");
  }
  return svg;
}

interface Building {
  singleFocus: boolean;
  onSelect: OnSelect | undefined;
  onHover: OnHover | undefined;
  tip: Tip | undefined;
  owned: boolean;
}

function element(shape: Shape, building: Building): SVGElement {
  const { onSelect } = building;
  const owned = building.owned || shape.title !== undefined || shape.select !== undefined;
  let node: SVGElement;
  switch (shape.type) {
    case "rect":
      node = make("rect", {
        x: shape.x,
        y: shape.y,
        width: shape.width,
        height: shape.height,
        rx: shape.radius,
        ry: shape.radius,
      });
      break;
    case "circle":
      node = make("circle", { cx: shape.x, cy: shape.y, r: shape.r });
      break;
    case "line":
      node = make("line", { x1: shape.x1, y1: shape.y1, x2: shape.x2, y2: shape.y2 });
      break;
    case "polyline":
    case "polygon":
      node = make(shape.type, { points: Array.prototype.join.call(shape.points, " ") });
      break;
    case "path":
      node = make("path", { d: shape.d });
      break;
    case "text":
      node = make("text", {
        x: shape.x,
        y: shape.y,
        "font-size": shape.size,
        "font-weight": shape.weight,
        "text-anchor": shape.anchor,
        "dominant-baseline": shape.baseline,
      });
      node.style.fontFamily = shape.family === "mono" ? "var(--font-mono)" : "var(--font-sans)";
      node.textContent = shape.text;
      break;
    case "group": {
      const transform = [
        shape.x !== undefined || shape.y !== undefined
          ? `translate(${shape.x ?? 0} ${shape.y ?? 0})`
          : "",
        shape.rotate === undefined ? "" : `rotate(${shape.rotate})`,
        shape.scale === undefined ? "" : `scale(${shape.scale})`,
      ]
        .filter(Boolean)
        .join(" ");
      node = make("g", { transform: transform || undefined });
      for (const child of shape.shapes) {
        node.append(element(child, { ...building, owned }));
      }
      break;
    }
    case "image":
      node = image(shape, building.tip);
      break;
  }
  if (isLine(shape)) {
    outline(node, shape);
  }
  styled(node, shape);

  if (shape.title !== undefined && shape.type !== "image") {
    const title = document.createElementNS(SVG, "title");
    title.textContent = shape.title;
    node.prepend(title);
  }

  // Let pointer events pass through non-interactive shapes to selectable or titled shapes underneath.
  if (shape.type !== "group" && !owned) {
    node.style.pointerEvents = "none";
  }
  if (shape.select !== undefined) {
    const path = shape.select;
    node.dataset.shows = path;
    if (building.onHover !== undefined) {
      const hover = building.onHover;
      node.addEventListener("pointerenter", () => hover(path));
      node.addEventListener("pointerleave", () => hover(null));
    }
    if (onSelect !== undefined) {
      node.setAttribute("class", styles.selectable ?? "");
      if (building.singleFocus) {
        node.addEventListener("click", (event) => {
          event.stopPropagation();
          onSelect(path);
        });
        return node;
      }
      node.addEventListener("click", () => onSelect(path));
      node.setAttribute("tabindex", "0");
      node.setAttribute("role", "button");
      node.addEventListener("keydown", (event) => {
        const { key } = event as KeyboardEvent;
        if (key === "Enter" || key === " ") {
          event.preventDefault();
          onSelect(path);
        }
      });
    }
  }
  return node;
}

function make(name: string, attributes: Record<string, string | number | undefined>): SVGElement {
  const node = document.createElementNS(SVG, name);
  for (const [attribute, value] of Object.entries(attributes)) {
    if (value !== undefined) {
      node.setAttribute(attribute, String(value));
    }
  }
  return node;
}

function outline(node: SVGElement, shape: Style): void {
  node.setAttribute("fill", "none");
  if (shape.stroke === undefined) {
    node.style.stroke = "var(--ink-primary)";
  }
}

function styled(node: SVGElement, shape: Style): void {
  const attributes: Record<string, string | number | undefined> = {
    fill: shape.fill,
    stroke: shape.stroke,
    "stroke-width": shape.strokeWidth,
    opacity: shape.opacity,
    "stroke-dasharray": shape.dash?.join(" "),
  };
  for (const [attribute, value] of Object.entries(attributes)) {
    if (value !== undefined) {
      node.setAttribute(attribute, String(value));
    }
  }
}

/** Embeds a `<canvas>` via `<foreignObject>` to avoid base64-encoding raw RGBA buffers and to support pixel-level hover tips. */
function image(shape: Extract<Shape, { type: "image" }>, tip: Tip | undefined): SVGElement {
  const holder = make("foreignObject", {
    x: shape.x,
    y: shape.y,
    width: shape.width,
    height: shape.height,
  });
  const canvas = document.createElementNS(HTML, "canvas") as HTMLCanvasElement;
  canvas.style.display = "block";
  canvas.style.width = "100%";
  canvas.style.height = "100%";
  canvas.style.imageRendering = shape.smooth === true ? "auto" : "pixelated";
  assert(
    shape.pixels.length === shape.columns * shape.rows * 4,
    "image pixels hold 4 bytes per column and row",
  );
  canvas.width = shape.columns;
  canvas.height = shape.rows;
  const pixels = new Uint8ClampedArray(shape.pixels);
  canvas.getContext("2d")?.putImageData(new ImageData(pixels, shape.columns, shape.rows), 0, 0);
  if (shape.title !== undefined) {
    canvas.setAttribute("aria-label", shape.title);
  }
  if (tip) {
    canvas.addEventListener("mousemove", (event) => {
      const bounds = canvas.getBoundingClientRect();
      if (bounds.width === 0 || bounds.height === 0) {
        return;
      }
      const column = pixelIndex(event.clientX - bounds.left, bounds.width, canvas.width);
      const row = pixelIndex(event.clientY - bounds.top, bounds.height, canvas.height);
      tip.show(pixelName(shape.title, column, row), event);
    });
    canvas.addEventListener("mouseleave", () => tip.hide());
  }
  holder.append(canvas);
  return holder;
}
