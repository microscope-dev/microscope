import { assert } from "./assert";

export const MOST_SHAPES = 100_000;

const MOST_DEPTH = 32;

const MOST_SIDE = 32_768;

export const MOST_TEXT = 4_096;

export const MOST_PIXELS = 16 * 1024 * 1024;

const MOST_POINTS = 4_000_000;

const MOST_PATH = 4 * 1024 * 1024;

const MOST_CHARACTERS = 8 * 1024 * 1024;

export interface Style {
  fill?: string;
  stroke?: string;
  strokeWidth?: number;
  opacity?: number;
  dash?: number[];
  title?: string;
  select?: string;
}

export type Shape =
  | (Style & { type: "rect"; x: number; y: number; width: number; height: number; radius?: number })
  | (Style & { type: "circle"; x: number; y: number; r: number })
  | (Style & { type: "line"; x1: number; y1: number; x2: number; y2: number })
  | (Style & { type: "polyline" | "polygon"; points: ArrayLike<number> })
  | (Style & { type: "path"; d: string })
  | (Style & {
      type: "text";
      x: number;
      y: number;
      text: string;
      size?: number;
      weight?: "normal" | "bold" | number;
      family?: "sans" | "mono";
      anchor?: "start" | "middle" | "end";
      baseline?: Baseline;
    })
  | (Style & {
      type: "group";
      shapes: Shape[];
      x?: number;
      y?: number;
      scale?: number;
      rotate?: number;
    })
  | (Style & { type: "image"; x: number; y: number; width: number; height: number } & (
        | {
            pixels: Uint8Array | Uint8ClampedArray;
            columns: number;
            rows: number;
            smooth?: boolean;
          }
        | { rendered: ImageBitmap; smooth?: boolean }
      ));

type Baseline = "auto" | "alphabetic" | "middle" | "central" | "hanging" | "ideographic";

export interface Band {
  top: number;
  end: number;
  spans: [left: number, right: number, row: number][];
}

export interface Visualization {
  type: "visualization";
  width: number;
  height: number;
  shapes: Shape[];
  caption?: string;
  bands?: Band[];
  /** Linear timestamps at the left and right edges, in epoch nanoseconds. */
  timeAxis?: { fromNs: string; toNs: string };
}

export class VisualizationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "VisualizationError";
  }
}

const STYLE = ["fill", "stroke", "strokeWidth", "opacity", "dash", "title", "select"];

const PROPERTIES: Record<Shape["type"], { required: string[]; optional: string[] }> = {
  rect: { required: ["x", "y", "width", "height"], optional: ["radius"] },
  circle: { required: ["x", "y", "r"], optional: [] },
  line: { required: ["x1", "y1", "x2", "y2"], optional: [] },
  polyline: { required: ["points"], optional: [] },
  polygon: { required: ["points"], optional: [] },
  path: { required: ["d"], optional: [] },
  text: {
    required: ["x", "y", "text"],
    optional: ["size", "weight", "family", "anchor", "baseline"],
  },
  group: { required: ["shapes"], optional: ["x", "y", "scale", "rotate"] },
  image: {
    required: ["x", "y", "width", "height"],
    optional: ["pixels", "columns", "rows", "rendered", "smooth"],
  },
};

const BASELINES = new Set(["auto", "alphabetic", "middle", "central", "hanging", "ideographic"]);

