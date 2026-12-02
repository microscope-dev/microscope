import { isRecord } from "../api";
import { assert } from "./assert";
import { type Pin, pinKey } from "./pins";

/** A value at the stop that views offer drawings of. */
export interface Offer {
  path: string;
  drawings: readonly string[];
}

/**
 * One drawing card. A value its views draw shows the renderers they offer; a pin draws any
 * expression with the renderer it names, and stays when the value leaves scope.
 */
export interface Card {
  key: string;
  path: string;
  /** The renderers the value's views offer, or null for a pin they do not offer. */
  offered: readonly string[] | null;
  /** The pin that keeps this card, if one does. */
  pin: Pin | null;
}

/** Values with drawings, from a DAP `variables` body. */
export function offersOf(body: unknown): Offer[] {
  const list = isRecord(body) && Array.isArray(body.variables) ? body.variables : [];
  const offers: Offer[] = [];
  for (const each of list) {
    if (!isRecord(each) || !Array.isArray(each.microscopeDrawings)) {
      continue;
    }
    const drawings = each.microscopeDrawings.filter(
      (name): name is string => typeof name === "string" && name !== "",
    );
    const path =
      typeof each.evaluateName === "string" && each.evaluateName !== ""
        ? each.evaluateName
        : typeof each.name === "string"
          ? each.name
          : "";
    if (drawings.length > 0 && path !== "") {
      offers.push({ path, drawings });
    }
  }
  return offers;
}

/**
 * The cards to show: one per value with drawings, in scope order, then pins the values do not
 * cover. A pin of a value's own renderer marks that value's card instead of adding one.
 */
export function cardsFor(offers: readonly Offer[], pins: readonly Pin[]): Card[] {
  const cards: Card[] = [];
  const seen = new Set<string>();
  for (const offer of offers) {
    if (seen.has(offer.path)) {
      continue;
    }
    seen.add(offer.path);
    const pin =
      pins.find((each) => each.path === offer.path && offer.drawings.includes(each.renderer)) ??
      null;
    cards.push({ key: offer.path, path: offer.path, offered: offer.drawings, pin });
  }
  const marked = new Set(cards.flatMap((card) => (card.pin ? [pinKey(card.pin)] : [])));
  for (const pin of pins) {
    const key = pinKey(pin);
    if (!marked.has(key) && !seen.has(key)) {
      seen.add(key);
      cards.push({ key, path: pin.path, offered: null, pin });
    }
  }
  assert(new Set(cards.map((card) => card.key)).size === cards.length, "card keys are unique");
  return cards;
}

const PLAIN = /^[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*|\[\d+\])*$/u;

/** The expression for a part a renderer selected, such as `life.cells[20][31]`. */
export function partPath(path: string, select: string): string {
  const whole = PLAIN.test(path) ? path : `(${path})`;
  return select.startsWith("[") ? `${whole}${select}` : `${whole}.${select}`;
}
