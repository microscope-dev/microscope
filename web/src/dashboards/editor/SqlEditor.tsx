import { autocompletion, type Completion, ifNotIn } from "@codemirror/autocomplete";
import { defaultKeymap, history, historyKeymap, isolateHistory } from "@codemirror/commands";
import { SQLDialect } from "@codemirror/lang-sql";
import { HighlightStyle, syntaxHighlighting, syntaxTree } from "@codemirror/language";
import { ChangeSet, Compartment, Text } from "@codemirror/state";
import { EditorView, keymap } from "@codemirror/view";
import { tags } from "@lezer/highlight";
import { createEffect, onCleanup, untrack } from "solid-js";

import type { Catalog } from "../validate";

const highlight = syntaxHighlighting(
  HighlightStyle.define([
    { tag: tags.keyword, color: "var(--syntax-keyword)" },
    { tag: tags.standard(tags.name), color: "var(--syntax-function)" },
    { tag: tags.string, color: "var(--syntax-string)" },
    { tag: [tags.number, tags.bool, tags.null], color: "var(--syntax-number)" },
    { tag: tags.comment, color: "var(--ink-muted)", fontStyle: "italic" },
  ]),
);

const theme = EditorView.theme({
  "&": { background: "var(--bg-surface)", height: "100%" },
  "&.cm-focused": { outline: "2px solid var(--focus-ring)", outlineOffset: "-2px" },
  ".cm-scroller": {
    fontFamily: "var(--font-mono)",
    fontSize: "var(--font-code)",
    overflow: "auto",
  },
  ".cm-content": { padding: "var(--space-3) 0", caretColor: "var(--ink-primary)" },
  ".cm-line": { padding: "0 var(--space-4)" },
  ".cm-tooltip": {
    background: "var(--bg-elevated)",
    color: "var(--ink-primary)",
    borderColor: "var(--border-strong)",
  },
  ".cm-tooltip-autocomplete > ul > li[aria-selected]": {
    background: "var(--accent)",
    color: "var(--accent-fg)",
  },
});

const keywords =
  "select distinct from as where group by having order asc desc limit offset and or not in is like ilike between case when then else end cast interval filter";
const parser = SQLDialect.define({ keywords }).language.parser;

// Edit only gaps between top-level tokens so strings, comments and FILTER (WHERE …) stay intact.
function formatting(text: string) {
  const changes = [];
  for (const statement of parser.parse(text).topNode.getChildren("Statement")) {
    for (let token = statement.firstChild; token; token = token.nextSibling) {
      const previous = token.prevSibling;
      if (!previous) continue;
      const gap = text.slice(previous.to, token.from);
      if (gap.trim()) continue;
      const clause =
        token.name === "Keyword" &&
        /^(from|where|group|having|order|limit|offset)$/iu.test(text.slice(token.from, token.to));
      let insert = gap;
      if (clause || previous.name === "LineComment") insert = "\n";
      else if (gap.includes("\n")) continue;
      else if (text[token.from] === ",") insert = "";
      else if (gap || text[previous.to - 1] === ",") insert = " ";
      if (insert !== gap) changes.push({ from: previous.to, to: token.from, insert });
    }
  }
  return ChangeSet.of(changes, text.length);
}

function layout(text: string) {
  if (text.length < 50 || text.includes("\n")) return text;
  return formatting(text)
    .apply(Text.of([text]))
    .toString();
}

