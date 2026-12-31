import type { RouteDefinition } from "@solidjs/router";

import { BenchPage } from "./BenchPage";

export const routes: readonly RouteDefinition[] = [{ path: "/", component: BenchPage }];
