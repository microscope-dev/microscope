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

function score(token: string, title: string, extra: string): number {
  const index = title.indexOf(token);
  if (index === 0) {
    return 4;
  }
  if (index > 0) {
    return /[\s\-/]/u.test(title[index - 1] ?? "") ? 3 : 2;
  }
  if (extra.includes(token)) {
    return 1;
  }
  return subsequence(token, title) ? 0.5 : 0;
}

/**
 * Commands that match every word of the query, best first. Words match the title, then the
 * group and keywords, then letters of the title in order. Ties keep their given order.
 */
export function commandIndex<T extends Command>(commands: readonly T[]) {
  const index = commands.map((command) => ({
    command,
    title: command.title.toLowerCase(),
    extra: `${command.group} ${command.keywords ?? ""}`.toLowerCase(),
  }));
  return (query: string) => {
    const text = query.toLowerCase().trim();
    const tokens = text.split(/\s+/u);
    const ranked: { command: T; total: number }[] = [];
    for (const { command, title, extra } of index) {
      let total = 0;
      for (const token of tokens) {
        const each = score(token, title, extra);
        if (!each) {
          total = 0;
          break;
        }
        total += each;
      }
      if (total) ranked.push({ command, total: title === text ? 5 : total / tokens.length });
    }
    return ranked.toSorted((a, b) => b.total - a.total);
  };
}