const NAMED = new Set(
  (
    "aliceblue antiquewhite aqua aquamarine azure beige bisque black blanchedalmond blue " +
    "blueviolet brown burlywood cadetblue chartreuse chocolate coral cornflowerblue cornsilk " +
    "crimson cyan darkblue darkcyan darkgoldenrod darkgray darkgreen darkgrey darkkhaki " +
    "darkmagenta darkolivegreen darkorange darkorchid darkred darksalmon darkseagreen " +
    "darkslateblue darkslategray darkslategrey darkturquoise darkviolet deeppink deepskyblue " +
    "dimgray dimgrey dodgerblue firebrick floralwhite forestgreen fuchsia gainsboro ghostwhite " +
    "gold goldenrod gray green greenyellow grey honeydew hotpink indianred indigo ivory khaki " +
    "lavender lavenderblush lawngreen lemonchiffon lightblue lightcoral lightcyan " +
    "lightgoldenrodyellow lightgray lightgreen lightgrey lightpink lightsalmon lightseagreen " +
    "lightskyblue lightslategray lightslategrey lightsteelblue lightyellow lime limegreen linen " +
    "magenta maroon mediumaquamarine mediumblue mediumorchid mediumpurple mediumseagreen " +
    "mediumslateblue mediumspringgreen mediumturquoise mediumvioletred midnightblue mintcream " +
    "mistyrose moccasin navajowhite navy oldlace olive olivedrab orange orangered orchid " +
    "palegoldenrod palegreen paleturquoise palevioletred papayawhip peachpuff peru pink plum " +
    "powderblue purple rebeccapurple red rosybrown royalblue saddlebrown salmon sandybrown " +
    "seagreen seashell sienna silver skyblue slateblue slategray slategrey snow springgreen " +
    "steelblue tan teal thistle tomato turquoise violet wheat white whitesmoke yellow " +
    "yellowgreen none transparent"
  ).split(" "),
);

const NUMBER = String.raw`[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?%?`;
const FUNCTION = new RegExp(
  String.raw`^(?:rgba?|hsla?)\(\s*${NUMBER}(?:deg)?(?:\s*[,\s]\s*${NUMBER}){2}(?:\s*[,/]\s*${NUMBER})?\s*\)$`,
  "iu",
);

function isColor(value: unknown): value is string {
  if (typeof value !== "string" || value.length > 64) {
    return false;
  }
  return (
    /^#(?:[0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/iu.test(value) ||
    FUNCTION.test(value) ||
    NAMED.has(value.toLowerCase())
  );
}

export function isSelect(value: unknown): value is string {
  return (
    typeof value === "string" &&
    value.length <= 1024 &&
    /^(?:[A-Za-z_][A-Za-z0-9_]*|\[\d+\])(?:\.[A-Za-z_][A-Za-z0-9_]*|\[\d+\])*$/u.test(value)
  );
}

const ARGUMENTS: Record<string, number> = {
  m: 2,
  l: 2,
  h: 1,
  v: 1,
  c: 6,
  s: 4,
  q: 4,
  t: 2,
  a: 7,
  z: 0,
};

