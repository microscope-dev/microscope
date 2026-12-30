#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

// --- burst ---
enum { BURST_THREADS = 400 };

static void *burst_nothing(void *argument) {
    return argument;
}

__attribute__((noinline)) void burst_done(int threads) {
    (void)threads;
}

static int run_burst(void) {
    for (int i = 0; i < BURST_THREADS; ++i) {
        pthread_t thread;
        if (pthread_create(&thread, NULL, burst_nothing, NULL) != 0 ||
            pthread_join(thread, NULL) != 0) {
            return 1;
        }
    }
    burst_done(BURST_THREADS);
    return 0;
}

// --- exited-leader ---
static volatile int exited_leader_stop;

static void *exited_leader_worker(void *unused) {
    (void)unused;
    while (!exited_leader_stop) {
        sched_yield(); // exited-leader: yield
    }
    return NULL;
}

static int run_exited_leader(int argc) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, exited_leader_worker, NULL) != 0) {
        return 2;
    }
    if (argc > 2) {
        exited_leader_stop = 1;
    }
    pthread_exit(NULL); // exited-leader: pthread_exit
}

// --- stress ---
enum { STRESS_ITERATIONS = 64 };

static uint64_t stress_completed;

__attribute__((noinline)) static void churn_breakpoint(void) {
    stress_completed += 1;
}

static void *stress_worker(void *argument) {
    (void)argument;
    churn_breakpoint();
    return NULL;
}

static int run_stress(void) {
    for (int i = 0; i < STRESS_ITERATIONS; ++i) {
        pthread_t thread;
        if (pthread_create(&thread, NULL, stress_worker, NULL) != 0) {
            return 2;
        }
        if (pthread_join(thread, NULL) != 0) {
            return 3;
        }
    }
    return stress_completed == STRESS_ITERATIONS ? 0 : 4;
}

// --- attach-exited-leader ---
static __thread int worker_value;

static void *attach_exited_leader_worker(void *unused) {
    static const char ready_message[] = "READY\n";
    char release;

    (void)unused;
    worker_value = 31;
    if (write(STDOUT_FILENO, ready_message, sizeof(ready_message) - 1) !=
        (ssize_t)(sizeof(ready_message) - 1)) {
        exit(3);
    }
    if (read(STDIN_FILENO, &release, 1) != 1) {
        exit(4);
    }
    exit(worker_value);
}

static int run_attach_exited_leader(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, attach_exited_leader_worker, NULL) != 0) {
        return 2;
    }
    pthread_exit(NULL);
}

// --- attach-leader-exits ---
static volatile int leader_exits_released;

static void *attach_leader_exits_worker(void *unused) {
    char byte;
    (void)unused;
    while (!leader_exits_released) {
        sched_yield();
    }
    if (read(STDIN_FILENO, &byte, 1) != 1) {
        exit(4);
    }
    exit(7);
}

static int run_attach_leader_exits(void) {
    pthread_t thread;
    char byte;
    if (pthread_create(&thread, NULL, attach_leader_exits_worker, NULL) != 0) {
        return 2;
    }
    printf("READY\n");
    fflush(stdout);
    if (read(STDIN_FILENO, &byte, 1) != 1) {
        return 3;
    }
    leader_exits_released = 1;
    pthread_exit(NULL);
}

// --- vfork-threads ---
static int vfork_release[2];

__attribute__((noinline)) int child_work(int code) {
    return code;
}

__attribute__((noinline)) int thread_work(int value) {
    return value + 2;
}

static void *vfork_threads_worker(void *argument) {
    char byte;
    (void)argument;
    if (read(vfork_release[0], &byte, 1) == 1) {
        thread_work(40);
    }
    return NULL;
}

static int run_vfork_threads(void) {
    pthread_t thread;
    if (pipe(vfork_release) != 0 || pthread_create(&thread, NULL, vfork_threads_worker, NULL) != 0) {
        return 1;
    }
    int status = 0;
    pid_t child = vfork();
    if (child == 0) {
        _exit(child_work(7));
    }
    if (child < 0 || waitpid(child, &status, 0) != child) {
        return 2;
    }
    if (write(vfork_release[1], "g", 1) != 1) {
        return 3;
    }
    pthread_join(thread, NULL);
    return WIFEXITED(status) && WEXITSTATUS(status) == 7 ? 0 : 4;
}

