import { createEffect, createMemo, createSignal, For, Show, untrack } from "solid-js";

import { isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { useQuery } from "../../useQuery";
import { cardsFor, type Offer, offersOf } from "../../visualize/cards";
import { mergeControls, VisualControls } from "../../visualize/Controls";
import { readRenderer, type RendererInfo } from "../../visualize/decode";
import { type Pin, pinKey, pins } from "../../visualize/pins";
import type { Control } from "../../visualize/protocol";
import type { VisualModule } from "../../visualize/sandbox";
import { createSharedVisualState } from "../../visualize/shared";
import type { DebugSession } from "../session";
import { type At, History } from "./drawController";
import { type CardContext, DrawingCard } from "./DrawingCard";

import panes from "../panes.module.css";
import styles from "./Drawings.module.css";

export { InputTable, MOST_INPUT_ROWS } from "./DrawingCard";

const PINS = { draw: pins() };

/**
 * Drawings of the values at the stop: every value whose views offer a renderer gets a card, and
 * pinned expressions (kept in the URL as `draw`) stay on screen from stop to stop.
 */
export function DrawingsPane(props: { session: DebugSession }) {
  const s = untrack(() => props.session);
  const [query, setQuery] = useQuery(PINS);
  const [offers, setOffers] = createSignal<readonly Offer[]>([]);
  const [views, setViews] = createSignal(0);
  const [renderers, setRenderers] = createSignal<readonly RendererInfo[]>([]);
  const history = new History();
  const modules = new Map<string, Promise<Uint8Array>>();
  const shared = createSharedVisualState();
  const [cardControls, setCardControls] = createSignal<ReadonlyMap<string, readonly Control[]>>(
    new Map(),
  );

  // Views edited on disk draw again; a new session forgets what the last one drew.
  createEffect(s.connection.transport, (transport) => {
    if (!transport) {
      return;
    }
    return transport.onEvent((event) => {
      if (event === "microscope/viewsChanged") {
        setViews((now) => now + 1);
      } else if (event === "microscope/sessionEnded") {
        history.clear();
        shared.reset();
        setCardControls(new Map());
        setOffers([]);
      }
    });
  });

  // A new stop bumps the epoch before its frames load, and asking about the last stop's frame
  // then fails. That failure would clear every card, so wait for a frame first seen at the
  // latest stop.
  const seenAt = new WeakMap<object, number>();
  const at = createMemo((): At | null => {
    const frame = s.frame();
    const stop = s.stops()[0]?.seq ?? 0;
    if (frame && !seenAt.has(frame)) {
      seenAt.set(frame, stop);
    }
    return s.status() === "stopped" && frame && seenAt.get(frame) === stop
      ? { frameId: frame.id, epoch: s.epoch(), views: views() }
      : null;
  });

  // The values with drawings in the selected frame. While the program runs the last ones stay,
  // so cards keep their place and their drawing until the next stop.
  createEffect(
    () => [at(), s.status()] as const,
    ([now, status]) => {
      if (status === "idle" || status === "ended" || status === "loaded") {
        setOffers([]);
        return;
      }
      if (now === null) {
        return;
      }
      let gone = false;
      const load = async () => {
        const reply = await s.request("scopes", { frameId: now.frameId });
        const scopes =
          isRecord(reply.body) && Array.isArray(reply.body.scopes) ? reply.body.scopes : [];
        const references = scopes.flatMap((scope) =>
          isRecord(scope) &&
          scope.expensive !== true &&
          typeof scope.variablesReference === "number" &&
          scope.variablesReference !== 0
            ? [scope.variablesReference]
            : [],
        );
        const replies = await Promise.all(
          references.map((variablesReference) => s.request("variables", { variablesReference })),
        );
        const found = replies.flatMap((variables) => offersOf(variables.body));
        if (!gone) {
          setOffers(found);
        }
      };
      load().catch(() => {
        if (!gone) {
          setOffers([]);
        }
      });
      return () => {
        gone = true;
      };
    },
  );

  // Every renderer the session knows, for drawing any expression with one.
  createEffect(
    () => [s.status(), views()] as const,
    ([status]) => {
      if (status === "idle" || status === "ended") {
        setRenderers([]);
        return;
      }
      let gone = false;
      s.request("microscope/renderers")
        .then((reply) => {
          const list =
            isRecord(reply.body) && Array.isArray(reply.body.renderers) ? reply.body.renderers : [];
          return gone || setRenderers(list.map((each) => readRenderer(each)));
        })
        .catch(() => gone || setRenderers([]));
      return () => {
        gone = true;
      };
    },
  );

  const cards = createMemo(() => cardsFor(offers(), query().draw));
  const mergedControls = createMemo(() => {
    const ordered: (readonly Control[])[] = [];
    const byCard = cardControls();
    for (const card of cards()) {
      const list = byCard.get(card.key);
      if (list && list.length > 0) ordered.push(list);
    }
    return mergeControls(ordered);
  });

  // A card pinned here scrolls into view when it mounts, or it may sit unseen below the fold.
  let reveal: string | null = null;

  const pin = (next: Pin) => {
    reveal = pinKey(next);
    const now = query().draw;
    if (!now.some((each) => pinKey(each) === pinKey(next))) {
      setQuery({ draw: [...now, next] });
    }
  };
  const unpin = (gone: Pin) =>
    setQuery({ draw: query().draw.filter((each) => pinKey(each) !== pinKey(gone)) });
  const repin = (old: Pin, renderer: string) =>
    setQuery(
      {
        draw: query().draw.map((each) =>
          pinKey(each) === pinKey(old) ? { path: old.path, renderer } : each,
        ),
      },
      { replace: true },
    );

  const source = async (renderer: RendererInfo): Promise<VisualModule> => {
    let found = modules.get(renderer.digest);
    if (!found) {
      found = (async () => {
        const reply = await s.request("microscope/renderer", { digest: renderer.digest });
        if (reply.bytes && reply.bytes.byteLength > 0) {
          return reply.bytes;
        }
        if (isRecord(reply.body) && typeof reply.body.wasm === "string") {
          const binary = atob(reply.body.wasm);
          const bytes = new Uint8Array(binary.length);
          for (let i = 0; i < binary.length; i++) {
            bytes[i] = binary.codePointAt(i) ?? 0;
          }
          return bytes;
        }
        throw new Error(`the server sent no WebAssembly module for ${renderer.name}`);
      })();
      // A failed load is tried again on the next draw.
      found.catch(() => modules.delete(renderer.digest));
      modules.set(renderer.digest, found);
    }
    const wasm = await found;
    return { name: renderer.name, digest: renderer.digest, wasm };
  };

  const reportControls = (key: string, controls: readonly Control[]) => {
    setCardControls((prev) => {
      const next = new Map(prev);
      if (controls.length === 0) next.delete(key);
      else next.set(key, controls);
      return next;
    });
  };

  const context: CardContext = {
    revealed: (key) => {
      const now = reveal === key;
      if (now) {
        reveal = null;
      }
      return now;
    },
    session: s,
    at,
    history,
    source,
    pin,
    unpin,
    repin,
    shared,
    reportControls,
  };

  return (
    <div class={panes.pane}>
      <DrawForm renderers={renderers()} onDraw={pin} />
      <VisualControls controls={mergedControls()} onChange={shared.setControl} />
      <div class={[panes.scroll, styles.cards]}>
        <Show
          when={cards().length > 0}
          fallback={
            <p class={panes.empty}>
              {s.shownStatus() === "stopped"
                ? "No value here has a drawing. Draw an expression above, or give its type a visualize in a .views file."
                : "Drawings show when the program stops."}
            </p>
          }
        >
          <For each={cards()} keyed={(card) => card.key}>
            {(card) => <DrawingCard card={card()} context={context} />}
          </For>
        </Show>
      </div>
    </div>
  );
}

/** Draw any expression with any renderer, as a pin. */
function DrawForm(props: { renderers: readonly RendererInfo[]; onDraw: (pin: Pin) => void }) {
  const [expression, setExpression] = createSignal("");
  const [renderer, setRenderer] = createSignal("");
  const chosen = () => renderer() || props.renderers[0]?.name || "";
  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const path = expression().trim();
    if (path !== "" && chosen() !== "") {
      props.onDraw({ path, renderer: chosen() });
      setExpression("");
    }
  };
  return (
    <form class={panes.toolbar} onSubmit={submit}>
      <input
        class={[panes.input, panes.grow, panes.mono]}
        aria-label="Expression to draw"
        placeholder="Expression to draw"
        value={expression()}
        onInput={(event) => setExpression(event.currentTarget.value)}
      />
      <select
        class={panes.input}
        aria-label="Renderer"
        value={chosen()}
        onChange={(event) => setRenderer(event.currentTarget.value)}
      >
        <For each={props.renderers}>{(each) => <option value={each.name}>{each.name}</option>}</For>
      </select>
      <Button type="submit" disabled={expression().trim() === "" || chosen() === ""}>
        Draw
      </Button>
    </form>
  );
}
