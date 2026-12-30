#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long long now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

// --- moved-jit ---
__attribute__((noinline)) void spin(void) {
    for (;;) {
        __asm__ volatile("" ::: "memory");
    }
}

// --- phases ---
enum { PHASES_SECOND_MS = 300 };

volatile unsigned long phases_sink;
static _Atomic int phases_released;

static void *wait_for_release(void *unused) {
    (void)unused;
    char byte;
    if (read(STDIN_FILENO, &byte, 1) != 1) {
        return (void *)1;
    }
    atomic_store_explicit(&phases_released, 1, memory_order_release);
    return NULL;
}

__attribute__((noinline)) void first(void) {
    while (atomic_load_explicit(&phases_released, memory_order_acquire) == 0) {
        phases_sink++;
    }
}

__attribute__((noinline)) void second(void) {
    long long until = now_ns() + PHASES_SECOND_MS * 1000000LL;
    while (now_ns() < until) {
        phases_sink++;
    }
}

static int run_phases(void) {
    pthread_t waiter;
    if (pthread_create(&waiter, NULL, wait_for_release, NULL) != 0) {
        return 2;
    }
    first();
    void *result;
    if (pthread_join(waiter, &result) != 0 || result != NULL) {
        return 3;
    }
    second();
    return 0;
}

// --- offcpu ---
enum { OFFCPU_ROUNDS = 5, OFFCPU_NAP_MS = 20, OFFCPU_SPIN_MS = 100 };

volatile unsigned long offcpu_sink;
static cpu_set_t one_cpu;
static _Atomic int offcpu_arrived;

static void offcpu_spin(long long nanoseconds) {
    long long until = now_ns() + nanoseconds;
    while (now_ns() < until) {
        offcpu_sink++;
    }
}

static void *sleeper(void *unused) {
    (void)unused;
    pthread_setname_np(pthread_self(), "sleeper");
    struct timespec nap = {0, OFFCPU_NAP_MS * 1000000L};
    for (int round = 0; round < OFFCPU_ROUNDS; ++round) {
        offcpu_spin(1000000);
        while (nanosleep(&nap, &nap) != 0) { // sleep-ok: workload
        }
        nap.tv_nsec = OFFCPU_NAP_MS * 1000000L;
    }
    return NULL;
}

static void *spinner(void *unused) {
    (void)unused;
    pthread_setname_np(pthread_self(), "spinner");
    if (sched_setaffinity(0, sizeof one_cpu, &one_cpu) != 0) {
        return (void *)1;
    }
    atomic_fetch_add_explicit(&offcpu_arrived, 1, memory_order_acq_rel);
    while (atomic_load_explicit(&offcpu_arrived, memory_order_acquire) != 2) {
        sched_yield();
    }
    offcpu_spin(OFFCPU_SPIN_MS * 1000000LL);
    return NULL;
}

static int run_offcpu(void) {
    cpu_set_t allowed;
    if (sched_getaffinity(0, sizeof allowed, &allowed) != 0) {
        return 2;
    }
    CPU_ZERO(&one_cpu);
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (CPU_ISSET(cpu, &allowed)) {
            CPU_SET(cpu, &one_cpu);
            break;
        }
    }
    pthread_t threads[3];
    void *(*starts[3])(void *) = {sleeper, spinner, spinner};
    for (int i = 0; i < 3; ++i) {
        if (pthread_create(&threads[i], NULL, starts[i], NULL) != 0) {
            return 3;
        }
    }
    for (int i = 0; i < 3; ++i) {
        void *result;
        if (pthread_join(threads[i], &result) != 0 || result != NULL) {
            return 4;
        }
    }
    return 0;
}

// --- attach-children ---
enum { ATTACH_CHILDREN_CALLS = 3 };

volatile unsigned long children_sink;

__attribute__((noinline)) void leaf(void) {
    children_sink++;
}

__attribute__((noinline)) void outer(void) {
    for (int call = 0; call < ATTACH_CHILDREN_CALLS; ++call) {
        leaf();
    }
    children_sink++;
}

static int run_attach_children(void) {
    static const char ready[] = "READY\n";
    char release;
    int go[2];
    if (pipe(go) != 0) {
        return 2;
    }

    pid_t child = fork();
    if (child < 0) {
        return 3;
    }
    if (child == 0) {
        close(go[1]);
        if (read(go[0], &release, 1) != 1) {
            _exit(4);
        }
        outer();
        _exit(0);
    }
    close(go[0]);

    if (write(STDOUT_FILENO, ready, sizeof ready - 1) != (ssize_t)(sizeof ready - 1)) {
        return 5;
    }
    if (read(STDIN_FILENO, &release, 1) != 1 || write(go[1], &release, 1) != 1) {
        return 6;
    }
    outer();

    int st;
    if (waitpid(child, &st, 0) != child) {
        return 7;
    }
    return WIFEXITED(st) ? WEXITSTATUS(st) : 8;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "moved-jit") == 0) {
        struct rlimit cpu = {.rlim_cur = 60, .rlim_max = 60};
        setrlimit(RLIMIT_CPU, &cpu);

        unsigned char code[] = {
            0x55, 0x48, 0x89, 0xe5, 0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xd0, 0x5d, 0xc3,
        };
        uint64_t target = (uint64_t)(uintptr_t)spin;
        memcpy(&code[6], &target, sizeof target);

        long page = sysconf(_SC_PAGESIZE);
        unsigned char *written = mmap(NULL, page, PROT_READ | PROT_WRITE | PROT_EXEC,
                                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        void *place = mmap(NULL, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (written == MAP_FAILED || place == MAP_FAILED) {
            perror("mmap");
            return 1;
        }
        memcpy(written, code, sizeof code);
        void *moved = mremap(written, page, page, MREMAP_MAYMOVE | MREMAP_FIXED, place);
        if (moved == MAP_FAILED) {
            perror("mremap");
            return 1;
        }

        char path[64];
        snprintf(path, sizeof path, "/tmp/perf-%d.map", getpid());
        FILE *map = fopen(path, "w");
        if (map == NULL) {
            perror(path);
            return 1;
        }
        fprintf(map, "%lx %zx jitted_call\n", (unsigned long)(uintptr_t)moved, sizeof code);
        fclose(map);

        void (*jitted)(void) = (void (*)(void))moved;
        jitted();
        return 0;
    }
    if (strcmp(mode, "phases") == 0) {
        return run_phases();
    }
    if (strcmp(mode, "offcpu") == 0) {
        return run_offcpu();
    }
    if (strcmp(mode, "attach-children") == 0) {
        return run_attach_children();
    }
    return 99;
}
