#include <cstdio>

#include "stepping.h"

int measure(const stepping::Sized &sized) {
    return sized.size(); // stepping: measure
}

int main() {
    stepping::Gauge gauge(4);
    int total = stepping::scaled(1); // stepping: first scaled
    total += stepping::scaled(2); // stepping: second scaled
    total += measure(gauge);
    std::printf("%d\n", total);
    return 0;
}
