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
