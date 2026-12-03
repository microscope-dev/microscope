/**
 * How the fleet workspace shows its scope, as URL state beside the scope's own: the pane
 * layout and tabs, the open sandwich, the call tree's direction, the breakdown's dimension, and
 * the flamegraph's zoom and search. A shared link opens the same view.
 */
import type { Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { layoutParam } from "../dock/param";
import { oneOf, text } from "../url";

export const PANE = {
  overTime: "over-time",
  machines: "machines",
  breakdown: "breakdown",
  flame: "flamegraph",
  functions: "functions",
  tree: "tree",
} as const;

const CODES = {
  [PANE.overTime]: "o",
  [PANE.machines]: "m",
  [PANE.breakdown]: "b",
  [PANE.flame]: "f",
  [PANE.functions]: "t",
  [PANE.tree]: "c",
};

export const PRESETS: readonly [Preset, ...Preset[]] = [
  {
    id: "overview",
    label: "Overview",
    layout: split(
      "column",
      [
        group([PANE.overTime]),
        split(
          "row",
          [group([PANE.machines, PANE.breakdown]), group([PANE.flame, PANE.functions, PANE.tree])],
          [0.28, 0.72],
        ),
      ],
      [0.2, 0.8],
    ),
  },
  {
    id: "flame",
    label: "Flamegraph focus",
    layout: split(
      "row",
      [group([PANE.flame, PANE.tree]), group([PANE.functions, PANE.machines])],
      [0.65, 0.35],
    ),
  },
];

/** The breakdown's dimension until someone picks another. */
export const DEFAULT_BREAKDOWN = "service.version";

export const VIEW = {
  layout: layoutParam(CODES, PRESETS[0].layout),
  /** The function whose callers and callees are open under Top Functions. */
  fx: text(""),
  tree: oneOf(["top", "bottom"], "top"),
  bd: text(DEFAULT_BREAKDOWN),
  /** The flamegraph's zoomed frame, as a stack path. */
  fg: text(""),
  /** The flamegraph's search. */
  q: text(""),
};
