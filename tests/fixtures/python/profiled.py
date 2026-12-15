





import ctypes
import dataclasses
import sys
import threading
import time

stopping = threading.Event()


def work(count):
    total = 0
    for number in range(count):  # LINE work-loop
        total += number * number  # LINE work-add
    return total


def name_thread():
    if "--bad-names" in sys.argv:
        name = ("🧬" * 4).encode()
        assert ctypes.CDLL(None).prctl(15, ctypes.c_char_p(name), 0, 0, 0) == 0
        with open("/proc/thread-self/status", "rb") as source:
            name_field = source.readline()
        try:
            name_field.decode()
        except UnicodeDecodeError:
            pass
        else:
            raise AssertionError("the kernel name must end in a partial UTF-8 character")


def spin():
    name_thread()
    while not stopping.is_set():
        work(1000)  # LINE spin


def nap():
    name_thread()
    while not stopping.is_set():
        # sleep-ok: workload
        time.sleep(0.001)  # LINE nap


def trace(line):
    for _ in range(10_000):
        pass


Line = dataclasses.make_dataclass("Line", ["end"], namespace={"__post_init__": trace})


def draw(point):
    point.line = Line(0)


Point = dataclasses.make_dataclass("Point", ["origin"], namespace={"__post_init__": draw})


def build():
    name_thread()
    while not stopping.is_set():
        for _ in range(100):
            Point(0)


name_thread()

threads = [
    threading.Thread(target=spin, name="spinner-1"),
    threading.Thread(target=spin, name="spinner-2"),
    threading.Thread(target=nap, name="napper"),
]
if "--dataclasses" in sys.argv:
    threads.append(threading.Thread(target=build, name="builder"))
for thread in threads:
    thread.start()

sys.stdin.readline()
stopping.set()
for thread in threads:
    thread.join()
