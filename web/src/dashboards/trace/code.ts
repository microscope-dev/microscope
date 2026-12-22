import type { ProfileKey } from "../../profiler/model";
import type { Frame, Tree } from "../model";

/** Source files that come with a language, its runtime or a package manager. */
const LIBRARY_FILE = new RegExp(
  [
    String.raw`/lib(64)?/python\d`,
    "/(site|dist)-packages/",
    "/rustc/",
    "/rustlib/",
    String.raw`/\.cargo/(registry|git)/`,
    "/node_modules/",
    "/pkg/mod/",
    // The standard library's packages, unlike others, have no domain in their path.
    String.raw`/go/src/[^/.]+/`,
    "/include/",
    "^/build/",
    "^(node|internal):?/?",
    "^<frozen ",
  ].join("|"),
  "u",
);

/** Shared libraries, the kernel, and the programs that run scripts. */
const LIBRARY_MODULE =
  /\.so(\.|$)|\.dylib$|\.dll$|^\[|\/(python|node|ruby|perl|php|java|bun|deno)[\d.]*$/u;

/**
 * Functions of the Rust and C++ standard libraries, of common Rust crates, and of thread startup.
 * Only for builds that name functions without their files, where the name is all there is.
 */
const LIBRARY_NAME = new RegExp(
  [
    // `<alloc::vec::Vec<T> as Trait>::f` belongs to alloc, whatever T is.
    String.raw`^[<&*(]*((dyn|impl|mut|const) )*(${[
      "std|core|alloc|proc_macro|__rustc|__gnu_cxx",
      "(tokio|futures|hyper|tracing|opentelemetry|serde|sqlx|crossbeam|rayon|regex)(_[a-z_]+)?",
      "axum(_core|_extra)?|tower(_http|_layer|_service)?|http(_body|_body_util|arse)?|h2|mio",
      "reqwest|rustls|tonic|prost|bytes|hashbrown|parking_lot(_core)?|memchr|smallvec",
    ].join("|")})::`,
    // Methods of slices and primitive types.
    String.raw`^<(\[|&?(str|char|bool|[iuf](8|16|32|64|128|size))\b)`,
    "^(_start|start_thread|clone3?|__libc_start.*|__rust_.*)$",
  ].join("|"),
  "u",
);

/** Whether a frame looks like the application's own code, going by where it comes from. */
export function isOwn({ name, kind, file, module }: ProfileKey): boolean {
  if (kind !== "function") return false;
  if (module && LIBRARY_MODULE.test(module)) return false;
  return file ? !LIBRARY_FILE.test(file) : Boolean(module) && !LIBRARY_NAME.test(name);
}

interface Node {
  key: string;
  name: string;
  depth: number;
  self: number;
  children: Map<string, Node>;
}

/**
 * The tree with only the application's own frames. Time in anything else goes to the frame that
 * called it. Returns null when no frame is left.
 */
export function ownCode(tree: Tree, own: (index: number) => boolean): Tree | null {
  const top = new Map<string, Node>();
  const owners: (Node | undefined)[] = [];
  for (const [i, frame] of tree.frames.entries()) {
    const owner = frame.parent === null ? undefined : owners[frame.parent];
    if (!own(i)) {
      if (owner) owner.self += frame.self;
      owners.push(owner);
      continue;
    }
    const siblings = owner?.children ?? top;
    const key = `${owner?.key ?? ""}/${frame.name}`;
    const merged = siblings.get(key) ?? {
      key,
      name: frame.name,
      depth: owner ? owner.depth + 1 : 0,
      self: 0,
      children: new Map<string, Node>(),
    };
    siblings.set(key, merged);
    merged.self += frame.self;
    owners.push(merged);
  }
  if (top.size === 0) return null;

  const frames: Frame[] = [];
  const pending = [...top.values()].toReversed().map((each) => ({ each, parent: -1 }));
  for (let next = pending.pop(); next; next = pending.pop()) {
    const { children, ...frame } = next.each;
    frames.push({ ...frame, inclusive: frame.self, parent: next.parent < 0 ? null : next.parent });
    const at = frames.length - 1;
    for (const each of [...children.values()].toReversed()) pending.push({ each, parent: at });
  }
  // Parents come before their children, so adding up from the end is enough.
  for (const frame of frames.toReversed()) {
    const parent = frame.parent === null ? undefined : frames[frame.parent];
    if (parent) parent.inclusive += frame.inclusive;
  }
  return { ...tree, frames };
}
