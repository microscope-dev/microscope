import time


def helper(x):
    return x + 1


def work():
    t0 = time.monotonic()
    total = 0
    for i in range(150_000):
        total = helper(total)
    t1 = time.monotonic()
    done = total  # DONE_LINE
    return done, t1 - t0


result, elapsed = work()
print(f"ELAPSED_MS {elapsed * 1000:.2f} RESULT {result}", flush=True)