export function isPathData(d: unknown): d is string {
  if (typeof d !== "string" || d.length > MOST_PATH) {
    return false;
  }
  const token =
    /\s*,?\s*(?:([MmLlHhVvCcSsQqTtAaZz])|([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?))/uy;
  let command: string | null = null;
  let count = 0;
  let at = 0;
  const whole = () => {
    if (command === null) {
      return true;
    }
    const each = ARGUMENTS[command];
    assert(each !== undefined, "path command has an argument count");
    return each === 0 || (count > 0 && count % each === 0);
  };
  while (at < d.length) {
    token.lastIndex = at;
    const found = token.exec(d);
    if (found === null) {
      return /^\s*$/u.test(d.slice(at));
    }
    at = token.lastIndex;
    if (found[1] !== undefined) {
      if (!whole() || (command === null && found[1].toLowerCase() !== "m")) {
        return false;
      }
      command = found[1].toLowerCase();
      count = 0;
    } else if (command === null || command === "z") {
      return false;
    } else {
      count += 1;
    }
  }
  return command !== null && whole();
}

interface Totals {
  rowCount: number | undefined;
  shapes: number;
  pixels: number;
  points: number;
  characters: number;
}

/**
 * Strictly validates an untrusted visualization returned from the renderer sandbox.
 * Enforces plain objects, allowlisted properties, safe color and SVG path-data
 * grammars, and global shape/point/pixel/depth budgets to prevent injection or DoS.
 */
export function validate(value: unknown, rowCount?: number): Visualization {
  const where = "the visualization";
  if (rowCount !== undefined && (!Number.isSafeInteger(rowCount) || rowCount < 0)) {
    throw new VisualizationError("invalid input row count");
  }
  const visualization = object(value, where);
  if (visualization.type !== "visualization") {
    throw new VisualizationError("the renderer did not return microscope.visualization(…)");
  }
  only(visualization, ["type", "width", "height", "shapes", "caption", "bands", "timeAxis"], where);
  side(visualization.width, `${where}'s width`);
  side(visualization.height, `${where}'s height`);
  if (visualization.timeAxis !== undefined) {
    const axis = object(visualization.timeAxis, "time axis");
    only(axis, ["fromNs", "toNs"], "time axis");
    const { fromNs, toNs } = axis;
    if (
      rowCount === undefined ||
      typeof fromNs !== "string" ||
      !/^-?\d{1,20}$/u.test(fromNs) ||
      typeof toNs !== "string" ||
      !/^-?\d{1,20}$/u.test(toNs) ||
      BigInt(fromNs) >= BigInt(toNs)
    )
      throw new VisualizationError("invalid time axis");
  }
  if (visualization.bands !== undefined) {
    bands(
      visualization.bands,
      visualization.width as number,
      visualization.height as number,
      rowCount,
    );
  }
  const totals: Totals = { rowCount, shapes: 0, pixels: 0, points: 0, characters: 0 };
  if (visualization.caption !== undefined) {
    text(visualization.caption, `${where}'s caption`, totals);
  }
  shapes(visualization.shapes, "", 1, totals);
  assert(totals.shapes <= MOST_SHAPES, `validated ${totals.shapes} shapes, past ${MOST_SHAPES}`);
  assert(totals.pixels <= MOST_PIXELS, `validated ${totals.pixels} pixels, past ${MOST_PIXELS}`);
  assert(
    totals.points <= MOST_POINTS,
    `validated ${totals.points} coordinates, past ${MOST_POINTS}`,
  );
  assert(
    totals.characters <= MOST_CHARACTERS,
    `validated ${totals.characters} characters, past ${MOST_CHARACTERS}`,
  );
  return visualization as unknown as Visualization;
}

function bands(value: unknown, width: number, height: number, rowCount?: number): void {
  if (!Array.isArray(value) || value.length > MOST_SHAPES || rowCount === undefined) {
    throw new VisualizationError("bands require a bounded array and an input row count");
  }
  let bottom = 0;
  let count = 0;
  for (const item of value) {
    const band = object(item, "band");
    only(band, ["top", "end", "spans"], "band");
    const top = finite(band.top, "band top");
    const end = finite(band.end, "band end");
    if (
      top < bottom ||
      top >= end ||
      end > height ||
      !Array.isArray(band.spans) ||
      band.spans.length === 0
    ) {
      throw new VisualizationError("invalid band");
    }
    bottom = end;
    count += band.spans.length;
    if (count > MOST_SHAPES) {
      throw new VisualizationError(`more than ${MOST_SHAPES} spans`);
    }
    let edge = 0;
    for (const span of band.spans) {
      if (!Array.isArray(span) || span.length !== 3) {
        throw new VisualizationError("expected a span [left, right, row]");
      }
      const left = finite(span[0], "span left");
      const right = finite(span[1], "span right");
      const row = finite(span[2], "span row");
      if (
        left < edge ||
        left >= right ||
        right > width ||
        !Number.isInteger(row) ||
        row < 0 ||
        row >= rowCount
      ) {
        throw new VisualizationError("invalid span");
      }
      edge = right;
    }
  }
}

export function rowIndex(path: string): number {
  return Number(/^rows\[(0|[1-9]\d*)\]$/u.exec(path)?.[1]);
}

function shapes(value: unknown, within: string, depth: number, totals: Totals): void {
  assert(depth >= 1, "group depth starts at 1");
  if (!Array.isArray(value)) {
    throw new VisualizationError(`${within ? `${within}: ` : ""}shapes must be an array`);
  }
  if (depth > MOST_DEPTH) {
    throw new VisualizationError(`${within}: groups nest more than ${MOST_DEPTH} deep`);
  }

  if (totals.shapes + value.length > MOST_SHAPES) {
    throw new VisualizationError(`the visualization has more than ${MOST_SHAPES} shapes`);
  }
  // Indexed, since forEach would skip the holes of a sparse array.
  for (let index = 0; index < value.length; index++) {
    totals.shapes += 1;
    if (totals.shapes > MOST_SHAPES) {
      throw new VisualizationError(`the visualization has more than ${MOST_SHAPES} shapes`);
    }
    shape(value[index], `${within ? `${within} › ` : ""}shape ${index}`, depth, totals);
  }
}

function shape(value: unknown, at: string, depth: number, totals: Totals): void {
  const item = object(value, at);
  const type = item.type;
  if (typeof type !== "string" || !Object.hasOwn(PROPERTIES, type)) {
    throw new VisualizationError(`${at}: ${JSON.stringify(String(type))} is not a shape`);
  }
  const where = `${at} (${type})`;
  const { required, optional } = PROPERTIES[type as Shape["type"]];
  only(item, ["type", ...required, ...optional, ...STYLE], where);
  for (const name of required) {
    if (item[name] === undefined) {
      throw new VisualizationError(`${where}: \`${name}\` is missing`);
    }
  }
  style(item, where, totals);
  switch (type) {
    case "rect":
      numbers(item, ["x", "y"], where);
      sizes(item, ["width", "height", "radius"], where);
      break;
    case "circle":
      numbers(item, ["x", "y"], where);
      sizes(item, ["r"], where);
      break;
    case "line":
      numbers(item, ["x1", "y1", "x2", "y2"], where);
      break;
    case "polyline":
    case "polygon":
      points(item.points, where, totals);
      break;
    case "path":
      if (typeof item.d === "string") {
        characters(item.d.length, totals);
      }
      if (!isPathData(item.d)) {
        throw new VisualizationError(`${where}: \`d\` is not SVG path data`);
      }
      break;
    case "text":
      numbers(item, ["x", "y"], where);
      text(item.text, `${where}: \`text\``, totals);
      typography(item, where);
      break;
    case "group":
      numbers(item, ["x", "y", "rotate"], where);
      sizes(item, ["scale"], where);
      shapes(item.shapes, where, depth + 1, totals);
      break;
    case "image":
      numbers(item, ["x", "y"], where);
      sizes(item, ["width", "height"], where);
      image(item, where, totals);
      break;
  }
}

function object(value: unknown, where: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new VisualizationError(`${where} is not an object`);
  }
  const prototype = Object.getPrototypeOf(value);
  if (prototype !== Object.prototype && prototype !== null) {
    throw new VisualizationError(`${where} is not a plain object`);
  }
  return value as Record<string, unknown>;
}

