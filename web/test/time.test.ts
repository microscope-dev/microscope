import * as fc from "fast-check";
import { afterAll, describe, expect, test, vi } from "vitest";

import { rangeOf, type Scope, windowFor } from "../src/dashboards/sql";
import { choices, type Parsed, parseSpan, parseTime } from "../src/time/parse";
import {
  bounds,
  cadence,
  lengthText,
  LONGEST,
  midnight,
  PRESETS,
  rangeAround,
  rangeText,
  step,
  widen,
} from "../src/time/range";
import { clock, exact, LOCAL, setUtc, stamp, UTC, zoneName } from "../src/time/zone";
import type { TimeRange } from "../src/url";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;

// New York changes its clocks, so these also cover daylight saving. Set before any import, since
// formatters keep the zone they were made in.
const machine = vi.hoisted(() => {
  const before = process.env.TZ;
  process.env.TZ = "America/New_York";
  return before;
});
afterAll(() => {
  if (machine === undefined) {
    delete process.env.TZ;
  } else {
    process.env.TZ = machine;
  }
});

/** A Monday afternoon. */
const NOW = Date.parse("2026-12-21T14:32:10-05:00");
const local = (text: string) => Date.parse(`${text}-05:00`);
const range = (from: string, to: string): TimeRange => ({
  kind: "absolute",
  startMs: local(from),
  endMs: local(to),
});
const relative = (seconds: number): TimeRange => ({ kind: "relative", seconds });
const parse = (text: string) => parseTime(text, NOW, LOCAL);
const label = (each: TimeRange, now = NOW) => rangeText(each, now, LOCAL);

