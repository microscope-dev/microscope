# Calls into the standard library, which calls back at each `INTO` line.
import asyncio
import contextlib
import functools
import json
import math
import statistics
import string
import sys


def key(number):
    return -number  # INTO: key


def default(value):
    return sorted(value)  # INTO: default


@contextlib.contextmanager
def opened(events):
    events.append('open')  # INTO: enter
    yield
    events.append('close')  # INTO: leave


class Shape:

    @functools.cached_property
    def area(self):
        return 4  # INTO: property


class Names(string.Template):

    def __init__(self, text):
        super().__init__(text)  # INTO: constructor


async def work():
    await asyncio.sleep(0)
    return 1  # INTO: coroutine


def main():
    numbers = [3, 1, 2]  # BEGIN
    numbers.sort(key=key)
    text = json.dumps({'odd': {1, 3}}, default=default)
    events = []
    numbers.append(math.hypot(3, 4))
    with opened(events):
        text += str(Shape().area)
    text += Names('$a').substitute(a='b')
    worked = asyncio.run(work())
    # Too long to step through line by line.
    mean = statistics.fmean(number for number in range(3))
    drawn = sum(string.capwords('a b') == 'A B' for _ in range(20_000))
    assert (len(events), worked, mean, drawn) == (2, 1, 1.0, 20_000)
    sys.exit(0)  # INTO: last


main()
