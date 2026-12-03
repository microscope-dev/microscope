/**
 * A dock layout as one short URL parameter, so a shared link opens the same panes and tabs.
 *
 * Each pane has a one-letter code. A tab group is its codes, with `*` after the active one when
 * the group has more than one. A split is `_r` or `_c` and its sizes in thousandths joined by
 * `.`, and its children follow it. Tokens are joined by `-`, so the overview layout reads
 * `_c220.780-o-_r280.720-m*b-f*tc`. Every character is one URLSearchParams leaves alone.
 */
import type { Codec } from "../url";
import { type Layout, type LayoutNode, type PaneId, parseLayout } from "./layout";

const SPLIT = /^_([rc])(\d{1,4}(?:\.\d{1,4})+)$/u;
const GROUP = /^(?:[a-z]\*?)+$/u;

/**
 * The codec for a workspace's layout. A layout with every pane closed has no form here, so a
 * link to one opens the fallback.
 */
export function layoutParam(
  codes: Readonly<Record<PaneId, string>>,
  fallback: Layout,
): Codec<Layout> {
  const paneOf = new Map<string, PaneId>();
  for (const [pane, code] of Object.entries(codes)) {
    if (!/^[a-z]$/u.test(code) || paneOf.has(code)) {
      throw new Error(`pane ${pane} needs its own one-letter code, not ${code}`);
    }
    paneOf.set(code, pane);
  }
  const known = new Set(Object.keys(codes));

  const tokens = (node: LayoutNode, out: string[]) => {
    if (node.kind === "group") {
      const many = node.panes.length > 1;
      out.push(
        node.panes
          .map((pane) => `${codes[pane] ?? ""}${many && pane === node.active ? "*" : ""}`)
          .join(""),
      );
      return;
    }
    // Rounding the running sum keeps the thousandths summing to 1000, so a link reads back
    // to the same text.
    let sum = 0;
    const sizes = node.sizes.map((size) => {
      const before = Math.round(sum * 1000);
      sum += size;
      return Math.max(1, Math.round(sum * 1000) - before);
    });
    out.push(`_${node.dir === "row" ? "r" : "c"}${sizes.join(".")}`);
    for (const child of node.children) {
      tokens(child, out);
    }
  };

  const format = (layout: Layout) => {
    const out: string[] = [];
    if (layout) {
      tokens(layout, out);
    }
    return out.join("-");
  };

  const parse = (raw: string): Layout => {
    const list = raw.split("-");
    let at = 0;
    // Builds the stored-layout shape that parseLayout checks, so both share one validator.
    // Anything unreadable is undefined, which parseLayout rejects.
    const read = (depth: number): unknown => {
      const token = list[at];
      at += 1;
      if (token === undefined || depth > 32) {
        return undefined;
      }
      const splitToken = SPLIT.exec(token);
      if (splitToken) {
        const sizes = (splitToken[2] ?? "").split(".").map(Number);
        const dir = splitToken[1] === "r" ? "row" : "column";
        return { kind: "split", dir, sizes, children: sizes.map(() => read(depth + 1)) };
      }
      const letters = GROUP.test(token) ? (token.match(/[a-z]\*?/gu) ?? []) : [];
      const panes = letters.map((each) => paneOf.get(each.charAt(0)));
      const marked = letters.filter((each) => each.endsWith("*"));
      if (panes.length === 0 || panes.includes(undefined) || marked.length > 1) {
        return undefined;
      }
      const active = paneOf.get((marked[0] ?? letters[0] ?? "").charAt(0));
      return { kind: "group", panes, active };
    };
    const tree = read(0);
    // Trailing tokens mean the link was cut or edited; parseLayout would quietly drop panes.
    return at === list.length ? parseLayout(tree, known) : null;
  };

  return {
    fallback,
    parse: (raw) => {
      const layout = parse(raw);
      return layout !== null && format(layout) !== "" ? layout : null;
    },
    format,
    equal: (a, b) => format(a) === format(b),
  };
}