function only(item: Record<string, unknown>, allowed: string[], where: string): void {
  for (const name of Object.keys(item)) {
    if (!allowed.includes(name)) {
      throw new VisualizationError(`${where}: \`${name}\` is not one of its properties`);
    }
  }
}

function finite(value: unknown, what: string): number {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new VisualizationError(`${what} must be a finite number, not ${describe(value)}`);
  }
  return value;
}

function size(value: unknown, what: string): void {
  if (finite(value, what) < 0) {
    throw new VisualizationError(`${what} must not be negative`);
  }
}

function side(value: unknown, what: string): void {
  const length = finite(value, what);
  if (length <= 0) {
    throw new VisualizationError(`${what} must be more than 0`);
  }
  if (length > MOST_SIDE) {
    throw new VisualizationError(`${what} must be at most ${MOST_SIDE}`);
  }
}

function numbers(item: Record<string, unknown>, names: string[], where: string): void {
  for (const name of names) {
    if (item[name] !== undefined) {
      finite(item[name], `${where}: \`${name}\``);
    }
  }
}

function sizes(item: Record<string, unknown>, names: string[], where: string): void {
  for (const name of names) {
    if (item[name] !== undefined) {
      size(item[name], `${where}: \`${name}\``);
    }
  }
}

function text(value: unknown, what: string, totals: Totals): void {
  if (typeof value !== "string") {
    throw new VisualizationError(`${what} must be a string, not ${describe(value)}`);
  }
  if (value.length > MOST_TEXT) {
    throw new VisualizationError(`${what} is longer than ${MOST_TEXT} characters`);
  }
  characters(value.length, totals);
}

