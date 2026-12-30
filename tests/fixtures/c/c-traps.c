#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

// --- watch-orphaner ---
static int run_watch_orphaner(int argc, char **argv) {
    if (argc != 4) {
        return 2;
    }
    pid_t pid = (pid_t)strtol(argv[2], NULL, 10);
    uintptr_t address = (uintptr_t)strtoull(argv[3], NULL, 16);
    int st;

    if (ptrace(PTRACE_SEIZE, pid, NULL, NULL) != 0 ||
        ptrace(PTRACE_INTERRUPT, pid, NULL, NULL) != 0 || waitpid(pid, &st, __WALL) != pid) {
        return 3;
    }
    uint64_t control = 1 | 1u << 16 | 2u << 18;
    if (ptrace(PTRACE_POKEUSER, pid, (void *)offsetof(struct user, u_debugreg[0]),
               (void *)address) != 0 ||
        ptrace(PTRACE_POKEUSER, pid, (void *)offsetof(struct user, u_debugreg[7]),
               (void *)(uintptr_t)control) != 0) {
        return 4;
    }
    return 0;
}

// --- hit-count-spin ---
enum { SPIN_WORKERS = 3 };

_Atomic uint64_t spins;

__attribute__((noinline)) void spun(void) {
    atomic_fetch_add_explicit(&spins, 1, memory_order_relaxed);
}

static void *spin_worker(void *argument) {
    (void)argument;
    for (;;) {
        spun();
    }
    return NULL;
}

static int run_hit_count_spin(void) {
    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL)) {
        return 1;
    }
    pthread_t workers[SPIN_WORKERS];
    for (int i = 0; i < SPIN_WORKERS; ++i) {
        if (pthread_create(&workers[i], NULL, spin_worker, NULL) != 0) {
            return 2;
        }
    }
    spin_worker(NULL);
    return 0;
}

// --- variables-threads ---
static _Atomic int vt_second_ready;
static _Atomic int vt_release_second;

__attribute__((noinline)) static void *second_worker(void *argument) {
    (void)argument;
    int thread_value = 202;
    atomic_store_explicit(&vt_second_ready, 1, memory_order_release);
    while (!atomic_load_explicit(&vt_release_second, memory_order_acquire)) {
        __asm__ volatile("" : : "r"(thread_value) : "memory");
    }
    return (void *)(uintptr_t)thread_value;
}

__attribute__((noinline)) static void *first_worker(void *argument) {
    (void)argument;
    int thread_value = 101;
    while (!atomic_load_explicit(&vt_second_ready, memory_order_acquire)) {
    }
    return (void *)(uintptr_t)thread_value; // variables-threads: return
}

static int run_variables_threads(void) {
    pthread_t first;
    pthread_t second;
    if (pthread_create(&second, NULL, second_worker, NULL) != 0 ||
        pthread_create(&first, NULL, first_worker, NULL) != 0) {
        return 2;
    }
    void *first_result;
    void *second_result;
    if (pthread_join(first, &first_result) != 0) {
        return 3;
    }
    atomic_store_explicit(&vt_release_second, 1, memory_order_release);
    if (pthread_join(second, &second_result) != 0) {
        return 4;
    }
    return (uintptr_t)first_result == 101 && (uintptr_t)second_result == 202 ? 0 : 1;
}

// --- watch-attach ---
enum { WATCH_ATTACH_ITERATIONS = 200 };

volatile uint64_t attach_watched;

static void attach_write_half(void) {
    for (int i = 0; i < WATCH_ATTACH_ITERATIONS / 2; ++i) {
        attach_watched += 1;
    }
}

static void *attach_writer(void *argument) {
    (void)argument;
    attach_write_half();
    return NULL;
}

static int run_watch_attach(void) {
    char release;
    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL)) {
        return 1;
    }
    if (printf("READY %p\n", (void *)&attach_watched) < 0 || fflush(stdout) != 0) {
        return 2;
    }
    if (read(STDIN_FILENO, &release, 1) != 1) {
        return 3;
    }
    attach_write_half();
    pthread_t thread;
    if (pthread_create(&thread, NULL, attach_writer, NULL) != 0 || pthread_join(thread, NULL) != 0) {
        return 4;
    }
    return attach_watched == WATCH_ATTACH_ITERATIONS ? 0 : 5;
}

