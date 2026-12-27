import os
import warnings


def after_forks():
    value = 7  # AFTER_FORKS
    return value


with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    for _ in range(5):
        pid = os.fork()
        if pid == 0:
            os._exit(0)
        _, status = os.waitpid(pid, 0)
        assert os.waitstatus_to_exitcode(status) == 0

dep = [str(w.message) for w in caught if issubclass(w.category, DeprecationWarning)]
print(f"DEPRECATION_WARNINGS {len(dep)} {dep}", flush=True)
print("AFTER_FORKS", after_forks(), flush=True)
