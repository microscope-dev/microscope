#include <cstdio>
#include <exception>

#include "stepping.h"

namespace {

int cleanups = 0;

struct Cleanup {
    ~Cleanup() {
        cleanups += 1; // stepping: cleanup
    }
};

}

int measure(const stepping::Sized &sized) {
    return sized.size(); // stepping: measure
}

__attribute__((noinline)) int relay(int value) {
    Cleanup cleanup;
    int checked = stepping::checked(value); // stepping: relay call
    return checked + 1;
}

__attribute__((noinline)) int caught(int value) {
    try {
        return relay(value);
    } catch (const std::exception &) { // stepping: catch
        return -1; // stepping: handler
    }
}

__attribute__((noinline)) int countdown(int depth) {
    if (depth == 0) {
        throw depth; // stepping: countdown throw
    }
    try {
        return countdown(depth - 1) + 1;
    } catch (int) { // stepping: countdown catch
        if (depth < 2) {
            throw; // stepping: rethrow
        }
        return -depth;
    }
}

int main() {
    stepping::Gauge gauge(4);
    int total = stepping::scaled(1); // stepping: first scaled
    total += stepping::scaled(2); // stepping: second scaled
    total += measure(gauge);
    total += caught(1);
    total += caught(5); // stepping: caught throw
    total += countdown(3); // stepping: after caught
    std::printf("%d %d\n", total, cleanups);
    return 0;
}
