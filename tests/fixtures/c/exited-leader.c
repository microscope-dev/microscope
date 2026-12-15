#include <pthread.h>
#include <sched.h>

static volatile int stop;

static void *worker(void *unused) {
    (void)unused;
    while (!stop) {
        sched_yield();
    }
    return NULL;
}



int main(int argc, char **argv) {
    (void)argv;
    pthread_t thread;

    if (pthread_create(&thread, NULL, worker, NULL) != 0) {
        return 2;
    }
    if (argc > 1) {
        stop = 1;
    }
    pthread_exit(NULL);
}
