// CodeMirror draws gutter markers and inline widgets from classes, so this file defines several.
// oxlint-disable max-classes-per-file
import {
  HighlightStyle,
  type LanguageSupport,
  StreamLanguage,
  type StreamParser,
  syntaxHighlighting,
} from "@codemirror/language";
import {
  Compartment,
  EditorState,
  type Range,
  RangeSet,
  StateEffect,
  StateField,
} from "@codemirror/state";
import {
  Decoration,
  type DecorationSet,
  EditorView,
  GutterMarker,
  gutter,
  keymap,
  lineNumbers,
  WidgetType,
} from "@codemirror/view";
import { tags } from "@lezer/highlight";

/** How a line's breakpoint looks: bound to code, waiting to bind, or switched off. */
export type Mark = "bound" | "pending" | "off" | "conditional";

export interface SourceState {
  /** The line the program is stopped at, if this file holds it. */
  pc: number | null;
  /** The line a link points at, shown apart from the PC. */
  target: number | null;
  marks: ReadonlyMap<number, Mark>;
  /** `name = value` hints shown after a line. */
  values: ReadonlyMap<number, string>;
}

export interface SourceEditor {
  setText(text: string, path: string): void;
  setState(state: SourceState): void;
  reveal(line: number): void;
  destroy(): void;
}

const setState = StateEffect.define<SourceState>();

const EMPTY: SourceState = { pc: null, target: null, marks: new Map(), values: new Map() };

const current = StateField.define<SourceState>({
  create: () => EMPTY,
  update: (value, transaction) => {
    for (const effect of transaction.effects) {
      if (effect.is(setState)) {
        return effect.value;
      }
    }
    return value;
  },
});

class Dot extends GutterMarker {
  readonly mark: Mark;

  constructor(mark: Mark) {
    super();
    this.mark = mark;
  }

  override eq(other: GutterMarker): boolean {
    return other instanceof Dot && other.mark === this.mark;
  }

  override toDOM(): Node {
    const dot = document.createElement("span");
    dot.className = `ms-bp ms-bp-${this.mark}`;
    dot.setAttribute("aria-hidden", "true");
    return dot;
  }
}

/** Sizes the gutter; it is never shown. */
class Spacer extends GutterMarker {
  override toDOM(): Node {
    const space = document.createElement("span");
    space.className = "ms-bp";
    return space;
  }
}

const DOTS: Record<Mark, Dot> = {
  bound: new Dot("bound"),
  pending: new Dot("pending"),
  off: new Dot("off"),
  conditional: new Dot("conditional"),
};

class Hint extends WidgetType {
  readonly text: string;

  constructor(text: string) {
    super();
    this.text = text;
  }

  override eq(other: WidgetType): boolean {
    return other instanceof Hint && other.text === this.text;
  }

  override toDOM(): HTMLElement {
    const hint = document.createElement("span");
    hint.className = "ms-hint";
    hint.textContent = this.text;
    return hint;
  }
}

const pcLine = Decoration.line({ class: "ms-pc" });
const targetLine = Decoration.line({ class: "ms-target" });

/** Lines past the end of the file are ignored: a stale breakpoint must not throw. */
function lineStart(state: EditorState, line: number): number | null {
  return line >= 1 && line <= state.doc.lines ? state.doc.line(line).from : null;
}

const decorations = EditorView.decorations.compute([current, "doc"], (state): DecorationSet => {
  const { pc, target, values } = state.field(current);
  const ranges: Range<Decoration>[] = [];
  for (const [line, deco] of [
    [target, targetLine],
    [pc, pcLine],
  ] as const) {
    const at = line === null ? null : lineStart(state, line);
    if (at !== null) {
      ranges.push(deco.range(at));
    }
  }
  for (const [line, text] of values) {
    if (line >= 1 && line <= state.doc.lines) {
      ranges.push(
        Decoration.widget({ widget: new Hint(text), side: 1 }).range(state.doc.line(line).to),
      );
    }
  }
  return Decoration.set(ranges, true);
});

const breakpointGutter = (onToggle: (line: number) => void) =>
  gutter({
    class: "ms-bp-gutter",
    markers: (view) => {
      const ranges: Range<GutterMarker>[] = [];
      for (const [line, mark] of view.state.field(current).marks) {
        const at = lineStart(view.state, line);
        if (at !== null) {
          ranges.push(DOTS[mark].range(at));
        }
      }
      return RangeSet.of(ranges, true);
    },
    initialSpacer: () => new Spacer(),
    domEventHandlers: {
      mousedown: (view, block) => {
        onToggle(view.state.doc.lineAt(block.from).number);
        return true;
      },
    },
  });

const style = HighlightStyle.define([
  { tag: [tags.keyword, tags.modifier, tags.controlKeyword], color: "var(--syntax-keyword)" },
  { tag: [tags.string, tags.special(tags.string), tags.character], color: "var(--syntax-string)" },
  { tag: [tags.number, tags.bool, tags.atom], color: "var(--syntax-number)" },
  {
    tag: [tags.comment, tags.lineComment, tags.blockComment],
    color: "var(--ink-muted)",
    fontStyle: "italic",
  },
  { tag: [tags.typeName, tags.className], color: "var(--syntax-type)" },
  {
    tag: [tags.function(tags.variableName), tags.definition(tags.variableName)],
    color: "var(--syntax-function)",
  },
  { tag: [tags.meta, tags.processingInstruction], color: "var(--ink-muted)" },
]);

const FOCUS_RING = { outline: "2px solid var(--focus-ring)", outlineOffset: "-2px" };