function sqlSupport(catalog: Catalog | null) {
  const functions = catalog?.functions ?? [];
  const tables = catalog?.tables ?? [];
  const { language } = SQLDialect.define({
    keywords,
    builtin: functions.map((fn) => fn.name).join(" "),
  });
  const names = tables.map(({ name }) => ({ label: name, type: "class" }));
  const columns = new Map<string, Completion[]>();
  const all = new Map<string, Completion>();
  for (const table of tables) {
    const fields = table.columns.map((column) => ({
      label: column.name,
      type: "property",
      detail: column.type,
      info: column.description,
    }));
    columns.set(table.name, fields);
    for (const field of fields) all.set(field.label, field);
  }
  const expressions = [
    ...keywords.split(" ").map((word) => ({ label: word.toUpperCase(), type: "keyword" })),
    ...["TRUE", "FALSE", "NULL"].map((label) => ({ label, type: "constant" })),
    ...functions.map((fn) => ({ label: fn.name, type: "function", detail: fn.signature })),
  ];
  const complete = ifNotIn(
    ["String", "QuotedIdentifier", "LineComment", "BlockComment"],
    (context) => {
      const { state, pos } = context;
      const from = context.matchBefore(/\w+$/u)?.from ?? pos;
      const statement = syntaxTree(state).topNode.getChild("Statement");
      const source = statement
        ?.getChildren("Keyword")
        .find((token) => state.sliceDoc(token.from, token.to).toLowerCase() === "from");
      if (source && source.to < from && !state.sliceDoc(source.to, from).trim()) {
        return { from, options: names, validFor: /^\w*$/u };
      }
      const table = source?.nextSibling;
      const name = table && state.sliceDoc(table.from, table.to).toLowerCase();
      const fields = columns.get(name ?? "") ?? all.values();
      if (table && table.to < from && !state.sliceDoc(table.to, from).trim()) {
        return {
          from,
          options: ["WHERE", "GROUP BY", "HAVING", "ORDER BY", "LIMIT", "OFFSET"].map((label) => ({
            label,
            type: "keyword",
          })),
        };
      }
      if (from === pos && !context.explicit) {
        const previous = statement?.childBefore(from);
        if (
          previous?.name !== "Keyword" ||
          !/^(select|where|by|having|and|or)$/iu.test(state.sliceDoc(previous.from, previous.to))
        )
          return null;
        return { from, options: [...fields] };
      }
      return { from, options: [...fields, ...expressions] };
    },
  );
  return [language, language.data.of({ autocomplete: complete })];
}

export interface SqlControl {
  format: () => void;
  /** Puts text where the cursor is. */
  insert: (text: string) => void;
}

export function SqlEditor(props: {
  value: string;
  change: (value: string) => void;
  run: () => void;
  catalog: Catalog | null;
  control: (control: SqlControl) => void;
}) {
  const schema = new Compartment();
  const editor = new EditorView({
    doc: layout(untrack(() => props.value)),
    extensions: [
      EditorView.contentAttributes.of({ "aria-label": "SQL", "aria-multiline": "true" }),
      EditorView.lineWrapping,
      theme,
      highlight,
      schema.of([]),
      autocompletion(),
      history(),
      // Ctrl or Cmd on any platform, like Ctrl+K. These come first because the default keymap
      // binds Cmd+Enter on a Mac to inserting a blank line.
      keymap.of([
        ...["Ctrl-Enter", "Meta-Enter"].map((key) => ({
          key,
          run: () => {
            props.run();
            return true;
          },
        })),
        ...defaultKeymap,
        ...historyKeymap,
      ]),
      EditorView.updateListener.of((update) => {
        if (update.docChanged) props.change(update.state.doc.toString());
      }),
    ],
  });
  createEffect(
    () => props.catalog,
    (catalog) => {
      editor.dispatch({ effects: schema.reconfigure(sqlSupport(catalog)) });
    },
  );
  createEffect(
    () => props.value,
    (value) => {
      const current = editor.state.doc.toString();
      if (value === current) return;
      const insert = layout(value);
      if (insert !== current)
        editor.dispatch({ changes: { from: 0, to: editor.state.doc.length, insert } });
    },
  );
  onCleanup(() => editor.destroy());
  untrack(() => props.control)({
    format: () => {
      const changes = formatting(editor.state.doc.toString());
      if (!changes.empty) editor.dispatch({ changes, annotations: isolateHistory.of("full") });
      editor.focus();
    },
    insert: (text) => {
      editor.dispatch(editor.state.replaceSelection(text), { scrollIntoView: true });
      editor.focus();
    },
  });
  return editor.dom;
}
