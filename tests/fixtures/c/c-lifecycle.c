#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

enum { ORPHAN_CHILDREN = 8 };

volatile int work_done;
volatile int child_ran;
volatile sig_atomic_t attach_fork_continued;

__attribute__((noinline)) int after_mapping(void) {
    return 7;
}

__attribute__((noinline)) int vfork_child_work(int code) {
    return code;
}

__attribute__((noinline)) void shared_work(void) {
    work_done += 1;
}

void attach_restart_wait(void);

__asm__(".text\n"
        ".globl attach_restart_wait\n"
        ".type attach_restart_wait, @function\n"
        "attach_restart_wait:\n"
        "    movl $34, %eax\n"
        "    syscall\n"
        "attach_restart_jump:\n"
        "    jmp *%rax\n"
        ".size attach_restart_wait, . - attach_restart_wait\n");

static void on_attach_fork_continue(int sig) {
    (void)sig;
    attach_fork_continued = 1;
}

__attribute__((noinline)) int attach_fork_child_work(void) {
    child_ran += 1;
    return child_ran == 1 ? 7 : 8;
}

static int run_vfork(void) {
    int status = 0;
    pid_t child = vfork();
    if (child == 0) {
        _exit(vfork_child_work(7));
    }
    if (child < 0 || waitpid(child, &status, 0) != child) {
        return 1;
    }
    int exit_code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    vfork_child_work(exit_code);
    int spawned = system("true");
    return WIFEXITED(spawned) && WEXITSTATUS(spawned) == 0 ? 0 : 2;
}

static int run_fork_orphans(int argc, char **argv) {
    if (argc != 3) {
        return 1;
    }
    for (int n = 0; n < ORPHAN_CHILDREN; n++) {
        pid_t child = fork();
        if (child < 0) {
            return 2;
        }
        if (child == 0) {
            shared_work();
            char path[4096];
            snprintf(path, sizeof(path), "%s/%d", argv[2], n);
            _exit(open(path, O_CREAT | O_WRONLY, 0600) < 0 ? 3 : 0);
        }
    }
    return 0;
}

static int run_attach_restart(void) {
    static const char ready[] = "READY\n";
    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL)) {
        return 1;
    }
    if (write(STDOUT_FILENO, ready, sizeof(ready) - 1) != (ssize_t)(sizeof(ready) - 1)) {
        return 2;
    }
    attach_restart_wait();
    return 3;
}

static int run_attach_fork(void) {
    static const char ready[] = "READY\n";
    char release;
    struct sigaction action = {.sa_handler = on_attach_fork_continue};
    sigemptyset(&action.sa_mask);

    if ((prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) == -1 && errno != EINVAL) ||
        sigaction(SIGCONT, &action, NULL) == -1) {
        return 1;
    }
    if (write(STDOUT_FILENO, ready, sizeof(ready) - 1) != (ssize_t)(sizeof(ready) - 1)) {
        return 2;
    }
    if (read(STDIN_FILENO, &release, 1) != 1) {
        return 3;
    }
    pid_t child = fork();
    if (child < 0) {
        return 4;
    }
    if (child == 0) {
        _exit(attach_fork_child_work() + (attach_fork_continued ? 10 : 0));
    }
    int status;
    if (waitpid(child, &status, 0) != child || read(STDIN_FILENO, &release, 1) != 1) {
        return 5;
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : 6;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "memfd-exec") == 0) {
        int fd = memfd_create("jit", 0);
        if (fd < 0 || ftruncate(fd, 4096) != 0) {
            return 2;
        }
        void *code = mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
        if (code == MAP_FAILED) {
            return 3;
        }
        return after_mapping() == 7 ? 0 : 4;
    }
    if (strcmp(mode, "vfork") == 0) {
        return run_vfork();
    }
    if (strcmp(mode, "fork-orphans") == 0) {
        return run_fork_orphans(argc, argv);
    }
    if (strcmp(mode, "attach-restart") == 0) {
        return run_attach_restart();
    }
    if (strcmp(mode, "attach-fork") == 0) {
        return run_attach_fork();
    }
    return 99;
}
