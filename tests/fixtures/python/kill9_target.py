import os
import select
import sys
import time


def tick(n):
    val = n + 1  # TICK_LINE
    return val


mode = sys.argv[1]
print(f"READY {os.getpid()}", flush=True)
if mode in ("attached", "stopped"):
    # Wait until signaled on stdin, then hit TICK_LINE, then run fast loop.
    sys.stdin.readline()
    tick(1)
else:
    # Run ticks until the test closes stdin right after SIGKILLing the debugger.
    deadline = time.monotonic() + 30.0
    hits = 0
    while time.monotonic() < deadline:
        tick(hits)
        print(f"TICK {hits}", flush=True)
        hits += 1
        ready, _, _ = select.select([sys.stdin], [], [], 0.05)
        if ready:
            break

# Post-kill dlopen check: proves `_dl_debug_state` was disarmed on attached Python.
import _json  # noqa: E402, F401
import ctypes  # noqa: E402

ctypes.CDLL(None)

# Post-kill tight loop: proves monitoring was disarmed and speed is native.
t0 = time.monotonic()
acc = 0
for i in range(100_000):
    acc += 1
elapsed_ms = (time.monotonic() - t0) * 1000.0
print(f"CLEAN_EXIT {acc} {elapsed_ms:.2f}", flush=True)
