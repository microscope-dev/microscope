import type { Command } from "../ui/commands";

/**
 * Files dropped on the Profiler hub, waiting for the capture workspace to open them. Files
 * cannot go in a URL, so the hub leaves them here and navigates; the workspace takes them once.
 */
let waiting: readonly File[] = [];

export function handOff(files: readonly File[]) {
  waiting = files;
}

export function takeHandedOff(): readonly File[] {
  const files = waiting;
  waiting = [];
  return files;
}

export function openCaptureCommand(navigate: (href: string) => void): Command {
  return {
    id: "capture.open",
    title: "Open capture files…",
    keywords: "local .usprof recording compare import profile disk",
    group: "Quick actions",
    run: () => {
      // An already mounted workspace must handle the selection without navigating.
      const picker = document.querySelector<HTMLInputElement>("[data-capture-picker]");
      if (picker) {
        picker.click();
        return;
      }
      const input = document.createElement("input");
      input.type = "file";
      input.accept = ".usprof";
      input.multiple = true;
      input.addEventListener("change", () => {
        if (!input.files?.length) return;
        handOff([...input.files]);
        navigate("/app/dashboards/local");
      });
      input.click();
    },
  };
}
