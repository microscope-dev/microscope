import time


def hot():
    t0 = time.process_time()
    total = 0
    for i in range(100_000):
        total += i  # FALSE_COND_LINE
    elapsed_ms = (time.process_time() - t0) * 1000.0
    done = total  # DONE_LINE
    return done, elapsed_ms


res, ms = hot()
print(f"FALSE_COND_MS {ms:.2f} RES {res}", flush=True)
