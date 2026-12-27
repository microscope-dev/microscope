import sys
import threading
import time

stop = threading.Event()
wake_idle = threading.Event()


def burst_work(n):
    total = 0
    for i in range(n):
        total += i  # BURST_LINE
    return total


def worker():
    while not stop.is_set():
        burst_work(200)
        time.sleep(0.02)  # sleep-ok: workload


def idle():
    wake_idle.wait()
    # Run Python after waking post-detach so any unretracted PEP 768 request
    # would print "Can't open debugger script".
    print("IDLE WOKE", burst_work(5), flush=True)


t_idle = threading.Thread(target=idle, name="idle-thread")
t_work = threading.Thread(target=worker, name="burst-worker")
t_idle.start()
t_work.start()
print("READY", flush=True)

# Wait for harness to close stdin (after detach).
sys.stdin.read()

stop.set()
t_work.join()
wake_idle.set()
t_idle.join()
print("DONE", flush=True)
