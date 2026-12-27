import os
import sys
import time


def tick(n):
    val = n + 1  # TICK_LINE
    return val


mode = sys.argv[1]
print(f"READY {os.getpid()}", flush=True)
if mode == "stopped":
    # Wait until signaled on stdin, then hit TICK_LINE, then run fast loop.
    sys.stdin.readline()
    tick(1)
else:
    # Run ticks while debugger attaches and gets SIGKILLed.
    deadline = time.monotonic() + 8.0
    hits = 0
    while hits < 30 and time.monotonic() < deadline:
        tick(hits)
        hits += 1
        time.sleep(0.05)  # sleep-ok: workload

# Post-kill tight loop: proves monitoring was disarmed and speed is native.
t0 = time.monotonic()
acc = 0
for i in range(100_000):
    acc += 1
elapsed_ms = (time.monotonic() - t0) * 1000.0
print(f"CLEAN_EXIT {acc} {elapsed_ms:.2f}", flush=True)