function characters(count: number, totals: Totals): void {
  totals.characters += count;
  if (totals.characters > MOST_CHARACTERS) {
    throw new VisualizationError(
      `the visualization holds more than ${MOST_CHARACTERS} characters of text`,
    );
  }
}

function style(item: Record<string, unknown>, where: string, totals: Totals): void {
  for (const name of ["fill", "stroke"]) {
    if (item[name] !== undefined && !isColor(item[name])) {
      throw new VisualizationError(`${where}: \`${name}\` is not a color: ${describe(item[name])}`);
    }
  }
  sizes(item, ["strokeWidth"], where);
  if (item.opacity !== undefined) {
    const opacity = finite(item.opacity, `${where}: \`opacity\``);
    if (opacity > 1) {
      throw new VisualizationError(`${where}: \`opacity\` must be from 0 to 1`);
    }
    size(opacity, `${where}: \`opacity\``);
  }
  if (item.dash !== undefined) {
    if (!Array.isArray(item.dash) || item.dash.length > 32) {
      throw new VisualizationError(`${where}: \`dash\` must be an array of at most 32 lengths`);
    }
    for (let index = 0; index < item.dash.length; index++) {
      size(item.dash[index], `${where}: \`dash[${index}]\``);
    }
  }
  if (item.title !== undefined) {
    text(item.title, `${where}: \`title\``, totals);
  }
  if (item.select !== undefined && !isSelect(item.select)) {
    throw new VisualizationError(
      `${where}: \`select\` must be member names and indices, such as \`a.b[2]\`, not ${describe(item.select)}`,
    );
  }
  if (item.select !== undefined) {
    if (totals.rowCount !== undefined && !(rowIndex(item.select as string) < totals.rowCount)) {
      throw new VisualizationError(`${where}: select must name an input row`);
    }
    characters((item.select as string).length, totals);
  }
}

function typography(item: Record<string, unknown>, where: string): void {
  if (item.size !== undefined && finite(item.size, `${where}: \`size\``) <= 0) {
    throw new VisualizationError(`${where}: \`size\` must be positive`);
  }
  const weight = item.weight;
  if (
    weight !== undefined &&
    weight !== "normal" &&
    weight !== "bold" &&
    !(typeof weight === "number" && Number.isInteger(weight) && weight >= 100 && weight <= 900)
  ) {
    throw new VisualizationError(`${where}: \`weight\` must be "normal", "bold", or 100 to 900`);
  }
  if (item.family !== undefined && item.family !== "sans" && item.family !== "mono") {
    throw new VisualizationError(`${where}: \`family\` must be "sans" or "mono"`);
  }
  if (
    item.anchor !== undefined &&
    item.anchor !== "start" &&
    item.anchor !== "middle" &&
    item.anchor !== "end"
  ) {
    throw new VisualizationError(`${where}: \`anchor\` must be "start", "middle", or "end"`);
  }
  if (item.baseline !== undefined && !BASELINES.has(item.baseline as string)) {
    throw new VisualizationError(
      `${where}: \`baseline\` must be one of ${[...BASELINES].join(", ")}`,
    );
  }
}

function points(value: unknown, where: string, totals: Totals): void {
  const list =
    Array.isArray(value) || value instanceof Float32Array || value instanceof Float64Array
      ? (value as ArrayLike<unknown>)
      : null;
  if (list === null || list.length % 2 !== 0) {
    throw new VisualizationError(`${where}: \`points\` must be an array of x, y pairs`);
  }
  totals.points += list.length;
  if (totals.points > MOST_POINTS) {
    throw new VisualizationError(`the visualization has more than ${MOST_POINTS / 2} points`);
  }
  for (let index = 0; index < list.length; index++) {
    const coordinate = list[index];
    if (typeof coordinate !== "number" || !Number.isFinite(coordinate)) {
      throw new VisualizationError(
        `${where}: \`points[${index}]\` must be a finite number, not ${describe(coordinate)}`,
      );
    }
  }
}

