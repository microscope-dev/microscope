




#define _GNU_SOURCE
#include <stdlib.h>
#include <time.h>

volatile long sink;

__attribute__((noinline)) void read_clock(long reads) {
    struct timespec now;
    for (long read = 0; read < reads; ++read) {
        clock_gettime(CLOCK_MONOTONIC, &now);
        sink += now.tv_nsec;
    }
}

int main(int argc, char **argv) {
    read_clock(argc > 1 ? atol(argv[1]) : 1);
    return 0;
}
