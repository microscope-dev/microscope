"""After ../services just up + just build and cargo build --bin microscope:
./scripts/dev.sh --command python3 scripts/checkout-hosted.py
Creates a fresh dev account and project. With --serve IP:PORT, uses the dev
seed in a fresh org and leaves Vite and services running. HUP reloads services.
"""

import argparse
import ipaddress
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from contextlib import contextmanager
from http.cookiejar import CookieJar, DefaultCookiePolicy


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@contextmanager
def running(args, **kwargs):
    with subprocess.Popen(args, **kwargs) as child:
        try:
            yield child
        finally:
            child.send_signal(signal.SIGTERM if child.stdin else signal.SIGINT)
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()


def ready(child, number):
    deadline = time.monotonic() + 10
    while child.poll() is None and time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", number), timeout=1):
                return
        except ConnectionRefusedError:
            time.sleep(0.05)
    raise RuntimeError(f"{child.args[0]} didn't listen on {number}")


def verify(results, flame):
    metrics, spans, logs = results
    start = spans[0][0]
    trace = "0123456789abcdef0123456789abcdef"
    expected = [
        (0, "checkout", "POST /checkout", 400, "ok"),
        (20, "checkout", "charge", 200, "error"),
        (40, "inventory", "reserve", 280, "ok"),
        (240, "checkout", "charge retry", 100, "ok"),
    ]
    for i, (offset, service, name, duration, status) in enumerate(expected, 1):
        assert spans[i - 1] == [start + offset * 1_000_000, service, "staging", name,
                                duration * 1_000_000, status, trace, f"{i:016x}", f"{int(i != 1):016x}"]
    assert logs == [
        [start + offset * 1_000_000, "checkout", "staging", "charge timed out; retrying", tid, sid]
        for offset in (218, 219) for tid, sid in [("0" * 32, "0" * 16), (trace, "0000000000000002")]
    ]
    assert [point[1:] for point in metrics] == [
        ["checkout", "staging", "checkout.latency_ms", "ms", value] for value in (0, 25, 400)
    ]
    assert flame["unit"] == "nanoseconds" and not flame["truncated"] and not flame["locked"]
    assert sum(flame["own"]) == flame["weight"] > 0


def probe(origin, state, serve):
    # Like browsers, treat this loopback development origin as trustworthy.
    cookies = CookieJar(DefaultCookiePolicy(allowed_domains=("127.0.0.1",), secure_protocols=("http",)))
    client = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cookies))

    def post(path, **body):
        request = urllib.request.Request(origin + "/api/" + path, json.dumps(body).encode(),
                                         {"Content-Type": "application/json", "Origin": origin})
        try:
            with client.open(request, timeout=5) as response:
                data = response.read()
        except urllib.error.HTTPError as e:
            raise RuntimeError(f"{path}: {e.code} {e.read()}") from e
        if path == "query/sql":
            meta, *rows = [json.loads(line) for line in data.splitlines()]
            assert meta["type"] == "meta" and meta["engine"] == "clickhouse"
            return [row["values"] for row in rows]
        return json.loads(data) if data else None

    name = "co" + secrets.token_hex(5)
    org = None
    if serve:
        # Public development seed documented in ../services/justfile.
        post("login", username_or_email="dev", password="microscope")
        org = post("orgs", name=f"Checkout {name}")["id"]
    else:
        password = secrets.token_urlsafe(24)
        post("users", username=name, email=name + "@example.test", password=password)
        post("login", username_or_email=name, password=password)
    project = post("projects", name="checkout", org_id=org)["id"]
    key = post("fleet/keys", name=name, org_id=org, tags={"environment": "staging"}, max_uses=1)
    otlp = port()
    config = state / "agent.toml"
    config.write_text(f"""[record]
enabled = true
process = "{name}"
service = "checkout"
project = "checkout"
default_project = "checkout"
preset = "dev"
chunk_ms = 1000
post_ms = 500
[telemetry]
otlp_http.enabled = true
otlp_http.bind = "127.0.0.1:{otlp}"
otlp_grpc.enabled = false
prometheus.remote_write_enabled = false
prometheus.scrape_enabled = false
statsd.enabled = false
logs.enabled = false
journald.enabled = false
kmsg.enabled = false
host_metrics.enabled = false
k8s.enabled = false
""")
    python = state / name
    python.symlink_to(sys.executable)
    env = dict(os.environ, MICROSCOPE_ENROLL=key["enroll_url"], MICROSCOPE_STATE_DIR=str(state),
               MICROSCOPE_CLOUD_METADATA="false")
    workload = dict(os.environ, OTEL_EXPORTER_OTLP_ENDPOINT=f"http://127.0.0.1:{otlp}")
    with running([python, "-B", "-c", "import checkout; input(); checkout.checkout(); input()"],
                 cwd="tests/fixtures/telemetry/python", env=workload, stdin=subprocess.PIPE) as app, \
         running(["target/debug/microscope", "agent", "run", "--config", config], env=env) as agent:
        ready(agent, otlp)
        app.stdin.write(b"\n")
        app.stdin.flush()
        deadline = time.monotonic() + 20
        while True:
            if app.poll() is not None or agent.poll() is not None:
                raise RuntimeError("fixture or agent exited before delivery")
            flame = post("query/flame", project_id=project)
            results = [post("query/sql", org=str(org) if org else None, sql="SELECT " + query) for query in [
                "ts, service, env, name, unit, value FROM metrics ORDER BY ts",
                "ts, service, env, name, duration, status, trace_id, span_id, parent_id FROM spans ORDER BY ts",
                "ts, service, env, body, trace_id, span_id FROM logs ORDER BY ts, trace_id",
            ]]
            counts = [len(rows) for rows in results]
            if (counts == [3, 4, 4] and flame["samples"]) or time.monotonic() > deadline:
                break
            time.sleep(0.5)
        print(json.dumps(results))
        print("samples", flame["samples"], "weight", flame["weight"])
        if counts != [3, 4, 4] or not flame["samples"]:
            print(json.loads((state / "status.json").read_text()).get("telemetry"))
            raise RuntimeError(f"metrics, spans, logs: {counts}; expected [3, 4, 4] and CPU samples")
        verify(results, flame)
        linked = post("query/sql", org=str(org) if org else None, project=project,
                      sql="SELECT count(*) AS n FROM logs", trace_id="0123456789abcdef0123456789abcdef")
        assert linked == [[2]], linked
        if serve:
            minute = 60_000
            start = results[0][0][0] // 1_000_000 // minute * minute
            end = results[0][-1][0] // 1_000_000 // minute * minute + minute
            print(f"http://{serve}/app/dashboards/service-health?org={org}&project={project}&range={start}-{end}", flush=True)


