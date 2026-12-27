import signal
import sys
import time


class Timeout(Exception):
    pass


def handler(*_):
    raise Timeout()


def spin(i):
    return i + 1


def check_sigalrm():
    signal.signal(signal.SIGALRM, handler)
    signal.setitimer(signal.ITIMER_REAL, 0.15)
    i = 1
    start = time.monotonic()
    try:
        while i < 200_000_000 and (i % 4096 or time.monotonic() - start < 2.5):
            i = spin(i)
    except Timeout:
        return "TIMEOUT_OK"
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
    return "TIMEOUT_MISSED"


def check_getframe():
    def f():
        return 1

    saved = sys._getframe
    del sys._getframe
    try:
        val = f() + f()
    finally:
        sys._getframe = saved
    return f"GETFRAME_OK_{val}"


def check_recursion():
    def down(n):
        return down(n + 1)

    try:
        down(0)
    except RecursionError:
        return "RECURSION_OK"
    return "RECURSION_MISSED"


def after():
    marker = 99  # AFTER_LINE
    return marker


print(check_sigalrm(), flush=True)
print(check_getframe(), flush=True)
print(check_recursion(), flush=True)
print("AFTER", after(), flush=True)
