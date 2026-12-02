export interface Command {
  id: string;
  title: string;
  /** Shown beside the title, such as "Go to" or "View". */
  group: string;
  keywords?: string;
  shortcut?: string;
  disabled?: boolean;
  run: () => void;
}

function subsequence(needle: string, haystack: string): boolean {
  let at = 0;
  for (const char of haystack) {
    if (char === needle[at]) {
      at += 1;
      if (at === needle.length) {
        return true;
      }
    }
  }
  return needle.length === 0;
}

function score(token: string, command: Command): number {
  const title = command.title.toLowerCase();
  const index = title.indexOf(token);
  if (index === 0) {
    return 4;
  }
  if (index > 0) {
    return /[\s\-/]/u.test(title[index - 1] ?? "") ? 3 : 2;
  }
  const extra = `${command.group} ${command.keywords ?? ""}`.toLowerCase();
  if (extra.includes(token)) {
    return 1;
  }
  return subsequence(token, title) ? 0.5 : 0;
}

/**
 * Commands that match every word of the query, best first. Words match the title, then the
 * group and keywords, then letters of the title in order. Ties keep their given order.
 */
export function matchCommands(commands: readonly Command[], query: string): Command[] {
  const tokens = query.toLowerCase().split(/\s+/u).filter(Boolean);
  if (tokens.length === 0) {
    return [...commands];
  }
  const ranked: { command: Command; total: number; at: number }[] = [];
  for (const [at, command] of commands.entries()) {
    let total = 0;
    for (const token of tokens) {
      const each = score(token, command);
      if (each === 0) {
        total = 0;
        break;
      }
      total += each;
    }
    if (total > 0) {
      ranked.push({ command, total, at });
    }
  }
  ranked.sort((a, b) => b.total - a.total || a.at - b.at);
  return ranked.map((entry) => entry.command);
}