const theme = EditorView.theme({
  "&": {
    height: "100%",
    fontSize: "var(--font-code)",
    background: "var(--bg-surface)",
    color: "var(--ink-primary)",
  },
  ".cm-scroller": { fontFamily: "var(--font-mono)", lineHeight: "1.5" },
  ".cm-gutters": { background: "var(--bg-surface)", color: "var(--ink-muted)", border: "none" },
  ".cm-content": { caretColor: "var(--ink-primary)" },
  // :focus-within shows at once; CodeMirror sets .cm-focused a moment after focus moves.
  "&:focus-within": FOCUS_RING,
  "&.cm-focused": FOCUS_RING,
  "&.cm-focused .cm-cursor": { borderLeftColor: "var(--ink-primary)" },
  ".cm-activeLine": { background: "transparent" },
  ".ms-pc": { background: "var(--status-warn-bg)", boxShadow: "inset 3px 0 var(--status-warn)" },
  ".ms-target": { background: "var(--accent-soft)" },
  ".ms-hint": {
    marginLeft: "2ch",
    padding: "0 4px",
    borderRadius: "var(--radius-sm)",
    background: "var(--bg-sunken)",
    color: "var(--ink-muted)",
  },
  ".ms-bp-gutter": { width: "14px", cursor: "pointer" },
  ".ms-bp": {
    display: "inline-block",
    width: "9px",
    height: "9px",
    borderRadius: "50%",
    marginTop: "5px",
  },
  ".ms-bp-bound": { background: "var(--status-err)" },
  ".ms-bp-conditional": {
    background: "var(--status-err)",
    boxShadow: "0 0 0 2px var(--status-warn)",
  },
  ".ms-bp-pending": { border: "2px solid var(--status-err)" },
  ".ms-bp-off": { background: "var(--ink-subtle)" },
});

type Loader = () => Promise<StreamParser<unknown>>;

const LANGUAGES: readonly [RegExp, Loader][] = [
  [/\.rs$/u, async () => (await import("@codemirror/legacy-modes/mode/rust")).rust],
  [/\.go$/u, async () => (await import("@codemirror/legacy-modes/mode/go")).go],
  [/\.(c|h)$/u, async () => (await import("@codemirror/legacy-modes/mode/clike")).c],
  [
    /\.(cc|cpp|cxx|hh|hpp|hxx)$/u,
    async () => (await import("@codemirror/legacy-modes/mode/clike")).cpp,
  ],
  [/\.pyi?$/u, async () => (await import("@codemirror/legacy-modes/mode/python")).python],
  [
    /\.(m?js|cjs)$/u,
    async () => (await import("@codemirror/legacy-modes/mode/javascript")).javascript,
  ],
  [/\.tsx?$/u, async () => (await import("@codemirror/legacy-modes/mode/javascript")).typescript],
];

async function languageFor(path: string): Promise<LanguageSupport | StreamLanguage<unknown> | []> {
  const found = LANGUAGES.find(([pattern]) => pattern.test(path));
  return found ? StreamLanguage.define(await found[1]()) : [];
}

/** A read-only source view. F9 toggles a breakpoint on the cursor's line. */
export function createSourceEditor(
  parent: HTMLElement,
  options: { label: string; onToggle: (line: number) => void; onCursor: (line: number) => void },
): SourceEditor {
  const language = new Compartment();
  const toggleAtCursor = (view: EditorView) => {
    options.onToggle(view.state.doc.lineAt(view.state.selection.main.head).number);
    return true;
  };
  let revealing = false;
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc: "",
      extensions: [
        current,
        decorations,
        breakpointGutter(options.onToggle),
        lineNumbers(),
        language.of([]),
        syntaxHighlighting(style),
        theme,
        EditorState.readOnly.of(true),
        // Keyboard users reach the text, and so can scroll it and press F9.
        EditorView.contentAttributes.of({ "aria-label": options.label, tabindex: "0" }),
        keymap.of([{ key: "F9", run: toggleAtCursor }]),
        EditorView.updateListener.of((update) => {
          if (!revealing && update.selectionSet && update.view.hasFocus) {
            options.onCursor(update.state.doc.lineAt(update.state.selection.main.head).number);
          }
        }),
      ],
    }),
  });
  let textPath = "";
  // Whether the view still sits where the last file left it.
  let unplaced = true;
  /** Whether a position is on screen, with a couple of lines around it. */
  const inView = (at: number) => {
    const line = view.lineBlockAt(at);
    const { scrollTop, clientHeight } = view.scrollDOM;
    const around = 2 * view.defaultLineHeight;
    return line.top - around >= scrollTop && line.bottom + around <= scrollTop + clientHeight;
  };
  return {
    setText(text, path) {
      textPath = path;
      unplaced = true;
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } });
      const highlight = async () => {
        const support = await languageFor(path);
        if (textPath === path) {
          view.dispatch({ effects: language.reconfigure(support) });
        }
      };
      // Without its highlighting the file still reads fine as plain text.
      highlight().catch(() => {});
    },
    setState(state) {
      view.dispatch({ effects: setState.of(state) });
    },
    reveal(line) {
      const at = lineStart(view.state, line);
      // Text that stays put is easier to follow, so stepping only scrolls to leave the screen.
      if (at !== null) {
        // F9 and keyboard navigation use the actual cursor, even after a deep link.
        revealing = true;
        try {
          view.dispatch({
            selection: { anchor: at },
            effects:
              unplaced || !inView(at) ? [EditorView.scrollIntoView(at, { y: "center" })] : [],
          });
        } finally {
          revealing = false;
        }
      }
      unplaced = false;
    },
    destroy() {
      view.destroy();
    },
  };
}
