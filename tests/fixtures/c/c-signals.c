#define _GNU_SOURCE
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t usr1_handled;
static volatile sig_atomic_t trap_handled;
static volatile sig_atomic_t altstack_handled;
static volatile sig_atomic_t policy_handled;

static void handle_usr1(int sig) {
    (void)sig;
    usr1_handled = 1;
}

static void handle_trap(int sig) {
    (void)sig;
    trap_handled = 1;
}

__attribute__((noinline)) static void signal_point(void) {
    raise(SIGUSR1);
    raise(SIGTRAP);
}

__attribute__((noinline)) void handle_altstack_usr1(int sig) {
    (void)sig;
    altstack_handled = 1;
}

__attribute__((noinline)) void deliver(void) {
    raise(SIGUSR1);
}

static void policy_handler(int sig) {
    if (sig == SIGUSR1) {
        policy_handled |= 1;
    } else if (sig == SIGALRM) {
        policy_handled |= 2;
    } else if (sig == SIGURG) {
        policy_handled |= 4;
    } else if (sig == SIGCHLD) {
        policy_handled |= 8;
    } else if (sig == SIGWINCH) {
        policy_handled |= 16;
    } else if (sig == SIGRTMIN + 1) {
        policy_handled |= 32;
    }
}

static int run_policy(void) {
    int list[] = {SIGUSR1, SIGALRM, SIGURG, SIGCHLD, SIGWINCH, SIGRTMIN + 1};
    struct sigaction action = {.sa_handler = policy_handler};
    sigset_t unblocked;
    sigemptyset(&action.sa_mask);
    sigemptyset(&unblocked);
    for (size_t i = 0; i < sizeof list / sizeof list[0]; ++i) {
        if (sigaction(list[i], &action, NULL) != 0 || sigaddset(&unblocked, list[i]) != 0) {
            return 100;
        }
    }
    if (sigprocmask(SIG_UNBLOCK, &unblocked, NULL) != 0) {
        return 100;
    }
    raise(SIGUSR1);
    raise(SIGALRM);
    raise(SIGURG);
    pid_t child = fork();
    if (child == 0) {
        _exit(0);
    }
    if (child < 0 || waitpid(child, NULL, 0) != child) {
        return 101;
    }
    raise(SIGWINCH);
    raise(SIGRTMIN + 1);
    return policy_handled;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "program-trap") == 0) {
        puts("before");
        __asm__ volatile("int3");
        puts("after");
        return 0;
    }
    if (strcmp(mode, "job-control") == 0) {
        return raise(SIGSTOP) == 0 ? 0 : 2;
    }
    if (strcmp(mode, "signals") == 0) {
        struct sigaction usr1 = {.sa_handler = handle_usr1};
        struct sigaction trap = {.sa_handler = handle_trap};
        sigemptyset(&usr1.sa_mask);
        sigemptyset(&trap.sa_mask);
        if (sigaction(SIGUSR1, &usr1, NULL) != 0 || sigaction(SIGTRAP, &trap, NULL) != 0) {
            return 2;
        }
        signal_point();
        return usr1_handled && trap_handled ? 0 : 42;
    }
    if (strcmp(mode, "altstack") == 0) {
        stack_t alternate = {
            .ss_sp = malloc(SIGSTKSZ),
            .ss_size = SIGSTKSZ,
        };
        if (alternate.ss_sp == NULL || sigaltstack(&alternate, NULL) != 0) {
            return 1;
        }
        struct sigaction action = {.sa_handler = handle_altstack_usr1, .sa_flags = SA_ONSTACK};
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGUSR1, &action, NULL) != 0) {
            return 2;
        }
        deliver();
        return altstack_handled == 1 ? 0 : 3;
    }
    if (strcmp(mode, "policy") == 0) {
        return run_policy();
    }
    return 99;
}
