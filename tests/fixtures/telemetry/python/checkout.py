"""Checkout: 400 ms elapsed, not 200 + 280 + 100 ms of child work.

Two identical retry logs point to the failed attempt. Replay the pair without
context: matching timestamps don't prove membership. OTLP spans require IDs.
The gauge has three minute buckets: measured zero, baseline, then spike.
CPU self weights are the actual sample weights at each leaf, not span times.
"""

import os
import sys
import time

from app import post_otlp

TRACE = "0123456789abcdef0123456789abcdef"


def resource(service):
    return {"attributes": [
        {"key": "service.name", "value": {"stringValue": service}},
        {"key": "deployment.environment.name", "value": {"stringValue": "staging"}},
        {"key": "process.pid", "value": {"intValue": str(os.getpid())}},
    ]}


def charge():
    wall = time.monotonic() + 0.4
    cpu = time.process_time() + 0.05
    while time.monotonic() < wall or time.process_time() < cpu:
        sum(range(10000))


def checkout():
    start = time.time_ns()
    charge()
    now = time.time_ns()
    if now - start > 400_000_000:
        start = now - 400_000_000

    def ts(ms):
        return str(start + ms * 1_000_000)

    def span(number, name, begin, end):
        return {
            "traceId": TRACE, "spanId": f"{number:016x}", "name": name,
            **({"parentSpanId": "0000000000000001"} if number != 1 else {}),
            "startTimeUnixNano": ts(begin), "endTimeUnixNano": ts(end),
            "status": {"code": "STATUS_CODE_ERROR" if number == 2 else "STATUS_CODE_OK"},
        }

    res = resource("checkout")
    post_otlp("/v1/traces", {"resourceSpans": [
        {"resource": res, "scopeSpans": [{"spans": [
            span(1, "POST /checkout", 0, 400),
            span(2, "charge", 20, 220),
            span(4, "charge retry", 240, 340),
        ]}]},
        {"resource": resource("inventory"), "scopeSpans": [{"spans": [
            span(3, "reserve", 40, 320),
        ]}]},
    ]})
    context = {"traceId": TRACE, "spanId": "0000000000000002"}
    post_otlp("/v1/logs", {"resourceLogs": [{
        "resource": res, "scopeLogs": [{"logRecords": [
            {"timeUnixNano": ts(offset), "severityNumber": 13, "severityText": "WARN",
             "body": {"stringValue": "charge timed out; retrying"}, **ids}
            for ids in (context, {}) for offset in (218, 219)
        ]}],
    }]})
    post_otlp("/v1/metrics", {"resourceMetrics": [{
        "resource": res, "scopeMetrics": [{"metrics": [{
            "name": "checkout.latency_ms", "unit": "ms",
            "gauge": {"dataPoints": [
                {"timeUnixNano": ts(offset), "asDouble": value}
                for offset, value in [(-120000, 0), (-60000, 25), (0, 400)]
            ]},
        }]}],
    }]})


if __name__ == "__main__":
    if sys.argv[1:] == ["--unrelated"]:
        charge()
    else:
        checkout()