function image(item: Record<string, unknown>, where: string, totals: Totals): void {
  if (item.smooth !== undefined && typeof item.smooth !== "boolean") {
    throw new VisualizationError(`${where}: \`smooth\` must be true or false`);
  }
  if (item.rendered === undefined) {
    const { pixels, columns, rows } = item;
    for (const [name, count] of [
      ["columns", columns],
      ["rows", rows],
    ] as const) {
      if (typeof count !== "number" || !Number.isInteger(count) || count < 1) {
        throw new VisualizationError(`${where}: \`${name}\` must be a positive whole number`);
      }
      if (count > MOST_SIDE) {
        throw new VisualizationError(`${where}: \`${name}\` must be at most ${MOST_SIDE}`);
      }
    }
    if (!(pixels instanceof Uint8ClampedArray || pixels instanceof Uint8Array)) {
      throw new VisualizationError(
        `${where}: \`pixels\` must be a Uint8ClampedArray of RGBA bytes`,
      );
    }
    const count = (columns as number) * (rows as number);
    if (pixels.length !== count * 4) {
      throw new VisualizationError(
        `${where}: \`pixels\` holds ${pixels.length} bytes, not ${count * 4} for ${columns}×${rows} RGBA pixels`,
      );
    }
    totals.pixels += count;
  } else {
    if (item.pixels !== undefined || item.columns !== undefined || item.rows !== undefined) {
      throw new VisualizationError(`${where}: an image has either a canvas or pixels`);
    }
    if (typeof ImageBitmap === "undefined" || !(item.rendered instanceof ImageBitmap)) {
      throw new VisualizationError(`${where}: \`rendered\` is not an image`);
    }
    if (item.rendered.width > MOST_SIDE || item.rendered.height > MOST_SIDE) {
      throw new VisualizationError(
        `${where}: \`rendered\` must be at most ${MOST_SIDE} pixels a side`,
      );
    }
    totals.pixels += item.rendered.width * item.rendered.height;
  }
  if (totals.pixels > MOST_PIXELS) {
    throw new VisualizationError(`the visualization's images hold more than ${MOST_PIXELS} pixels`);
  }
}

export function isLine(item: Shape): boolean {
  return item.type === "line" || item.type === "polyline";
}

/** Releases GPU memory for any transferred `ImageBitmap`s in a visualization when it is discarded or fails validation. */
export function closeImages(visualization: unknown): void {
  if (typeof ImageBitmap === "undefined") {
    return;
  }
  let budget = MOST_SHAPES;
  const walk = (list: unknown, depth: number) => {
    if (!Array.isArray(list) || depth > MOST_DEPTH) {
      return;
    }
    for (const item of list) {
      if (budget-- <= 0) {
        return;
      }
      if (typeof item === "object" && item !== null) {
        const { rendered, shapes: inner } = item as Record<string, unknown>;
        if (rendered instanceof ImageBitmap) {
          rendered.close();
        }
        walk(inner, depth + 1);
      }
    }
  };
  if (typeof visualization === "object" && visualization !== null) {
    walk((visualization as Record<string, unknown>).shapes, 1);
  }
}

function describe(value: unknown): string {
  if (typeof value === "string") {
    return JSON.stringify(value.length > 40 ? `${value.slice(0, 40)}…` : value);
  }
  if (typeof value === "bigint") {
    return `${value}n`;
  }
  if (
    typeof value === "number" ||
    typeof value === "boolean" ||
    value === null ||
    value === undefined
  ) {
    return String(value);
  }
  return Array.isArray(value) ? "an array" : `a ${typeof value}`;
}
