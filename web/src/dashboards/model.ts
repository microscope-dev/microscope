export type View =
  | string
  | { mark: string; fields?: Record<string, string>; digest?: string; [option: string]: unknown };
export type Query = { sql: string; profile?: never } | { profile: "cpu"; sql?: never };
export type Panel = Query & { id: string; title: string; width: number; view: View };
export interface Dashboard {
  version: 1;
  title: string;
  panels: Panel[];
}

export const markOf = (view: View) => (typeof view === "string" ? view : view.mark);

export const defaultPanelHeight = 216;

export function boundedHeight(height: unknown): number {
  return typeof height === "number" && Number.isFinite(height)
    ? Math.max(120, Math.min(1200, Math.round(height)))
    : defaultPanelHeight;
}

export function panelHeight(view: View): number {
  return typeof view === "string" ? defaultPanelHeight : boundedHeight(view.panelHeight);
}

export function withPanelHeight(view: View, height: number): View {
  const settings: View = typeof view === "string" ? { mark: view } : { ...view };
  const pixels = boundedHeight(height);
  if (pixels === defaultPanelHeight) delete settings.panelHeight;
  else settings.panelHeight = pixels;
  return Object.keys(settings).length === 1 ? settings.mark : settings;
}

/** What a span or log carries, such as `http.route`. */
export type Attributes = Record<string, string>;
export interface SpanEvent {
  ts: string | number;
  name: string;
  attrs: Attributes;
}
export type Cell = string | number | boolean | null | string[] | Attributes | SpanEvent[];

/** A cell as plain text or a number. Maps and events become JSON. */
export function flatCell(value: Cell): string | number | boolean | null | string[] {
  if (value === null || typeof value !== "object") return value;
  const texts = Array.isArray(value) ? value.filter((item) => typeof item === "string") : [];
  return Array.isArray(value) && texts.length === value.length ? texts : JSON.stringify(value);
}

export interface Column {
  name: string;
  type: string;
  unit?: string;
}
export interface Coverage {
  fromNs?: string;
  toNs?: string;
  resolution?: string;
  truncated: boolean;
}
export interface Rows extends Coverage {
  kind: "rows";
  columns: Column[];
  rows: Cell[][];
}
export interface Frame {
  key: string;
  name: string;
  parent: number | null;
  depth: number;
  self: number;
  inclusive: number;
  baseline?: number;
}
export interface Tree extends Coverage {
  kind: "tree";
  frames: Frame[];
  unit: string;
}
export type Result = Rows | Tree;
