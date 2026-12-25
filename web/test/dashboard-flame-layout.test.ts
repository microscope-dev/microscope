import { describe, expect, test } from "vitest";

import {
  autoPanelHeight,
  defaultFlameHeight,
  defaultPanelHeight,
  type Panel,
} from "../src/dashboards/model";

const flamePanel: Panel = {
  id: "stacks",
  title: "Inclusive CPU",
  width: 7,
  profile: "cpu",
  view: "flame",
};

const functionsPanel: Panel = {
  id: "cost",
  title: "Self CPU",
  width: 5,
  profile: "cpu",
  view: "functions",
};

const sqlPanel: Panel = {
  id: "logs",
  title: "Recent logs",
  width: 6,
  sql: "SELECT ts, severity, body FROM logs",
  view: "logs",
};

describe("autoPanelHeight", () => {
  test("expands single-row profile dashboards to available page height", () => {
    expect(autoPanelHeight(flamePanel, true, 720)).toBe(720);
    expect(autoPanelHeight(functionsPanel, true, 720)).toBe(720);
    expect(autoPanelHeight(flamePanel, true, 300)).toBe(defaultFlameHeight);
    expect(autoPanelHeight(flamePanel, true, 1200)).toBe(960);
  });

  test("gives flame and differential panels at least defaultFlameHeight on multi-row boards", () => {
    expect(autoPanelHeight(flamePanel, false, 720)).toBe(defaultFlameHeight);
    expect(autoPanelHeight({ ...flamePanel, view: "differential" }, false, 720)).toBe(
      defaultFlameHeight,
    );
    expect(autoPanelHeight(sqlPanel, false, 720)).toBe(defaultPanelHeight);
  });

  test("always respects an explicit panelHeight", () => {
    const custom: Panel = { ...flamePanel, view: { mark: "flame", panelHeight: 312 } };
    expect(autoPanelHeight(custom, true, 720)).toBe(312);
    expect(autoPanelHeight(custom, false, 720)).toBe(312);
  });
});
