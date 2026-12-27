import io
import sys


def compute(x):
    y = x + 1
    sys.stdin = io.StringIO("c\n")
    breakpoint()
    return y


print("RESULT", compute(41), flush=True)