// --- trap-jump ---
volatile int status;
volatile int handled;
static _Atomic int trap_jump_released;

__attribute__((noinline)) void in_handler(void) {
    handled += 1;
}

static void trap_jump_on_signal(int sig) {
    (void)sig;
    in_handler();
}

__attribute__((noinline)) static void trap_jump_step(void) {
    status += 1; // trap-jump: hit
    status += 10; // trap-jump: skipped
    status += 100; // trap-jump: target
}

static void *trap_jump_worker(void *argument) {
    (void)argument;
    trap_jump_step();
    while (atomic_load(&trap_jump_released) == 0) {
        sched_yield();
    }
    return NULL;
}

static int run_trap_jump(void) {
    struct sigaction action = {.sa_handler = trap_jump_on_signal};
    sigemptyset(&action.sa_mask);
    pthread_t thread;
    if (sigaction(SIGUSR1, &action, NULL) != 0 ||
        pthread_create(&thread, NULL, trap_jump_worker, NULL) != 0) {
        return 1;
    }
    while (status == 0) {
        sched_yield();
    }
    atomic_store(&trap_jump_released, 1);
    pthread_join(thread, NULL);
    return status;
}

// --- hit-count-signals ---
enum { HC_WORKERS = 3, HC_SIGNALS = 24, HC_CALLS_PER_SIGNAL = 20 };

static _Atomic uint64_t calls;
static _Atomic int hc_handled;
static _Atomic int hc_workers_ready;
static _Atomic int hc_stop_workers;

volatile uint64_t finished_calls;

__attribute__((noinline)) void contended(void) {
    atomic_fetch_add_explicit(&calls, 1, memory_order_relaxed);
}

__attribute__((noinline)) void finished(uint64_t total_calls) {
    finished_calls = total_calls;
}

static void hc_on_signal(int sig) {
    (void)sig;
    atomic_fetch_add_explicit(&hc_handled, 1, memory_order_relaxed);
}

static void *hc_sig_worker(void *argument) {
    (void)argument;
    atomic_fetch_add_explicit(&hc_workers_ready, 1, memory_order_release);
    while (atomic_load_explicit(&hc_stop_workers, memory_order_acquire) == 0) {
        contended();
    }
    return NULL;
}

static int run_hit_count_signals(void) {
    struct sigaction action = {.sa_handler = hc_on_signal};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGUSR1, &action, NULL) != 0) {
        return 2;
    }
    pthread_t workers[HC_WORKERS];
    for (int i = 0; i < HC_WORKERS; ++i) {
        if (pthread_create(&workers[i], NULL, hc_sig_worker, NULL) != 0) {
            return 3;
        }
    }
    while (atomic_load_explicit(&hc_workers_ready, memory_order_acquire) != HC_WORKERS) {
        sched_yield();
    }
    for (int sent = 0; sent < HC_SIGNALS; ++sent) {
        uint64_t target = (uint64_t)(sent + 1) * HC_CALLS_PER_SIGNAL;
        while (atomic_load_explicit(&hc_handled, memory_order_relaxed) != sent ||
               atomic_load_explicit(&calls, memory_order_relaxed) < target) {
            sched_yield();
        }
        if (pthread_kill(workers[sent % HC_WORKERS], SIGUSR1) != 0) {
            return 4;
        }
    }
    while (atomic_load_explicit(&hc_handled, memory_order_relaxed) != HC_SIGNALS) {
        sched_yield();
    }
    atomic_store_explicit(&hc_stop_workers, 1, memory_order_release);
    for (int i = 0; i < HC_WORKERS; ++i) {
        if (pthread_join(workers[i], NULL) != 0) {
            return 5;
        }
    }
    finished(atomic_load_explicit(&calls, memory_order_relaxed));
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "watch-orphaner") == 0) {
        return run_watch_orphaner(argc, argv);
    }
    if (strcmp(mode, "hit-count-spin") == 0) {
        return run_hit_count_spin();
    }
    if (strcmp(mode, "variables-threads") == 0) {
        return run_variables_threads();
    }
    if (strcmp(mode, "watch-attach") == 0) {
        return run_watch_attach();
    }
    if (strcmp(mode, "trap-jump") == 0) {
        return run_trap_jump();
    }
    if (strcmp(mode, "hit-count-signals") == 0) {
        return run_hit_count_signals();
    }
    return 99;
}
