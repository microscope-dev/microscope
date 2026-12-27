import datetime
import os
import sys

sys.path.insert(0, sys.argv[1])
sys.path.insert(0, sys.argv[2])
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import c_subclasses  # noqa: E402
import numpy  # noqa: E402
import truth  # noqa: E402


class PyDate(datetime.datetime):
    pass


class PyDateSlots(datetime.datetime):
    __slots__ = ("tag",)


class PySubCDateTime(c_subclasses.CDateTime):
    pass


def values():
    ma = numpy.ma.array([1, 2, 3], mask=[False, True, False])
    ma2 = numpy.ma.array([[1, 2], [3, 4]], mask=[[False, True], [True, False]])
    ma_all = numpy.ma.array([1, 2, 3], mask=True)
    ma_none = numpy.ma.array([1, 2, 3])

    c_dt = c_subclasses.CDateTime(1, 1, 1)
    c_dt_sub = PySubCDateTime(1, 1, 1)
    c_td = c_subclasses.CTimeDelta(0)
    py_dt = PyDate(2024, 1, 2, 3, 4, 5)
    py_dt_slots = PyDateSlots(2024, 1, 2, 3, 4, 5)
    py_dt_slots.tag = "ok"

    truth.checkpoint("parked")
    return ma, ma2, ma_all, ma_none, c_dt, c_dt_sub, c_td, py_dt, py_dt_slots


values()