describe("typed times", () => {
  test.each<[string, Parsed]>([
    ["90m", relative(5400)],
    ["2h", relative(7200)],
    ["1.5h", relative(5400)],
    ["45 min", relative(2700)],
    ["last hour", relative(3600)],
    ["Last 30 days", relative(2_592_000)],
    ["past 2 weeks", relative(1_209_600)],
    ["2h ago to now", relative(7200)],
    ["today", { kind: "today" }],
    ["dec 21", { kind: "today" }],
    ["yesterday", range("2026-12-20T00:00", "2026-12-21T00:00")],
    ["this week", range("2026-12-21T00:00", "2026-12-21T14:32:10")],
    ["last week", range("2026-12-14T00:00", "2026-12-21T00:00")],
    ["monday", range("2026-12-14T00:00", "2026-12-15T00:00")],
    ["last fri", range("2026-12-18T00:00", "2026-12-19T00:00")],
    ["mon 9am - 11am", range("2026-12-14T09:00", "2026-12-14T11:00")],
    ["yesterday 2-3pm", range("2026-12-20T14:00", "2026-12-20T15:00")],
    ["yesterday at 14:00", range("2026-12-20T13:45", "2026-12-20T14:15")],
    ["1pm-2pm", range("2026-12-21T13:00", "2026-12-21T14:00")],
    // Later today has not happened, so it means yesterday.
    ["2pm-3pm", range("2026-12-21T14:00", "2026-12-21T14:32:10")],
    ["3pm-4pm", range("2026-12-20T15:00", "2026-12-20T16:00")],
    ["11-1pm", range("2026-12-21T11:00", "2026-12-21T13:00")],
    ["11pm-1am", range("2026-12-20T23:00", "2026-12-21T01:00")],
    ["9:30-10:15", range("2026-12-21T09:30", "2026-12-21T10:15")],
    ["9:30 – 10:15", range("2026-12-21T09:30", "2026-12-21T10:15")],
    ["noon to 1pm", range("2026-12-21T12:00", "2026-12-21T13:00")],
    ["14:05", range("2026-12-21T13:50", "2026-12-21T14:20")],
    ["16:00", range("2026-12-20T15:45", "2026-12-20T16:15")],
    ["2h ago", range("2026-12-21T12:17:10", "2026-12-21T12:47:10")],
    ["3h ago to 1h ago", range("2026-12-21T11:32:10", "2026-12-21T13:32:10")],
    ["dec 18", range("2026-12-18T00:00", "2026-12-19T00:00")],
    ["December 18th", range("2026-12-18T00:00", "2026-12-19T00:00")],
    ["12/18", range("2026-12-18T00:00", "2026-12-19T00:00")],
    ["2026-12-18", range("2026-12-18T00:00", "2026-12-19T00:00")],
    ["18 dec 14:00", range("2026-12-18T13:45", "2026-12-18T14:15")],
    ["dec 14 to dec 16", range("2026-12-14T00:00", "2026-12-17T00:00")],
    ["dec 18 14:00 to dec 19 9am", range("2026-12-18T14:00", "2026-12-19T09:00")],
    ["dec 30 2pm", range("2025-12-30T13:45", "2025-12-30T14:15")],
    ["dec 30 2025", range("2025-12-30T00:00", "2025-12-31T00:00")],
    ["2026-12-18T14:05:00Z", range("2026-12-18T08:50", "2026-12-18T09:20")],
    ["2026-12-18 14:05:00.123", range("2026-12-18T13:50:00.123", "2026-12-18T14:20:00.123")],
    ["2026-12-18T14:05:00+01:00", range("2026-12-18T07:50", "2026-12-18T08:20")],
    ["2026-12-18T14:00Z to 2026-12-18T15:00Z", range("2026-12-18T09:00", "2026-12-18T10:00")],
    ["tomorrow", "unknown"],
    ["garbage", "unknown"],
    ["25:00", "unknown"],
    ["13pm", "unknown"],
    ["feb 30", "unknown"],
    ["0m", "unknown"],
    ["400d", "unknown"],
    ["dec 19 to dec 18", "unknown"],
    ["45", "unknown"],
    ["", "unknown"],
    ["2027-01-01", "future"],
    ["2026-12-21 18:00", "future"],
  ])("%s", (text, expected) => {
    expect(parse(text)).toEqual(expected);
  });

  test("a timestamp from a log is read at any precision", () => {
    const at = local("2026-12-21T09:00");
    const around = { kind: "absolute", startMs: at - 15 * MINUTE, endMs: at + 15 * MINUTE };
    for (const text of [String(at / 1000), String(at), `${at}000`, `${at}000000`]) {
      expect(parse(text)).toEqual(around);
    }
    expect(parse(`${at / 1000} - ${at / 1000 + 60}`)).toEqual({
      kind: "absolute",
      startMs: at,
      endMs: at + MINUTE,
    });
  });

  test("dates and times are read in the chosen zone", () => {
    expect(parseTime("yesterday", NOW, UTC)).toEqual({
      kind: "absolute",
      startMs: Date.parse("2026-12-20T00:00Z"),
      endMs: Date.parse("2026-12-21T00:00Z"),
    });
  });

  test("From and To take their own dates, and To alone takes From's", () => {
    const span = (from: string, to: string) => parseSpan(from, to, NOW, LOCAL);
    expect(span("Dec 18 9:00", "11")).toEqual(range("2026-12-18T09:00", "2026-12-18T11:00"));
    expect(span("Dec 18", "Dec 18")).toEqual(range("2026-12-18T00:00", "2026-12-19T00:00"));
    expect(span("Dec 18 9:00", "now")).toEqual(range("2026-12-18T09:00", "2026-12-21T14:32:10"));
    expect(span("45m ago", "now")).toEqual(relative(2700));
    expect(span("nope", "now")).toBe("unknown");
  });

  test("days that change the clocks are as long as they really were", () => {
    const later = Date.parse("2026-11-05T12:00-05:00");
    const day = (text: string) => {
      const found = parseTime(text, later, LOCAL);
      return typeof found === "string" ? 0 : bounds(found, later, LOCAL);
    };
    const hours = (text: string) => {
      const found = day(text);
      return found ? (found.to - found.from) / HOUR : 0;
    };
    expect(hours("nov 1")).toBe(25);
    expect(hours("mar 8")).toBe(23);
    expect(hours("nov 2")).toBe(24);
  });

  test("any text gives a range services can answer, or a reason", () => {
    const word = fc.constantFrom(
      ..."last today yesterday mon dec feb 30 2 14:05 2pm am - to ago now h m d 9999999999 12/18 2026-12-18 .. , 0".split(
        " ",
      ),
    );
    const text = fc.oneof(
      fc.string(),
      fc.array(word, { maxLength: 6 }).map((all) => all.join(" ")),
    );
    fc.assert(
      fc.property(text, fc.constantFrom(LOCAL, UTC), (typed, zone) => {
        const found = parseTime(typed, NOW, zone);
        if (typeof found === "string") {
          expect(["unknown", "future"]).toContain(found);
          return;
        }
        const { from, to } = bounds(found, NOW, zone);
        expect(from).toBeLessThan(to);
        expect(from).toBeGreaterThanOrEqual(0);
        expect(to).toBeLessThanOrEqual(NOW);
        expect(to - from).toBeLessThanOrEqual(LONGEST);
      }),
    );
  });
});

