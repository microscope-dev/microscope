def work(i):
    return i


def for_loop():
    for i in range(100): work(i)  # FOR_LINE


def comprehension():
    return [work(i) for i in range(100)]  # COMP_LINE


def two_lines():
    for i in range(100):
        work(i)  # TWO_LINE


for_loop()
comprehension()
two_lines()
print("ONELINE_DONE", flush=True)
