import { labelSources, type LoadedSource } from "../sources";

export interface Hit {
  path: string;
  line: number;
  column?: number;
  name?: string;
  text?: string;
}
export const basename = (path: string) => path.split("/").at(-1) ?? path;
export const directory = (path: string) => path.slice(0, Math.max(0, path.lastIndexOf("/")));
export function titleOf(path: string, others: readonly string[]) {
  const parts = path.split("/");
  const peers = others.filter((other) => other !== path && basename(other) === basename(path));
  if (peers.length === 0) return basename(path);
  let count = 2;
  while (
    count < parts.length &&
    peers.some((other) => other.endsWith("/" + parts.slice(-count).join("/")))
  )
    count += 1;
  return basename(path) + " (" + parts.slice(-count, -1).join("/") + ")";
}

export function inventory(known: readonly LoadedSource[], extra: readonly string[]) {
  const paths = new Set(known.map((s) => s.path));
  const files = known.filter((s) => !s.path.startsWith("<") && !s.path.startsWith("node:"));
  for (const path of extra) {
    if (!paths.has(path)) {
      files.push({ path, name: basename(path), deemphasized: false });
      paths.add(path);
    }
  }
  return labelSources(files).map(({ source, label }) => ({
    path: source.path,
    name: source.name,
    deemphasized: source.deemphasized,
    origin: source.origin,
    label,
    norm: label.toLowerCase(),
    file: source.name.toLowerCase(),
    section: source.deemphasized
      ? source.origin === "node_modules" ||
        /\/(?:registry|pkg\/mod|node_modules)\//u.test(source.path)
        ? "Dependencies"
        : "Runtime"
      : "Project",
  }));
}
export type FileEntry = ReturnType<typeof inventory>[number];

// Score each space-separated fragment independently. Reward tight matches,
// word boundaries and the filename itself, then break ties by path.
function token(s: string, q: string) {
  let pos = -1;
  let bonus = 0;
  let first = 0;
  for (let i = 0; i < q.length; i += 1) {
    const next = s.indexOf(q.charAt(i), pos + 1);
    if (next < 0) return -Infinity;
    if (!i) first = next;
    if (!next || "/._-".includes(s.charAt(next - 1))) bonus += 10;
    if (i && next === pos + 1) bonus += 9;
    pos = next;
  }
  return (
    bonus -
    (pos - first - q.length + 1) * 1.7 +
    (s.startsWith(q) ? 45 : s.includes(q) ? 30 : 0) +
    (s === q ? 100 : 0)
  );
}

export function findFiles(
  files: readonly FileEntry[],
  query: string,
  current: string,
  recent: readonly string[],
  all: boolean,
): Hit[] {
  const suffix = /:(\d+)$/u.exec(query.trim());
  const line = suffix ? Number(suffix[1]) : 0;
  const text = query.trim().replace(/:\d*$/u, "").trim().toLowerCase();
  if (!text && query.startsWith(":")) return current ? [{ path: current, line }] : [];
  const tokens = text.split(/\s+/u);
  const parent = directory(current);
  const scores: { file: FileEntry; score: number }[] = [];
  for (const file of files) {
    if (file.deemphasized && !all) continue;
    let score = -0.15 * file.norm.length;
    if (text) {
      for (const t of tokens) {
        const path = token(file.norm, t);
        if (path === -Infinity) {
          score = path;
          break;
        }
        score += Math.max(path, token(file.file, t) + 25);
      }
    } else {
      const at = recent.indexOf(file.path);
      if (file.deemphasized) score -= 50;
      score += at >= 0 ? 1000 - at : parent && directory(file.path) === parent ? 100 : 0;
    }
    if (Number.isFinite(score)) scores.push({ file, score });
  }
  scores.sort((a, b) => b.score - a.score || a.file.label.localeCompare(b.file.label));
  return scores
    .slice(0, 80)
    .map(({ file }) => ({ path: file.path, line, name: file.name, text: directory(file.label) }));
}

export interface Folder {
  name: string;
  id: string;
  folders: Map<string, Folder>;
  files: FileEntry[];
}
function folder(name: string, id: string): Folder {
  return { name, id, folders: new Map(), files: [] };
}
export function fileTree(files: readonly FileEntry[]) {
  const root = folder("", "");
  for (const file of files) {
    let node = root;
    const parts = file.label.split("/").slice(0, -1);
    for (const name of [file.section, ...parts]) {
      if (!name) continue;
      const next: Folder = node.folders.get(name) ?? folder(name, node.id + "/" + name);
      node.folders.set(name, next);
      node = next;
    }
    node.files.push(file);
  }
  return root;
}

export function treeRows(
  root: Folder,
  expanded: ReadonlyMap<string, boolean>,
  current: string,
  filter: string,
) {
  const rows: { name: string; depth: number; id: string; open: boolean; path?: string }[] = [];
  const walk = (node: Folder, depth: number) => {
    const children = [...node.folders.values()];
    if (depth) children.sort((a, b) => a.name.localeCompare(b.name));
    else children.sort((a, b) => Number(b.name === "Project") - Number(a.name === "Project"));
    for (let child of children) {
      let name = child.name;
      if (depth > 0)
        while (child.files.length === 0 && child.folders.size === 1) {
          const next = child.folders.values().next().value;
          if (!next) break;
          child = next;
          name += "/" + child.name;
        }
      const open =
        Boolean(filter) ||
        (expanded.get(child.id) ?? (child.id === "/Project" || current.startsWith(child.id + "/")));
      rows.push({ name, id: child.id, depth, open });
      if (open) walk(child, depth + 1);
    }
    for (const f of node.files.toSorted((a, b) => a.name.localeCompare(b.name))) {
      rows.push({ name: f.name, depth, path: f.path, id: f.path, open: false });
    }
  };
  walk(root, 0);
  return rows;
}