describe("choices", () => {
  const labels = (text: string) => choices(text, NOW, LOCAL).map((each) => each.label);

  test("nothing typed lists every quick pick", () => {
    expect(labels("")).toEqual([
      "Last 5 min",
      "Last 15 min",
      "Last 30 min",
      "Last hour",
      "Last 6 hours",
      "Last 24 hours",
      "Last 7 days",
      "Last 30 days",
      "Today",
      "Yesterday",
    ]);
  });

  test("a bare number offers each unit, and never more rows than the list has", () => {
    expect(labels("45")).toEqual(["Last 45 min", "Last 45 hours", "Last 45 days"]);
    expect(labels("400")).toEqual(["Last 400 min", "Last 400 hours"]);
    expect(labels("a")).toHaveLength(10);
  });

  test("a match is listed once, best first", () => {
    expect(labels("1h")).toEqual(["Last hour"]);
    expect(labels("yest")).toEqual(["Yesterday"]);
    expect(labels("mon 9-11am")).toEqual(["Mon Dec 14 09:00 – 11:00"]);
    expect(labels("nonsense")).toEqual([]);
  });
});

describe("labels", () => {
  test.each<[TimeRange, string]>([
    [relative(300), "Last 5 min"],
    [relative(3600), "Last hour"],
    [relative(7200), "Last 2 hours"],
    [relative(5400), "Last 90 min"],
    [relative(86_400), "Last 24 hours"],
    [relative(604_800), "Last 7 days"],
    [relative(45), "Last 45 sec"],
    [{ kind: "today" }, "Today"],
    [range("2026-12-20T00:00", "2026-12-21T00:00"), "Yesterday"],
    [range("2026-12-18T00:00", "2026-12-19T00:00"), "Fri Dec 18"],
    [range("2025-12-18T00:00", "2025-12-19T00:00"), "Thu Dec 18 2025"],
    [range("2026-12-14T00:00", "2026-12-21T00:00"), "Dec 14 – Dec 20"],
    [range("2026-12-21T09:30", "2026-12-21T10:15"), "Today 09:30 – 10:15"],
    [range("2026-12-20T14:00", "2026-12-20T15:00"), "Yesterday 14:00 – 15:00"],
    [range("2026-12-18T14:00", "2026-12-19T09:00"), "Dec 18 14:00 – Dec 19 09:00"],
    [range("2026-12-21T09:30:05", "2026-12-21T09:31:00"), "Today 09:30:05 – 09:31:00"],
    [range("2026-12-21T09:30:05.250", "2026-12-21T09:30:06"), "Today 09:30:05.250 – 09:30:06.000"],
  ])("%j", (each, expected) => {
    expect(label(each)).toBe(expected);
  });

  test("lengths keep their two largest units", () => {
    expect(lengthText(HOUR)).toBe("1h");
    expect(lengthText(150 * MINUTE)).toBe("2h 30m");
    expect(lengthText(25 * HOUR + 5000)).toBe("1d 1h");
    expect(lengthText(5)).toBe("5ms");
  });
});

