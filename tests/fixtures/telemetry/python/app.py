#!/usr/bin/env python3
"""Python telemetry fixture: emits OTLP/HTTP JSON (logs, spans, metrics with counter reset),
serves Prometheus /metrics, sends StatsD UDP packets, and logs JSON to stdout."""

import http.server
import json
import os
import socket
import sys
import threading
import time
import urllib.request

OTLP_BASE = os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318").rstrip("/")
SERVICE = os.environ.get("OTEL_SERVICE_NAME", "fixture-python")
STATSD_HOST = os.environ.get("STATSD_HOST", "127.0.0.1")
STATSD_PORT = int(os.environ.get("STATSD_PORT", "8125"))
PROM_PORT = int(os.environ.get("FIXTURE_PROM_PORT", "0"))
HOLD_MS = int(os.environ.get("FIXTURE_HOLD_MS", "250"))

TRACE_ID = "11111111111111111111111111111111"
ROOT_SPAN = "1111111111111101"
CHILD_SPAN = "1111111111111102"


def post_otlp(path: str, payload: dict) -> None:
    req = urllib.request.Request(
        f"{OTLP_BASE}{path}",
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        resp.read()


class MetricsHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/metrics":
            body = (
                "# TYPE fixture_prom_requests_total counter\n"
                f'fixture_prom_requests_total{{lang="python",code="200"}} 42\n'
                "# TYPE fixture_prom_temp gauge\n"
                f'fixture_prom_temp{{lang="python"}} 21.5\n'
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()

    def log_message(self, format, *args):
        pass


def main() -> None:
    srv = http.server.HTTPServer(("127.0.0.1", PROM_PORT), MetricsHandler)
    actual_port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()

    now_ns = time.time_ns()
    res = {
        "attributes": [
            {"key": "service.name", "value": {"stringValue": SERVICE}},
            {"key": "deployment.environment.name", "value": {"stringValue": "test"}},
            {"key": "fixture.lang", "value": {"stringValue": "python"}},
        ]
    }

    # 1. Traces (root server span + slow failing child client span)
    post_otlp("/v1/traces", {
        "resourceSpans": [{
            "resource": res,
            "scopeSpans": [{
                "scope": {"name": "fixture.python"},
                "spans": [
                    {
                        "traceId": TRACE_ID,
                        "spanId": ROOT_SPAN,
                        "name": "POST /orders",
                        "kind": "SPAN_KIND_SERVER",
                        "startTimeUnixNano": str(now_ns - 600_000_000),
                        "endTimeUnixNano": str(now_ns),
                        "status": {"code": "STATUS_CODE_OK"},
                        "attributes": [{"key": "http.status_code", "value": {"intValue": "200"}}],
                    },
                    {
                        "traceId": TRACE_ID,
                        "spanId": CHILD_SPAN,
                        "parentSpanId": ROOT_SPAN,
                        "name": "SELECT orders",
                        "kind": "SPAN_KIND_CLIENT",
                        "startTimeUnixNano": str(now_ns - 550_000_000),
                        "endTimeUnixNano": str(now_ns - 20_000_000),
                        "status": {"code": "STATUS_CODE_ERROR", "message": "timeout"},
                        "attributes": [
                            {"key": "server.address", "value": {"stringValue": "pg-primary"}},
                            {"key": "db.statement", "value": {"stringValue": "SELECT * FROM users WHERE email = 'alice@example.com'"}},
                        ],
                    },
                ],
            }],
        }]
    })

    # 2. Logs (error log correlated to TRACE_ID)
    post_otlp("/v1/logs", {
        "resourceLogs": [{
            "resource": res,
            "scopeLogs": [{
                "scope": {"name": "fixture.python"},
                "logRecords": [{
                    "timeUnixNano": str(now_ns),
                    "observedTimeUnixNano": str(now_ns),
                    "severityNumber": 17,
                    "severityText": "ERROR",
                    "traceId": TRACE_ID,
                    "spanId": CHILD_SPAN,
                    "body": {"stringValue": "connection refused while charging order"},
                    "attributes": [{"key": "user.id", "value": {"stringValue": "8812"}}],
                }],
            }],
        }]
    })

    # 3. Metrics: cumulative counter across a process restart (startTimeUnixNano change), gauge, histogram
    start1 = now_ns - 10_000_000_000
    start2 = now_ns - 1_000_000_000
    for ts, start_ts, val in [
        (now_ns - 3_000_000_000, start1, 10.0),
        (now_ns - 2_000_000_000, start1, 25.0),
        (now_ns - 500_000_000, start2, 7.0),
    ]:
        post_otlp("/v1/metrics", {
            "resourceMetrics": [{
                "resource": res,
                "scopeMetrics": [{
                    "metrics": [
                        {
                            "name": "fixture_requests_total",
                            "unit": "1",
                            "sum": {
                                "aggregationTemporality": "AGGREGATION_TEMPORALITY_CUMULATIVE",
                                "isMonotonic": True,
                                "dataPoints": [{
                                    "startTimeUnixNano": str(start_ts),
                                    "timeUnixNano": str(ts),
                                    "asDouble": val,
                                    "attributes": [{"key": "code", "value": {"stringValue": "200"}}],
                                }],
                            },
                        },
                        {
                            "name": "fixture_queue_depth",
                            "unit": "1",
                            "gauge": {
                                "dataPoints": [{
                                    "timeUnixNano": str(ts),
                                    "asDouble": 12.0,
                                }],
                            },
                        },
                        {
                            "name": "fixture_latency_seconds",
                            "unit": "s",
                            "histogram": {
                                "aggregationTemporality": "AGGREGATION_TEMPORALITY_DELTA",
                                "dataPoints": [{
                                    "timeUnixNano": str(ts),
                                    "count": "4",
                                    "sum": 1.2,
                                    "explicitBounds": [0.1, 0.5, 1.0],
                                    "bucketCounts": ["1", "2", "1", "0"],
                                }],
                            },
                        },
                    ],
                }],
            }]
        })

    # 4. StatsD UDP counter + gauge
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.sendto(
        f"fixture.statsd.hits:5|c|#service:{SERVICE},lang:python\nfixture.statsd.mem:64|g|#service:{SERVICE}\n".encode(),
        (STATSD_HOST, STATSD_PORT),
    )
    sock.close()

    # 5. Structured JSON stdout log (with listening port for test coordination)
    print(json.dumps({
        "level": "info",
        "msg": "python fixture ready",
        "prom_port": actual_port,
        "trace_id": TRACE_ID,
    }), flush=True)

    # Wait until parent closes stdin (or if FIXTURE_WAIT_STDIN=0, exit immediately).
    if os.environ.get("FIXTURE_WAIT_STDIN", "1") == "1":
        sys.stdin.read()
    srv.shutdown()


if __name__ == "__main__":
    main()
