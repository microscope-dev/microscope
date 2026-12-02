import { useRuntime } from "../runtime";
import { useWorkspaceChrome, type WorkspaceMenu } from "../shell/chrome";
import { toast } from "../ui/Toast";

import styles from "./pages.module.css";

const copyLink = () => {
  navigator.clipboard.writeText(window.location.href).then(
    () => toast({ message: "Link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

const soon = (id: string, label: string, shortcut?: string) => ({
  kind: "item" as const,
  id,
  label,
  disabled: true,
  ...(shortcut ? { shortcut } : {}),
  run: () => {},
});

const DEBUG_MENUS: readonly WorkspaceMenu[] = [
  {
    label: "File",
    items: [
      { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
      soon("new-session", "New debug session…", "Ctrl+N"),
      soon("attach", "Attach to process…"),
    ],
  },
  { label: "View", items: [soon("reset-layout", "Reset layout")] },
  {
    label: "Debug",
    items: [
      soon("continue", "Continue", "F5"),
      soon("step-over", "Step over", "F10"),
      soon("step-into", "Step into", "F11"),
    ],
  },
];

const profileMenus = (cloud: boolean): WorkspaceMenu[] => [
  {
    label: "File",
    items: [
      { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
      soon("open-capture", "Open capture…"),
    ],
  },
  { label: "View", items: [soon("reset-layout", "Reset layout")] },
  {
    label: "Profile",
    items: [soon("diff", "Compare with…"), ...(cloud ? [soon("pin", "Pin session")] : [])],
  },
];

/**
 * A workspace's frame: it owns the top bar's menu slot while mounted. The dock and panes come in
 * epic 2, and the debugger and profiler fill them in epics 4 and 5.
 */
export function WorkspaceFrame(props: { kind: "debugger" | "profiler"; title: string }) {
  const runtime = useRuntime();
  useWorkspaceChrome({
    menus: props.kind === "debugger" ? DEBUG_MENUS : profileMenus(runtime.mode === "cloud"),
  });
  return (
    <div class={styles.workspace}>
      <h1 class="visually-hidden">{props.title}</h1>
      <div class={styles.workspaceBody}>
        <p>
          {props.title}. Panes arrive in epic 2, and the {props.kind} fills them in epic{" "}
          {props.kind === "debugger" ? 4 : 5}.
        </p>
      </div>
    </div>
  );
}
