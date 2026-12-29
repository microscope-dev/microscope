// CodeMirror draws gutter markers and inline widgets from classes, so this file defines several.
// oxlint-disable max-classes-per-file
import {
  codeFolding,
  foldCode,
  unfoldCode,
  foldService,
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
  hints?: ReadonlySet<number>;
  /** `name = value` hints shown after a line. */
  values: ReadonlyMap<number, string>;
}

export interface Position {
  line: number;
  column: number;
  word: string;
}
export interface Snapshot {
  anchor: number;
  head: number;
  top: number;
  left: number;
}
export interface SourceEditor {
  snapshot(): Snapshot;
  restore(saved: Snapshot): void;
  position(): Position;
  focus(): void;
  find(query: string, back: boolean): boolean;
  setText(text: string, path: string): void;
  setState(state: SourceState): void;
  reveal(line: number, column?: number): void;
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

class HintDot extends GutterMarker {
  override toDOM(): Node {
    const el = document.createElement("span");
    el.className = "ms-bp-hint";
    el.title = "Executable line. Click to toggle breakpoint";
    return el;
  }
}
const executable = new HintDot();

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
    lineMarker: (view, block) => {
      const state = view.state.field(current);
      const line = view.state.doc.lineAt(block.from).number;
      return !state.marks.has(line) && state.hints?.has(line) ? executable : null;
    },
    lineMarkerChange: (update) => update.startState.field(current) !== update.state.field(current),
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
  ".cm-gutters": {
    background: "var(--bg-surface)",
    color: "var(--ink-subtle)",
    borderRight: "1px solid var(--border-subtle)",
    paddingRight: "4px",
  },
  ".cm-line": { paddingLeft: "10px" },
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
  ".ms-bp-gutter": { width: "20px", paddingLeft: "5px", cursor: "pointer" },
  ".ms-bp": {
    display: "inline-block",
    width: "9px",
    height: "9px",
    borderRadius: "50%",
    marginTop: "5px",
  },
  ".ms-bp-hint": {
    display: "inline-block",
    width: "9px",
    height: "9px",
    borderRadius: "50%",
    marginTop: "5px",
  },
  ".ms-bp-hint:hover": { background: "var(--status-err)", opacity: "0.65" },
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

const position = (view: EditorView, head: number): Position => {
  const line = view.state.doc.lineAt(head);
  const word = view.state.wordAt(head);
  return {
    line: line.number,
    column: head - line.from,
    word: word ? view.state.sliceDoc(word.from, word.to) : "",
  };
};
/** A read-only source view. F9 toggles a breakpoint on the cursor's line. */
export function createSourceEditor(
  parent: HTMLElement,
  options: {
    label: string;
    onToggle: (line: number) => void;
    onCursor: (line: number) => void;
    onSymbol?: (at: Position, event: MouseEvent, menu: boolean) => void;
  },
): SourceEditor {
  const language = new Compartment();
  const toggleAtCursor = (view: EditorView) => {
    options.onToggle(view.state.doc.lineAt(view.state.selection.main.head).number);
    return true;
  };
  let revealing = false;
  const symbol = (event: MouseEvent, editor: EditorView, menu: boolean) => {
    const pos = editor.posAtCoords({ x: event.clientX, y: event.clientY });
    if (pos === null || !options.onSymbol) return false;
    const at = position(editor, pos);
    if (!at.word) return false;
    event.preventDefault();
    options.onSymbol(at, event, menu);
    return true;
  };
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc: "",
      extensions: [
        current,
        decorations,
        breakpointGutter(options.onToggle),
        EditorView.domEventHandlers({
          mousedown: (event, editor) =>
            event.button === 0 && (event.ctrlKey || event.metaKey) && symbol(event, editor, false),
          contextmenu: (event, editor) => symbol(event, editor, true),
        }),
        codeFolding(),
        foldService.of((state, start, end) => {
          const first = state.doc.lineAt(start);
          if (!first.text.trim()) return null;
          const indentation = first.text.search(/\S/u);
          let to = end;
          for (let n = first.number + 1; n <= state.doc.lines; n += 1) {
            const line = state.doc.line(n);
            if (!line.text.trim()) continue;
            if (line.text.search(/\S/u) <= indentation) break;
            to = line.to;
          }
          return to > end ? { from: end, to } : null;
        }),
        lineNumbers(),
        language.of([]),
        syntaxHighlighting(style),
        theme,
        EditorState.readOnly.of(true),
        // Keyboard users reach the text, and so can scroll it and press F9.
        EditorView.contentAttributes.of({ "aria-label": options.label, tabindex: "0" }),
        keymap.of([
          { key: "F9", run: toggleAtCursor },
          { key: "Mod-Shift-[", run: foldCode },
          { key: "Mod-Shift-]", run: unfoldCode },
        ]),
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
  // A horizontal divider can cut off the caller when opening the callee below.
  // Only keep the cursor in sight if it was visible before the resize.
  let previousHeight = 0;
  const resize = new ResizeObserver(() => {
    const height = view.scrollDOM.clientHeight;
    const at = view.state.selection.main.head;
    const y = view.lineBlockAt(at).top - view.scrollDOM.scrollTop;
    if (
      height &&
      previousHeight > height &&
      y >= height - view.defaultLineHeight &&
      y < previousHeight
    )
      view.dispatch({ effects: EditorView.scrollIntoView(at, { y: "center" }) });
    if (height) previousHeight = height;
  });
  resize.observe(view.scrollDOM);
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
    focus() {
      view.focus();
    },
    position() {
      return position(view, view.state.selection.main.head);
    },
    snapshot() {
      const { anchor, head } = view.state.selection.main;
      return { anchor, head, top: view.scrollDOM.scrollTop, left: view.scrollDOM.scrollLeft };
    },
    restore(saved) {
      const clamp = (n: number) => Math.min(Math.max(0, n), view.state.doc.length);
      revealing = true;
      try {
        view.dispatch({ selection: { anchor: clamp(saved.anchor), head: clamp(saved.head) } });
      } finally {
        revealing = false;
      }
      view.scrollDOM.scrollTo(saved.left, saved.top);
      unplaced = false;
    },
    find(query, back) {
      if (!query) return false;
      const text = view.state.doc.toString();
      const selection = view.state.selection.main;
      const index = back
        ? selection.from === 0
          ? -1
          : text.lastIndexOf(query, selection.from - 1)
        : text.indexOf(query, selection.to);
      const at = index < 0 ? (back ? text.lastIndexOf(query) : text.indexOf(query)) : index;
      if (at < 0) return false;
      view.dispatch({ selection: { anchor: at, head: at + query.length }, scrollIntoView: true });
      options.onCursor(view.state.doc.lineAt(at).number);
      return true;
    },
    reveal(line, column = 0) {
      const from = lineStart(view.state, line);
      const at =
        from === null ? null : Math.min(from + Math.max(0, column), view.state.doc.line(line).to);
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
      resize.disconnect();
      view.destroy();
    },
  };
}
