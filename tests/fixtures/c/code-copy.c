



#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

enum { COPIED_BYTES = 256 };

static volatile int abort_in_callback;

__attribute__((noinline)) int copy_callback(int value) {
    if (abort_in_callback) {
        abort();
    }
    return value + 1;
}



__attribute__((noinline, aligned(4096))) int copied_twice(int (*callback)(int), int value) {
    return callback(value) * 2;
}

// Maps the page that holds copied_twice from the executable again, elsewhere,
// as V8 remaps its embedded builtins beside its code range.
static void *copy_from_file(long page) {
    uintptr_t code = (uintptr_t)copied_twice;
    FILE *maps = fopen("/proc/self/maps", "r");
    if (maps == NULL) {
        return MAP_FAILED;
    }
    unsigned long start = 0, end = 0, offset = 0;
    int found = 0;
    char line[512];
    while (!found && fgets(line, sizeof line, maps) != NULL) {
        found = sscanf(line, "%lx-%lx %*s %lx", &start, &end, &offset) == 3 && start <= code &&
                code < end;
    }
    fclose(maps);
    int file = open("/proc/self/exe", O_RDONLY);
    if (!found || file < 0) {
        return MAP_FAILED;
    }
    void *copy = mmap(NULL, (size_t)page, PROT_READ | PROT_EXEC, MAP_PRIVATE, file,
                      (off_t)(offset + (code - start)));
    close(file);
    return copy;
}

static void *copy_to_memory(long page) {
    unsigned char *copy =
        mmap(NULL, (size_t)page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (copy == MAP_FAILED) {
        return MAP_FAILED;
    }
    memcpy(copy, (const void *)copied_twice, COPIED_BYTES);
    if (mprotect(copy, (size_t)page, PROT_READ | PROT_EXEC) != 0) {
        return MAP_FAILED;
    }
    return copy;
}

// Arguments: "abort" aborts in the callback; "file" maps the copy from the
// executable instead of copying it into anonymous memory.
int main(int argc, char **argv) {
    int from_file = 0;
    for (int index = 1; index < argc; index++) {
        abort_in_callback |= strcmp(argv[index], "abort") == 0;
        from_file |= strcmp(argv[index], "file") == 0;
    }
    long page = sysconf(_SC_PAGESIZE);
    void *copy = from_file ? copy_from_file(page) : copy_to_memory(page);
    if (copy == MAP_FAILED) {
        return 2;
    }
    int (*copied)(int (*)(int), int) = (int (*)(int (*)(int), int))copy;
    return copied(copy_callback, 20) == 42 ? 0 : 4;
}
