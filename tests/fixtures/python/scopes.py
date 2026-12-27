import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import truth  # noqa: E402


timeout = 30
v = 100


class Config:
    timeout = 5
    retries = 3
    truth.checkpoint("class_body")


exec(
    "timeout = 99\nresult = timeout + 1\ntruth.checkpoint('exec_body')\n",
    {"timeout": 1, "truth": truth},
    {},
)


def _park_comp(tag):
    truth.checkpoint(tag)
    return 0


res = [_park_comp("mod_comp") + v + 1 for v in range(1)]
truth.checkpoint("mod_after")


def unknown_name():
    greeting = "hi"
    truth.checkpoint("func_body")
    return greeting


unknown_name()
