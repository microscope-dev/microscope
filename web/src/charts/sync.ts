import { type Accessor, createSignal, type Setter } from "solid-js";

/** A crosshair at an x value, and the chart that put it there. */
export interface Cursor {
  x: number;
  source: object;
}

const groups = new Map<string, [Accessor<Cursor | null>, Setter<Cursor | null>]>();

/** Charts that share a group name share one crosshair, so hovering one marks the same x in all. */
export function syncGroup(name: string): [Accessor<Cursor | null>, Setter<Cursor | null>] {
  let group = groups.get(name);
  if (!group) {
    group = createSignal<Cursor | null>(null);
    groups.set(name, group);
  }
  return group;
}
