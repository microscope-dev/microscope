declare namespace microscope {

  type Value =
    | null
    | boolean
    | number
    | bigint
    | string
    | Value[]
    | Int8Array
    | Uint8Array
    | Int16Array
    | Uint16Array
    | Int32Array
    | Uint32Array
    | BigInt64Array
    | BigUint64Array
    | Float32Array
    | Float64Array
    | { [member: string]: Value };

  interface Enumerator {
    name: string | null;
    value: number | bigint;
  }

  interface Variant {
    variant: string;
    value?: Value;
  }

  type Inputs = Record<string, any>;

  type Cell = string | number | boolean | null | string[];
  type Option = string | number | boolean;
  interface Dashboard<Row, Options = Record<string, Option>> {
    projection: string;
    rows: Row[];
    options: Options;
    height: number;
    units: Record<string, string>;
    columns?: string[];
    top: number;
    step: number;
    extent?: number;
    range: { fromNs?: string; toNs?: string; resolution?: string; truncated: boolean };
  }
  type Table = Dashboard<{ cells: Cell[] }> & { columns: string[] };
  type Series<Options = Record<string, Option>> = Dashboard<
    { time: string | number; x: number; value: number | null }, Options
  > & { extent: number };

  interface Context<I = Inputs> {

    previous: I | null;

    paths: { readonly [K in keyof I]: string | null };

    width: number;
    theme: "light" | "dark";
  }

  type Color = string;

  interface Style {
    fill?: Color;
    stroke?: Color;
    strokeWidth?: number;
    opacity?: number;

    dash?: number[];

    title?: string;

    select?: string;
  }

  interface Rect extends Style {
    x: number;
    y: number;
    width: number;
    height: number;
    radius?: number;
  }
  interface Circle extends Style {
    x: number;
    y: number;
    r: number;
  }
  interface Line extends Style {
    x1: number;
    y1: number;
    x2: number;
    y2: number;
  }
  interface Points extends Style {

    points: ArrayLike<number>;
  }
  interface Path extends Style {

    d: string;
  }
  interface Text extends Style {
    x: number;
    y: number;
    text: string;
    size?: number;
    weight?: "normal" | "bold" | number;
    family?: "sans" | "mono";
    anchor?: "start" | "middle" | "end";
    baseline?: "auto" | "alphabetic" | "middle" | "central" | "hanging" | "ideographic";
  }
  interface Group extends Style {
    shapes: Shape[];
    x?: number;
    y?: number;
    scale?: number;

    rotate?: number;
  }
  interface Pixels extends Style {
    x: number;
    y: number;
    width: number;
    height: number;

    pixels: Uint8ClampedArray | Uint8Array;
    columns: number;
    rows: number;

    smooth?: boolean;
  }
  interface Canvas extends Style {
    x: number;
    y: number;
    width: number;
    height: number;

    canvas: OffscreenCanvas;
    smooth?: boolean;
  }

  interface Shape {
    readonly type: string;
  }

  interface Visualization {
    readonly type: "visualization";
    width: number;
    height: number;
    shapes: Shape[];
    caption?: string;
    bands?: { top: number; end: number; spans: [number, number, number][] }[];
    timeAxis?: { fromNs: string; toNs: string };
  }

  interface Theme {
    ink: string;
    ink2: string;
    ink3: string;
    paper: string;
    surface: string;
    line: string;
    accent: string;
    changed: string;
    good: string;
    bad: string;

    series: readonly string[];
    /** From few to many, for heatmaps. */
    heat: readonly string[];
  }

  type Visualizer<I = Inputs> = (input: I, context: Context<I>) => Visualization | Promise<Visualization>;
  function draw<I = Inputs>(render: Visualizer<I>): void;

  function visualization(visualization: Omit<Visualization, "type">): Visualization;
  function canvas(width: number, height: number): OffscreenCanvas;
  const format: { compact(value: number): string; grouped(value: number): string };
  function rect(rect: Rect): Shape;
  function circle(circle: Circle): Shape;
  function line(line: Line): Shape;
  function polyline(polyline: Points): Shape;
  function polygon(polygon: Points): Shape;
  function path(path: Path): Shape;
  function text(text: Text): Shape;
  function group(group: Group): Shape;
  function image(image: Pixels | Canvas): Shape;

  const theme: Theme;

  function zone(ns: bigint): string;
  function wall(ns: bigint): bigint;

  function same(a: unknown, b: unknown): boolean;
  const color: {

    scale(t: number, from: string, to: string): string;
  };
}
