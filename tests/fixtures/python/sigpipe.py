import os
import signal

print("SIGPIPE", signal.getsignal(signal.SIGPIPE), flush=True)
r, w = os.pipe()
os.close(r)
try:
    os.write(w, b"x")
except BrokenPipeError:
    print("HANDLED BrokenPipeError", flush=True)
finally:
    os.close(w)