// --- attach-clones ---
enum { LIVE_WORKERS = 128 };

struct clone_worker {
    sem_t release;
};

static void *attach_clones_worker(void *argument) {
    struct clone_worker *self = argument;
    while (sem_wait(&self->release) != 0 && errno == EINTR) {
    }
    sem_destroy(&self->release);
    free(self);
    return NULL;
}

static int run_attach_clones(void) {
    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL)) {
        return 1;
    }
    pthread_attr_t attributes;
    if (pthread_attr_init(&attributes) != 0 ||
        pthread_attr_setdetachstate(&attributes, PTHREAD_CREATE_DETACHED) != 0 ||
        pthread_attr_setstacksize(&attributes, 64 * 1024) != 0) {
        return 2;
    }
    struct clone_worker *workers[LIVE_WORKERS] = {0};
    for (int slot = 0;; slot = (slot + 1) % LIVE_WORKERS) {
        if (workers[slot] != NULL && sem_post(&workers[slot]->release) != 0) {
            return 3;
        }
        workers[slot] = malloc(sizeof(*workers[slot]));
        if (workers[slot] == NULL || sem_init(&workers[slot]->release, 0, 0) != 0) {
            return 4;
        }
        pthread_t thread;
        if (pthread_create(&thread, &attributes, attach_clones_worker, workers[slot]) != 0) {
            return 5;
        }
    }
}

// --- attach-sleepers ---
enum { SLEEPERS = 64 };

static pthread_mutex_t sleepers_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t sleepers_changed = PTHREAD_COND_INITIALIZER;
static int sleepers_sleeping;
static int sleepers_released;

__attribute__((noinline)) static int attach_breakpoint(void) {
    return 23;
}

static void *sleeper(void *unused) {
    (void)unused;
    pthread_mutex_lock(&sleepers_lock);
    sleepers_sleeping += 1;
    pthread_cond_broadcast(&sleepers_changed);
    while (!sleepers_released) {
        pthread_cond_wait(&sleepers_changed, &sleepers_lock);
    }
    pthread_mutex_unlock(&sleepers_lock);
    return (void *)(intptr_t)attach_breakpoint();
}

static int run_attach_sleepers(void) {
    static const char ready[] = "READY\n";
    pthread_t threads[SLEEPERS];
    char release;

    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL)) {
        return 1;
    }
    for (int i = 0; i < SLEEPERS; ++i) {
        if (pthread_create(&threads[i], NULL, sleeper, NULL) != 0) {
            return 2;
        }
    }

    pthread_mutex_lock(&sleepers_lock);
    while (sleepers_sleeping != SLEEPERS) {
        pthread_cond_wait(&sleepers_changed, &sleepers_lock);
    }
    pthread_mutex_unlock(&sleepers_lock);

    if (write(STDOUT_FILENO, ready, sizeof(ready) - 1) != (ssize_t)(sizeof(ready) - 1)) {
        return 3;
    }
    if (read(STDIN_FILENO, &release, 1) != 1) {
        return 4;
    }

    pthread_mutex_lock(&sleepers_lock);
    sleepers_released = 1;
    pthread_cond_broadcast(&sleepers_changed);
    pthread_mutex_unlock(&sleepers_lock);

    for (int i = 0; i < SLEEPERS; ++i) {
        void *result;
        if (pthread_join(threads[i], &result) != 0 || result != (void *)23) {
            return 5;
        }
    }
    return attach_breakpoint();
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "burst") == 0) {
        return run_burst();
    }
    if (strcmp(mode, "exited-leader") == 0) {
        return run_exited_leader(argc);
    }
    if (strcmp(mode, "stress") == 0) {
        return run_stress();
    }
    if (strcmp(mode, "attach-exited-leader") == 0) {
        return run_attach_exited_leader();
    }
    if (strcmp(mode, "attach-leader-exits") == 0) {
        return run_attach_leader_exits();
    }
    if (strcmp(mode, "vfork-threads") == 0) {
        return run_vfork_threads();
    }
    if (strcmp(mode, "attach-clones") == 0) {
        return run_attach_clones();
    }
    if (strcmp(mode, "attach-sleepers") == 0) {
        return run_attach_sleepers();
    }
    return 99;
}