describe("moving through time", () => {
  test("stepping moves by the range's length and returns to live at now", () => {
    const earlier = step(relative(3600), -1, NOW, LOCAL);
    expect(earlier).toEqual({
      kind: "absolute",
      startMs: NOW - 2 * HOUR,
      endMs: NOW - HOUR,
    });
    expect(earlier && step(earlier, 1, NOW, LOCAL)).toEqual(relative(3600));
    // Looking at the past for a while still leads back to live.
    expect(earlier && step(earlier, 1, NOW + 5 * MINUTE, LOCAL)).toEqual(relative(3600));
    expect(earlier && step(earlier, 1, NOW + 30 * MINUTE, LOCAL)).toEqual({
      kind: "absolute",
      startMs: NOW - HOUR,
      endMs: NOW,
    });
    expect(step(range("2026-12-21T09:00", "2026-12-21T10:00"), 1, NOW, LOCAL)).toEqual(
      range("2026-12-21T10:00", "2026-12-21T11:00"),
    );
    expect(step(relative(3600), 1, NOW, LOCAL)).toBeNull();
    expect(step({ kind: "today" }, 1, NOW, LOCAL)).toBeNull();
    expect(step({ kind: "absolute", startMs: 0, endMs: 1000 }, -1, NOW, LOCAL)).toBeNull();
  });

  test("zooming out doubles a fixed range and takes the next preset of a live one", () => {
    expect(widen(range("2026-12-21T09:00", "2026-12-21T10:00"), NOW, LOCAL)).toEqual(
      range("2026-12-21T08:30", "2026-12-21T10:30"),
    );
    // Never into the future.
    expect(widen(range("2026-12-21T13:32:10", "2026-12-21T14:32:10"), NOW, LOCAL)).toEqual(
      range("2026-12-21T13:02:10", "2026-12-21T14:32:10"),
    );
    expect(widen(relative(3600), NOW, LOCAL)).toEqual(relative(21_600));
    expect(widen(relative(2700), NOW, LOCAL)).toEqual(relative(3600));
    expect(widen({ kind: "today" }, NOW, LOCAL)).toEqual(relative(86_400));
    expect(widen(relative(2_592_000), NOW, LOCAL)).toBeNull();
    expect(widen({ kind: "absolute", startMs: 0, endMs: LONGEST }, NOW, LOCAL)).toBeNull();
  });

  test("any step or zoom stays ordered and out of the future", () => {
    fc.assert(
      fc.property(
        fc.integer({ min: 0, max: NOW - 1 }),
        fc.integer({ min: 1, max: LONGEST }),
        fc.array(fc.constantFrom("earlier", "later", "out"), { maxLength: 12 }),
        (startMs, length, moves) => {
          let current: TimeRange = {
            kind: "absolute",
            startMs,
            endMs: Math.min(NOW, startMs + length),
          };
          for (const move of moves) {
            current =
              (move === "out"
                ? widen(current, NOW, LOCAL)
                : step(current, move === "later" ? 1 : -1, NOW, LOCAL)) ?? current;
            const { from, to } = bounds(current, NOW, LOCAL);
            expect(from).toBeLessThan(to);
            expect(from).toBeGreaterThanOrEqual(0);
            expect(to).toBeLessThanOrEqual(NOW);
          }
        },
      ),
    );
  });

  test("longer ranges are read less often, and fixed ones once", () => {
    const every = (each: TimeRange) => cadence(each, NOW, LOCAL);
    expect(PRESETS.map((preset) => every(preset.range))).toEqual([
      5000, 5000, 5000, 10_000, 60_000, 240_000, 300_000, 300_000,
    ]);
    expect(every(range("2026-12-21T09:00", "2026-12-21T10:00"))).toBeNull();
  });

  test("an exact selection becomes the whole milliseconds around it", () => {
    expect(rangeAround({ from: 1_999_999n, to: 3_000_001n })).toEqual({
      kind: "absolute",
      startMs: 1,
      endMs: 4,
    });
    expect(rangeAround({ from: 2_000_000n, to: 2_000_000n })).toMatchObject({ endMs: 3 });
  });
});

describe("the zone times show in", () => {
  const ns = BigInt(Date.parse("2026-07-01T16:05:06.007Z")) * 1_000_000n + 89n;

  test("switches every format", () => {
    setUtc(true);
    expect(zoneName(ns)).toBe("UTC");
    expect(clock(ns, 12)).toBe("16:05:06.007");
    expect(stamp(ns)).toBe("2026-07-01 16:05:06.007");
    expect(exact(ns)).toBe("2026-07-01T16:05:06.007000089Z");
    setUtc(false);
    // Named as it was then, not as it is today.
    expect(zoneName(ns)).toBe("EDT");
    expect(zoneName(BigInt(NOW) * 1_000_000n)).toBe("EST");
    expect(clock(ns)).toBe("12:05:06");
    expect(stamp(ns)).toBe("2026-07-01 12:05:06.007");
    expect(exact(ns)).toBe("2026-07-01T12:05:06.007000089-04:00");
  });

  test("today starts at its midnight, and pausing holds the end", () => {
    setUtc(false);
    const scope: Scope = { org: 1, today: true, pausedMs: NOW };
    expect(rangeOf(scope)).toEqual({ kind: "today" });
    expect(windowFor(scope)).toEqual({
      fromNs: `${midnight(NOW, LOCAL)}000000`,
      toNs: `${NOW}000000`,
    });
    setUtc(true);
    expect(windowFor(scope).fromNs).toBe(`${midnight(NOW, UTC)}000000`);
    setUtc(false);
  });

  test("a scope's own nanoseconds are used exactly", () => {
    const scope = { org: 1, fromNs: "1000000001", toNs: "2000000002" };
    expect(windowFor(scope)).toBe(scope);
    expect(rangeOf(scope)).toEqual({ kind: "absolute", startMs: 1000, endMs: 2000 });
    expect(rangeOf({ org: 1 })).toEqual(relative(3600));
  });
});
