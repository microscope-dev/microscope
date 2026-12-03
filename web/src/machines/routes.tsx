import { type RouteDefinition, useParams } from "@solidjs/router";
import { lazy, Show } from "solid-js";

import { NotFound } from "../pages/Placeholder";

const MachinesPage = lazy(() => import("./List"), { export: "MachinesPage" });
const MachinePage = lazy(() => import("./Detail"), { export: "MachinePage" });
const AddMachinePage = lazy(() => import("./Add"), { export: "AddPage" });
const KeysPage = lazy(() => import("./Keys"), { export: "KeysPage" });

function MachineDetail() {
  const params = useParams<{ id: string }>();
  const id = () => (/^\d{1,15}$/u.test(params.id) ? Number(params.id) : null);
  return (
    <Show when={id()} keyed fallback={<NotFound />}>
      {(each) => <MachinePage id={each} />}
    </Show>
  );
}

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: MachinesPage },
  { path: "/add", component: AddMachinePage },
  { path: "/keys", component: KeysPage },
  { path: "/:id", component: MachineDetail },
];
