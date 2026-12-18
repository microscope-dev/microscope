#include <stdint.h>
#include <stdio.h>

struct Point {
    int32_t x;
    int32_t y;
};

__attribute__((noinline))
int64_t leaf_sum(struct Point p, int64_t scale) {
    int64_t acc = (int64_t)p.x * scale + (int64_t)p.y;
    return acc + 7;
}

__attribute__((noinline))
int64_t middle_compute(int32_t a, int32_t b) {
    struct Point pt = { a, b };
    int64_t first = leaf_sum(pt, 3);
    int64_t second = leaf_sum((struct Point){ b, a }, 5);
    return first + second;
}

int main(int argc, char **argv) {
    (void)argv;
    int64_t total = middle_compute(argc + 10, argc + 20);
    printf("total=%lld\n", (long long)total);
    return 0;
}