def backend(listen, origin):
    return running([
        "../services/target/debug/microscope-services", "--listen", f"127.0.0.1:{listen}",
        "--public-url", origin + "/app/", "--agent-token-keys", "1:" + secrets.token_urlsafe(32),
        "--storage-bucket", "dev", "--storage-endpoint", "http://127.0.0.1:8333",
        "--storage-access-key", "microscope", "--storage-secret-key", "microscope-dev-secret",
        "--storage-allow-http", "--clickhouse-url", "http://127.0.0.1:8123",
        "--clickhouse-writer-password", "microscope-dev", "--clickhouse-reader-password", "microscope-dev",
        "--ingest-fold-ms", "500", "--loader-wait-ms", "250",
    ])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serve", metavar="IP:PORT", help="serve the fixture on a trusted development network")
    parser.add_argument("--port", type=int, help="loopback services port (default: random)")
    args = parser.parse_args()
    listen = args.port or port()
    origin = f"http://127.0.0.1:{listen}"
    if args.serve:
        host, number = args.serve.split(":")
        address = ipaddress.IPv4Address(host)
        if not (address.is_loopback or address in ipaddress.IPv4Network("100.64.0.0/10")):
            parser.error("use a loopback or CGNAT (100.64.0.0/10) IPv4 address")
        with socket.socket() as sock:
            sock.bind((host, int(number)))

    # Enrollment signs the public origin. Agents require HTTPS except on loopback.
    with tempfile.TemporaryDirectory() as state, backend(listen, origin) as server:
        ready(server, listen)
        probe(origin, Path(state), args.serve)
    if not args.serve:
        return

    reload = threading.Event()
    signal.signal(signal.SIGHUP, lambda *_: reload.set())
    with running(["./node_modules/.bin/vite", "--host", host, "--port", number, "--strictPort"],
                 cwd="web", env=dict(os.environ, MICROSCOPE_SERVICES_URL=origin)) as vite:
        while True:
            with backend(listen, f"http://{args.serve}") as server:
                ready(server, listen)
                print(f"http://{args.serve}/app/ (PID {os.getpid()}), HUP to reload services", flush=True)
                while not reload.wait(1):
                    if vite.poll() is not None or server.poll() is not None:
                        raise RuntimeError("Vite or services exited")
                reload.clear()


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        main()
    except KeyboardInterrupt:
        pass
