"""Drive the two receivers concurrently without charging the sender to the agent."""

import http.client
import json
import socket
import sys
import time
from concurrent.futures import ThreadPoolExecutor

seconds = int(sys.argv[3])


def pace(deadline):
    time.sleep(max(0, deadline - time.monotonic())) # sleep-ok: workload


def statsd(start):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.connect(("127.0.0.1", int(sys.argv[2])))
        for i in range(seconds * 1000):
            pace(start + i / 1000)
            for _ in range(50):
                sock.send(b"load_requests:1|c|#service:checkout")


def logs(start):
    conn = http.client.HTTPConnection(sys.argv[1], timeout=5)
    for i in range(seconds * 100):
        records = [{"body": {"stringValue": f"request {100*i+j}"}} for j in range(100)]
        payload = json.dumps({"resourceLogs": [{"scopeLogs": [{"logRecords": records}]}]})
        pace(start + i / 100)
        conn.request("POST", "/v1/logs", payload, {"Content-Type": "application/json"})
        response = conn.getresponse()
        body = response.read()
        if response.status != 200:
            raise RuntimeError(body)
    conn.close()


with ThreadPoolExecutor(2) as pool:
    start = time.monotonic() + 0.05
    sends = [pool.submit(worker, start) for worker in (statsd, logs)]
    for send in sends:
        send.result()
    elapsed = time.monotonic() - start
    print(f"Sent {seconds*10000:,} logs and {seconds*50000:,} datagrams in {elapsed:.3f}s")
    if elapsed > seconds + 0.02:
        raise RuntimeError("sender fell behind")
