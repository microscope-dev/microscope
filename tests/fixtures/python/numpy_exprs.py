import os
import sys

sys.path.insert(0, sys.argv[1])
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np  # noqa: E402
import truth  # noqa: E402


def inspect_numpy():
    m = np.arange(12, dtype=np.int64).reshape(3, 4)
    f = np.array([1.5, -2.0, 3.25], dtype=np.float64)
    loss = f.mean()
    s_bool = np.bool_(True)
    s_i8 = np.int8(-7)
    s_u64 = np.uint64(99)
    s_f16 = np.float16(1.5)
    s_f32 = np.float32(2.5)
    s_f64 = np.float64(3.5)
    s_c64 = np.complex64(1 + 2j)
    s_c128 = np.complex128(1.5 - 2.5j)
    s_str = np.str_("hello")
    s_bytes = np.bytes_(b"abc")
    s_dt = np.datetime64("2025-01-15")
    s_td = np.timedelta64(5, "D")
    s_nat = np.datetime64("NaT")

    f16_arr = np.array([1.5, -2.0], dtype=np.float16)
    c64_arr = np.array([1 + 2j, -3j], dtype=np.complex64)
    c128_arr = np.array([1.5 - 2.5j, 4 + 0j], dtype=np.complex128)
    str_arr = np.array(["alpha", "beta"])
    bytes_arr = np.array([b"hi", b"xyz"])
    dt_arr = np.array(["2025-01-15", "NaT"], dtype="datetime64[D]")
    td_arr = np.array([5, -2], dtype="timedelta64[ms]")
    obj_arr = np.array(["item", 42, None], dtype=object)

    truth.checkpoint("parked")


inspect_numpy()
