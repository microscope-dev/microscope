/**
 * Source text for a capture's files. The engine in the browser cannot read files, so the
 * panes ask microscope web for them by path; anywhere else there is no file to read.
 */

/** A file's lines, or a rejection that says why the file cannot be shown. */
export type ReadSource = (path: string) => Promise<string[]>;

export const NO_SOURCES: ReadSource = () =>
  Promise.reject(
    new Error("Source files show only in microscope web, which reads them from its machine"),
  );

/** Reads through microscope web's /api/source, once a path. */
export function localSources(): ReadSource {
  const cache = new Map<string, Promise<string[]>>();
  return (path) => {
    let read = cache.get(path);
    if (!read) {
      read = fetchSource(path);
      cache.set(path, read);
    }
    return read;
  };
}

async function fetchSource(path: string): Promise<string[]> {
  if (!path.startsWith("/")) {
    throw new Error(`${path} is not an absolute path`);
  }
  const url = `/api/source${path
    .split("/")
    .map((part) => encodeURIComponent(part))
    .join("/")}`;
  let response: Response;
  try {
    response = await fetch(url, { credentials: "same-origin" });
  } catch {
    throw new Error("microscope web is not running, so source files cannot be read");
  }
  if (response.status === 404) {
    throw new Error(`${path} does not exist on this machine`);
  }
  if (response.status === 403) {
    throw new Error(await response.text());
  }
  if (!response.ok) {
    throw new Error(`Could not read ${path}: ${await response.text()}`);
  }
  // A static host answers every path with the app's HTML.
  if (!response.headers.get("content-type")?.startsWith("text/plain")) {
    throw new Error("This server does not serve source files");
  }
  return (await response.text()).split(/\r?\n/u);
}
