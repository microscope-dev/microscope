import axe from "axe-core";
import { expect, test } from "vitest";

import type { Detail } from "../src/machines/api";
import { RecordingSection } from "../src/machines/Detail";
import { EnrollCommand } from "../src/machines/NewKey";
import { render } from "./render";

test("the enroll command is read as its text, not renamed", async () => {
  const container = render(() => (
    <EnrollCommand
      minted={{ id: 1, name: "prod", org: null, enrollUrl: "https://mse_abc@example.test" }}
    />
  ));
  // A code element may not be named, so axe only flags a label on it for review.
  const results = await axe.run(container, {
    runOnly: { type: "rule", values: ["aria-prohibited-attr"] },
  });
  expect([...results.violations, ...results.incomplete].map((each) => each.id)).toEqual([]);
  expect(container.querySelector("code")?.textContent).toBe(
    "MICROSCOPE_ENROLL='https://mse_abc@example.test' microscope agent run",
  );
});

test("RecordingSection shows sample rate, agent CPU, and recorded programs", async () => {
  const detail: Detail = {
    id: 7,
    org_id: 2,
    hostname: "api-1",
    state: "live",
    fingerprint: "SHA256:abc",
    tags: { environment: "prod" },
    agent_version: "0.9.0",
    primary_ip: "10.0.0.1",
    egress_ip: null,
    created_at: 1000,
    last_seen_at: 2000,
    revoked_at: null,
    key: null,
    inventory: {},
    events: [],
    warnings: [],
    recorded_programs: [
      {
        program: "node",
        project_id: 11,
        project_name: "services",
        is_unassigned: false,
        service_name: "orders-api",
        processes_now: 3,
        matched_by: "env",
        last_seen_at: 1999,
      },
      {
        program: "redis-server",
        project_id: 1,
        project_name: "Unassigned",
        is_unassigned: true,
        service_name: null,
        processes_now: 1,
        matched_by: "default",
        last_seen_at: 1998,
      },
    ],
    sample_rate_hz: 24.8,
    samples_15m: 993,
    agent_cpu_percent: 5.5,
    cpu_limit_percent: 10,
    unknown_projects: ["typo-proj"],
  };

  const container = render(() => <RecordingSection detail={detail} />);
  const text = container.textContent ?? "";
  expect(text).toContain("25 /s (993 in 15m)");
  expect(text).toContain("5.5% of 1 core (limit 10%)");
  expect(text).toContain("node");
  expect(text).toContain("orders-api");
  expect(text).toContain("3 processes");
  expect(text).toContain("redis-server");
  expect(text).toContain("Unassigned");
  const projectLink = container.querySelector('a[href="/app/projects/11"]');
  expect(projectLink?.textContent).toBe("services");

  const results = await axe.run(container);
  expect(results.violations).toEqual([]);
});
