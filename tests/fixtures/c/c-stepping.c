#define _GNU_SOURCE
#include <stddef.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

// --- null-call ---
typedef void (*callback_fn)(void);
volatile callback_fn null_callback = NULL;

// --- step-over-libc ---
volatile long step_sink;

__attribute__((noinline)) static void call_libc(void) {
    step_sink = (long)getpid();
    step_sink += 1;
}

// --- orphan-frames ---
static volatile long fiber_total;
static volatile long canary[2] = {7, 7};

__attribute__((noreturn)) static void exit_now(long status) {
    __asm__ volatile("syscall" : : "a"((long)SYS_exit_group), "D"(status) : "rcx", "r11", "memory");
    __builtin_unreachable();
}

__attribute__((noinline, noreturn, used)) void fiber_main(void) {
    fiber_total = 1; // FIBER_FIRST
    fiber_total += 2; // FIBER_SECOND
    fiber_total += 3; // FIBER_THIRD
    exit_now(fiber_total == 6 ? 0 : 1); // FIBER_EXIT
}

__attribute__((noreturn)) static void start_fiber(void) {
    long page = sysconf(_SC_PAGESIZE);
    char *stack = mmap(NULL, 3 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (stack == MAP_FAILED) {
        exit_now(2);
    }

    munmap(stack + 2 * page, page);
    char *top = stack + 2 * page;
    __asm__ volatile("mov %0, %%rsp\n\tjmp fiber_main" : : "r"(top) : "memory");
    __builtin_unreachable();
}

__attribute__((noinline, noreturn)) static void smash(void) {
    void **frame = __builtin_frame_address(0); // FRAME_ADDRESS
    frame[1] = (void *)&canary[1]; // OVERWRITE_RETURN
    long seen = canary[1]; // READ_CANARY
    exit_now(seen == 7 && canary[0] == 7 ? 0 : 1); // CHECK_CANARY
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "null-call") == 0) {
        null_callback();
        return 0;
    }
    if (strcmp(mode, "step-over-libc") == 0) {
        call_libc();
        return step_sink > 0 ? 0 : 1;
    }
    if (strcmp(mode, "orphan-fiber") == 0) {
        start_fiber();
    }
    if (strcmp(mode, "orphan-smash") == 0) {
        smash();
    }
    return 99;
}
