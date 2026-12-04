// @antithesishq/bombadil@0.8.0 ships dist/browser/extras/resources.d.ts without listing it in exports.
declare module "@antithesishq/bombadil/browser/extras/resources" {
  import type { Formula } from "@antithesishq/bombadil";

  export type ResourceMetric =
    | "js_heap_used"
    | "js_heap_total"
    | "dom_nodes"
    | "js_event_listeners"
    | "layout_objects";

  export interface ResourceLeakOptions {
    metric: ResourceMetric;
    growthLimit: number;
    windowMillis: number;
  }

  export function noResourceLeak(options: ResourceLeakOptions): Formula;
}
