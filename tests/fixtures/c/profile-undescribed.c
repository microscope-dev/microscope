// A leaf with no symbol and no unwind information, as the vDSO's ChaCha block
// function is, called from a function the compiler describes. Built without
// PIE, so the leaf has the same address in every run.
//
// A symbol with size 0 just before the leaf, such as crt's frame_dummy, would
// cover it, so a sized one sits there instead.

__asm__(".text\n"
        ".p2align 4\n"
        ".globl sized_neighbor\n"
        ".type sized_neighbor, @function\n"
        "sized_neighbor:\n"
        "    ret\n"
        ".size sized_neighbor, .-sized_neighbor\n"
        ".Lundescribed:\n"
        "    push %rbx\n"
        "    mov %rdi, %rbx\n"
        "    lea 1(%rbx), %rax\n"
        "    imul %rbx, %rax\n"
        "    pop %rbx\n"
        "    ret\n");

__attribute__((noinline)) long described_caller(long value) {
    long result;
    __asm__ volatile("call .Lundescribed" : "=a"(result) : "D"(value) : "cc", "memory");
    return result + 1;
}

int main(int argc, char **argv) {
    (void)argv;
    return described_caller(argc) == 3 ? 0 : 1;
}
