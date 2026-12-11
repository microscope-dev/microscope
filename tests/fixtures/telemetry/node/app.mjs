// Node.js telemetry fixture: emits OTLP/HTTP JSON (logs, spans, metrics with counter reset),
// serves Prometheus /metrics, sends StatsD UDP packets, and logs JSON to stdout.

import dgram from "node:dgram";
import http from "node:http";

const OTLP_BASE = (process.env.OTEL_EXPORTER_OTLP_ENDPOINT || "http://127.0.0.1:4318").replace(/\/+$/, "");
const SERVICE = process.env.OTEL_SERVICE_NAME || "fixture-node";
const STATSD_HOST = process.env.STATSD_HOST || "127.0.0.1";
const STATSD_PORT = Number(process.env.STATSD_PORT || "8125");
const PROM_PORT = Number(process.env.FIXTURE_PROM_PORT || "0");
const HOLD_MS = Number(process.env.FIXTURE_HOLD_MS || "250");

const TRACE_ID = "22222222222222222222222222222222";
const ROOT_SPAN = "2222222222222201";
const CHILD_SPAN = "2222222222222202";

async function postOtlp(path, payload) {
  const res = await fetch(`${OTLP_BASE}${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) throw new Error(`OTLP ${path} failed: ${res.status}`);
}

const srv = http.createServer((req, res) => {
  if (req.url === "/metrics") {
    const body =
      "# TYPE fixture_prom_requests_total counter\n" +
      'fixture_prom_requests_total{lang="node",code="200"} 42\n' +
      "# TYPE fixture_prom_temp gauge\n" +
      'fixture_prom_temp{lang="node"} 21.5\n';
    res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4" });
    res.end(body);
  } else {
    res.writeHead(404);
    res.end();
  }
});

await new Promise((resolve) => srv.listen(PROM_PORT, "127.0.0.1", resolve));
const actualPort = srv.address().port;

const nowNs = BigInt(Date.now()) * 1_000_000n;
const resource = {
  attributes: [
    { key: "service.name", value: { stringValue: SERVICE } },
    { key: "deployment.environment.name", value: { stringValue: "test" } },
    { key: "fixture.lang", value: { stringValue: "node" } },
  ],
};

await postOtlp("/v1/traces", {
  resourceSpans: [{
    resource,
    scopeSpans: [{
      scope: { name: "fixture.node" },
      spans: [
        {
          traceId: TRACE_ID,
          spanId: ROOT_SPAN,
          name: "POST /orders",
          kind: "SPAN_KIND_SERVER",
          startTimeUnixNano: (nowNs - 600_000_000n).toString(),
          endTimeUnixNano: nowNs.toString(),
          status: { code: "STATUS_CODE_OK" },
          attributes: [{ key: "http.status_code", value: { intValue: "200" } }],
        },
        {
          traceId: TRACE_ID,
          spanId: CHILD_SPAN,
          parentSpanId: ROOT_SPAN,
          name: "SELECT orders",
          kind: "SPAN_KIND_CLIENT",
          startTimeUnixNano: (nowNs - 550_000_000n).toString(),
          endTimeUnixNano: (nowNs - 20_000_000n).toString(),
          status: { code: "STATUS_CODE_ERROR", message: "timeout" },
          attributes: [
            { key: "server.address", value: { stringValue: "pg-primary" } },
            { key: "db.statement", value: { stringValue: "SELECT * FROM users WHERE email = 'bob@example.com'" } },
          ],
        },
      ],
    }],
  }],
});

await postOtlp("/v1/logs", {
  resourceLogs: [{
    resource,
    scopeLogs: [{
      scope: { name: "fixture.node" },
      logRecords: [{
        timeUnixNano: nowNs.toString(),
        observedTimeUnixNano: nowNs.toString(),
        severityNumber: 17,
        severityText: "ERROR",
        traceId: TRACE_ID,
        spanId: CHILD_SPAN,
        body: { stringValue: "connection refused while charging order" },
        attributes: [{ key: "user.id", value: { stringValue: "8812" } }],
      }],
    }],
  }],
});

const start1 = nowNs - 10_000_000_000n;
const start2 = nowNs - 1_000_000_000n;
for (const [ts, startTs, val] of [
  [nowNs - 3_000_000_000n, start1, 10.0],
  [nowNs - 2_000_000_000n, start1, 25.0],
  [nowNs - 500_000_000n, start2, 7.0],
]) {
  await postOtlp("/v1/metrics", {
    resourceMetrics: [{
      resource,
      scopeMetrics: [{
        metrics: [
          {
            name: "fixture_requests_total",
            unit: "1",
            sum: {
              aggregationTemporality: "AGGREGATION_TEMPORALITY_CUMULATIVE",
              isMonotonic: true,
              dataPoints: [{
                startTimeUnixNano: startTs.toString(),
                timeUnixNano: ts.toString(),
                asDouble: val,
                attributes: [{ key: "code", value: { stringValue: "200" } }],
              }],
            },
          },
          {
            name: "fixture_queue_depth",
            unit: "1",
            gauge: { dataPoints: [{ timeUnixNano: ts.toString(), asDouble: 12.0 }] },
          },
          {
            name: "fixture_latency_seconds",
            unit: "s",
            histogram: {
              aggregationTemporality: "AGGREGATION_TEMPORALITY_DELTA",
              dataPoints: [{
                timeUnixNano: ts.toString(),
                count: "4",
                sum: 1.2,
                explicitBounds: [0.1, 0.5, 1.0],
                bucketCounts: ["1", "2", "1", "0"],
              }],
            },
          },
        ],
      }],
    }],
  });
}

const udp = dgram.createSocket("udp4");
await new Promise((resolve, reject) =>
  udp.send(
    `fixture.statsd.hits:5|c|#service:${SERVICE},lang:node\nfixture.statsd.mem:64|g|#service:${SERVICE}\n`,
    STATSD_PORT,
    STATSD_HOST,
    (err) => (err ? reject(err) : resolve()),
  ),
);
udp.close();

console.log(JSON.stringify({
  level: "info",
  msg: "node fixture ready",
  prom_port: actualPort,
  trace_id: TRACE_ID,
}));

if (process.env.FIXTURE_WAIT_STDIN !== "0") {
  await new Promise((resolve) => {
    process.stdin.resume();
    process.stdin.once("end", resolve);
    process.stdin.once("close", resolve);
  });
}
srv.close();
