// Records what this CPU does for each case below, for the simulator's
// interpreter tests in src/sim/cpu/oracle.rs. Each case's instruction runs
// once with every register and flag set from the case, on a code page full of
// int3. The int3 it reaches next, or the fault it raises, hands its registers
// to a signal handler. Run through scripts/cpu-oracle.sh.

#define _GNU_SOURCE
#include <asm/prctl.h>
#include <inttypes.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#define CODE 0x10000000UL
#define DATA 0x20000000UL
#define PAGE 0x1000UL
#define AT (CODE + 0x800)

#define SET 0xcd5UL // Every status flag and the direction flag.
#define CONDITIONS "flags=0x202,0x203,0x206,0x242,0x282,0xa02,0xa82,0x2c2,0xed7"

struct entry {
    const uint8_t *start, *end;
    const char *text, *inputs;
};

// Each case assembles into .rodata, and its entry goes in a section the
// linker bounds with __start_cases and __stop_cases.
#define CASE(text, inputs)                                                    \
    __asm__(".pushsection .rodata\n0: " text "\n1:\n2: .asciz \"" text "\"\n" \
            "3: .asciz \"" inputs "\"\n.popsection\n"                         \
            ".pushsection cases,\"aw\"\n.quad 0b, 1b, 2b, 3b\n.popsection\n")

extern const struct entry __start_cases[], __stop_cases[];

static const char *const NAMES[16] = {"rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi",
                                      "r8",  "r9",  "r10", "r11", "r12", "r13", "r14", "r15"};

// Registers a case starts with unless it says otherwise. rbx, rsi, rsp and rbp
// point into the data page so memory forms need no setup.
static const uint64_t BASE[16] = {
    0x8badf00d00c0ffee, 0x0123456789abcdef, 0xfedcba9876543210, DATA + 0x100,
    DATA + 0x800,       DATA + 0x900,       3,                  DATA + 0x200,
    0x0808080808080808, 0x0909090909090909, 0x1010101010101010, 0x1111111111111111,
    0x1212121212121212, 0x1313131313131313, 0x1414141414141414, 0x1515151515151515,
};

uint64_t in_registers[16], in_flags, in_rip = AT;
uint64_t entry_stack[16];

static struct {
    int signal, code;
    uint64_t address, rip, flags, registers[16];
} out;

static sigjmp_buf back;

static const int GREGS[16] = {REG_RAX, REG_RCX, REG_RDX, REG_RBX, REG_RSP, REG_RBP,
                              REG_RSI, REG_RDI, REG_R8,  REG_R9,  REG_R10, REG_R11,
                              REG_R12, REG_R13, REG_R14, REG_R15};

static void handler(int signal, siginfo_t *info, void *context) {
    const greg_t *gregs = ((ucontext_t *)context)->uc_mcontext.gregs;
    out.signal = signal;
    out.code = info->si_code;
    out.address = (uint64_t)info->si_addr;
    out.rip = gregs[REG_RIP];
    out.flags = gregs[REG_EFL];
    for (int i = 0; i < 16; i++) {
        out.registers[i] = gregs[GREGS[i]];
    }

    siglongjmp(back, 1);
}

// Loads every register from in_registers and in_flags and jumps to the case.
// mov and jmp leave the flags popfq set.
void enter(void);
__asm__(".text\nenter:\n"
        "    mov $entry_stack + 64, %rsp\n"
        "    pushq in_flags\n"
        "    popfq\n"
        "    mov in_registers + 0, %rax\n"
        "    mov in_registers + 8, %rcx\n"
        "    mov in_registers + 16, %rdx\n"
        "    mov in_registers + 24, %rbx\n"
        "    mov in_registers + 40, %rbp\n"
        "    mov in_registers + 48, %rsi\n"
        "    mov in_registers + 56, %rdi\n"
        "    mov in_registers + 64, %r8\n"
        "    mov in_registers + 72, %r9\n"
        "    mov in_registers + 80, %r10\n"
        "    mov in_registers + 88, %r11\n"
        "    mov in_registers + 96, %r12\n"
        "    mov in_registers + 104, %r13\n"
        "    mov in_registers + 112, %r14\n"
        "    mov in_registers + 120, %r15\n"
        "    mov in_registers + 32, %rsp\n"
        "    jmp *in_rip\n");

static uint8_t pattern(uint64_t offset) { return (uint8_t)(offset * 29 + 7); }

static _Noreturn void fail(const char *text, const char *why) {
    fprintf(stderr, "%s: %s\n", text, why);
    exit(1);
}

static uint64_t host_fs(void) {
    uint64_t fs;
    if (syscall(SYS_arch_prctl, ARCH_GET_FS, &fs) != 0) {
        fail("arch_prctl", "ARCH_GET_FS failed");
    }
    return fs;
}

static void run(const struct entry *entry, uint64_t flags) {
    size_t length = entry->end - entry->start;
    uint8_t *code = (uint8_t *)CODE, *data = (uint8_t *)DATA;
    mprotect(code, PAGE, PROT_READ | PROT_WRITE);
    memset(code, 0xcc, PAGE);
    memcpy(code + (AT - CODE), entry->start, length);
    mprotect(code, PAGE, PROT_READ | PROT_EXEC);

    for (uint64_t i = 0; i < PAGE; i++) {
        data[i] = pattern(i);
    }

    uint64_t fs = 0;
    memcpy(in_registers, BASE, sizeof BASE);
    in_flags = flags;

    char inputs[512], printed[1024] = "";
    snprintf(inputs, sizeof inputs, "%s", entry->inputs);
    for (char *token = strtok(inputs, " "); token; token = strtok(NULL, " ")) {
        char *value = strchr(token, '=');
        if (!value) {
            fail(entry->text, "an input without a value");
        }
        *value++ = 0;
        if (strcmp(token, "flags") == 0) {
            continue;
        }

        uint64_t number;
        if (strcmp(value, "host") == 0) {
            number = host_fs();
        } else if (strncmp(value, "fs+", 3) == 0) {
            // An offset into the data page from the fs base, which is the
            // host's own and so is never in the data page.
            number = DATA + strtoull(value + 3, NULL, 0) - host_fs();
        } else {
            number = strtoull(value, NULL, 0);
        }

        size_t used = strlen(printed);
        snprintf(printed + used, sizeof printed - used, " %s=%#" PRIx64, token, number);
        if (strcmp(token, "fs") == 0) {
            fs = number;
        } else if (token[0] == 'm') {
            uint64_t address = strtoull(token + 1, NULL, 0);
            if (address < DATA || address + 8 > DATA + PAGE) {
                fail(entry->text, "memory outside the data page");
            }
            memcpy(data + (address - DATA), &number, 8);
        } else {
            int found = -1;
            for (int i = 0; i < 16; i++) {
                if (strcmp(token, NAMES[i]) == 0) {
                    found = i;
                }
            }
            if (found < 0) {
                fail(entry->text, "an unknown input");
            }
            in_registers[found] = number;
        }
    }

    uint8_t before[PAGE];
    memcpy(before, data, PAGE);

    // The case's fs must be the host's, since libc needs it once the case
    // ends, so a case either keeps the host's or names it.
    if (fs != 0 && fs != host_fs()) {
        fail(entry->text, "an fs other than the host's");
    }

    if (sigsetjmp(back, 1) == 0) {
        enter();
    }

    printf("%s |", entry->text);
    for (size_t i = 0; i < length; i++) {
        printf(" %02x", entry->start[i]);
    }
    printf(" |%s flags=%#" PRIx64 " |", printed, flags);

    uint64_t landed = out.rip - 1;
    int system_call = length == 2 && entry->start[0] == 0x0f && entry->start[1] == 0x05;
    if (system_call) {
        // rax is the kernel's answer, which the interpreter leaves to the
        // simulated kernel.
        printf(" syscall");
        out.rip = landed;
        out.registers[0] = in_registers[0];
    } else if (out.signal == SIGTRAP && out.code == SI_KERNEL && landed == AT) {
        printf(" breakpoint");
    } else if (out.signal == SIGTRAP && out.code == SI_KERNEL) {
        if (landed >= AT && landed < AT + length) {
            fail(entry->text, "landed inside its own instruction");
        }
        printf(" completed");
        out.rip = landed;
    } else {
        if (out.rip != AT || memcmp(out.registers, in_registers, sizeof in_registers) != 0 ||
            memcmp(before, data, PAGE) != 0) {
            fail(entry->text, "a fault changed the registers or memory");
        }
        printf(" fault=%d/%d/%#" PRIx64 "\n", out.signal, out.code, out.address);
        return;
    }

    printf(" rip=%#" PRIx64 " flags=%#" PRIx64, out.rip, out.flags & SET);
    for (int i = 0; i < 16; i++) {
        if (out.registers[i] != in_registers[i]) {
            printf(" %s=%#" PRIx64, NAMES[i], out.registers[i]);
        }
    }
    for (uint64_t at = 0; at < PAGE; at += 8) {
        if (memcmp(before + at, data + at, 8) != 0) {
            uint64_t word;
            memcpy(&word, data + at, 8);
            printf(" m%#" PRIx64 "=%#" PRIx64, DATA + at, word);
        }
    }
    printf("\n");
}

// The cases, as instruction and inputs. Inputs name registers, fs, 8-byte
// memory words in the data page as m<address>, and the flags to run with;
// without flags, a case runs with the status and direction flags all clear,
// then all set.
// Branch targets are relative to the instruction.

CASE("add %ecx,%edx", "rcx=1 rdx=0xdeadbeef7fffffff");
CASE("add %ecx,%edx", "rcx=0xffffffff rdx=0xffffffff00000001");
CASE("add %ecx,(%rbx)", "rcx=0x0f m0x20000100=0x111111110000000f");
CASE("add %rcx,%rdx", "rcx=1 rdx=0xffffffffffffffff");
CASE("add %rcx,(%rbx)", "rcx=1 m0x20000100=0x7fffffffffffffff");
CASE("add (%rbx),%edx", "rdx=0x123400000001 m0x20000100=0x55555555ffffffff");
CASE("add (%rbx),%rdx", "rdx=0x8000000000000000 m0x20000100=0x8000000000000000");
CASE("add $0x12345678,%rax", "rax=0xffffffffedcba988");
CASE("add $-0x12345678,%rax", "rax=0x12345678");
CASE("or %cl,(%rbx)", "rcx=0x80");
CASE("or %ah,%dl", "rax=0x8100 rdx=0x0101010101010100");
CASE("or %sil,%dl", "rsi=0x80 rdx=0");
CASE("or %rcx,%rdx", "rcx=0 rdx=0");
CASE("or %rcx,%rdx", "");
CASE("and (%rbx),%rdx", "m0x20000100=0xf0f0f0f0f0f0f0f0");
CASE("and $0x0f,%al", "rax=0x123456789abcdef0");
CASE("sub %ecx,%edx", "rcx=2 rdx=0xaaaaaaaa00000001");
CASE("sub %ecx,%edx", "rcx=1 rdx=0x80000000");
CASE("sub %rcx,%rdx", "rcx=1 rdx=0x8000000000000000");
CASE("sub %rcx,(%rbx)", "rcx=0x10 m0x20000100=0x10");
CASE("xor %eax,%eax", "");
CASE("xor %ecx,%edx", "rcx=0x80000000 rdx=0xffffffff00000000");
CASE("xor %rcx,(%rbx)", "rcx=0x00ff00ff00ff00ff");
CASE("xor (%rbx),%rdx", "m0x20000100=0xfedcba9876543210");
CASE("cmp %rcx,%rdx", "rcx=5 rdx=5");
CASE("cmp %rcx,%rdx", "rcx=1 rdx=0xffffffffffffffff");
CASE("cmp %rcx,%rdx", "rcx=0x8000000000000000 rdx=1");
CASE("cmp (%rbx),%rdx", "rdx=0x10 m0x20000100=0x11");
CASE("cmp $0x80,%al", "rax=0x7f");
CASE("cmp $0x80,%al", "rax=0x80");
CASE("push %rbp", "");
CASE("push %r12", "");
CASE("pop %rbx", "m0x20000800=0x1122334455667788");
CASE("pop %r13", "");
CASE("pop %rsp", "m0x20000800=0x20000400");
CASE("movslq (%rbx),%rdx", "m0x20000100=0x0123456780000000");
CASE("movslq %ecx,%rdx", "rcx=0xffffffff7fffffff");
CASE("imul $0x1234,%cx,%dx", "rcx=0x10 rdx=0x5555555555555555");
CASE("imul $0x1234,%cx,%dx", "rcx=0x1000");
CASE("imul $0x12345678,%rcx,%rdx", "rcx=0x100");
CASE("imul $0x12345678,%rcx,%rdx", "rcx=0x0100000000000000");
CASE("imul $-3,%ecx,%edx", "rcx=0x55555555");
CASE("imul $-3,%ecx,%edx", "rcx=7");
CASE("imul $7,(%rbx),%rdx", "m0x20000100=0xfffffffffffffffe");
CASE("imul $7,(%rbx),%rdx", "m0x20000100=0x2000000000000000");
CASE("jb .+0x10", CONDITIONS);
CASE("jae .+0x10", CONDITIONS);
CASE("je .+0x10", CONDITIONS);
CASE("jne .-0x40", CONDITIONS);
CASE("jbe .+0x10", CONDITIONS);
CASE("ja .+0x10", CONDITIONS);
CASE("js .+0x10", CONDITIONS);
CASE("jns .+0x10", CONDITIONS);
CASE("jl .+0x10", CONDITIONS);
CASE("jge .+0x10", CONDITIONS);
CASE("jle .+0x10", CONDITIONS);
CASE("jg .+0x10", CONDITIONS);
CASE("jb .+0x200", CONDITIONS);
CASE("jae .+0x200", CONDITIONS);
CASE("je .-0x200", CONDITIONS);
CASE("jne .+0x200", CONDITIONS);
CASE("jbe .+0x200", CONDITIONS);
CASE("ja .+0x200", CONDITIONS);
CASE("jg .+0x200", CONDITIONS);
CASE("addb $0x7f,(%rbx)", "m0x20000100=0x01");
CASE("add $1,%ah", "rax=0xff00");
CASE("orb $0x80,(%rbx)", "m0x20000100=0");
CASE("and $0xf0,%dl", "");
CASE("cmpb $0x41,(%rbx)", "m0x20000100=0x41");
CASE("cmpb $0x41,(%rbx)", "m0x20000100=0x40");
CASE("add $0x12345678,%rdx", "rdx=0x7fffffffedcba988");
CASE("addq $-0x10000000,(%rbx)", "m0x20000100=0x0fffffff");
CASE("add $-1,%edx", "rdx=0x100000000");
CASE("add $-1,%edx", "rdx=0x1");
CASE("add $0x7f,%rdx", "rdx=0x7fffffffffffff81");
CASE("adc $1,%rdx", "rdx=0xffffffffffffffff");
CASE("adc $1,%rdx", "rdx=0x7ffffffffffffffe");
CASE("sbb $0,%rdx", "rdx=0");
CASE("sbb $0,%rdx", "rdx=0x8000000000000000");
CASE("and $-16,%edx", "");
CASE("and $-16,%rsp", "rsp=0x2000080f");
CASE("sub $1,%edx", "rdx=0xffffffff00000000");
CASE("sub $1,%edx", "rdx=0x80000000");
CASE("subq $1,(%rbx)", "m0x20000100=0x10");
CASE("cmp $-1,%edx", "rdx=0xffffffff");
CASE("cmp $-1,%edx", "rdx=0");
CASE("cmpq $0,(%rbx)", "m0x20000100=0");
CASE("cmpq $0,(%rbx)", "m0x20000100=0x8000000000000000");
CASE("test %al,%al", "rax=0");
CASE("test %ah,%cl", "rax=0x8000 rcx=0x81");
CASE("test %ecx,%edx", "rcx=0x80000000 rdx=0xffffffff80000000");
CASE("test %rcx,%rdx", "rcx=0x0f rdx=0xf0");
CASE("xchg %rcx,(%rbx)", "");
CASE("xchg %rcx,%rdx", "");
CASE("mov %cl,(%rbx)", "");
CASE("mov %ah,%dl", "");
CASE("mov %sil,(%rbx)", "rsi=0x5a");
CASE("mov %cx,(%rbx)", "");
CASE("mov %cx,%dx", "");
CASE("mov %ecx,%edx", "");
CASE("mov %ecx,(%rbx)", "");
CASE("mov %rcx,(%rbx)", "");
CASE("mov %rcx,%rdx", "");
CASE("mov %rcx,0x10(%rbx,%rsi,8)", "");
CASE("mov %rcx,-0x20(%rbp)", "");
CASE("mov %rdx,%fs:(%rcx)", "fs=host rcx=fs+0x300");
CASE("mov (%rbx),%cl", "");
CASE("mov (%rbx),%ah", "");
CASE("mov (%rbx),%edx", "");
CASE("mov (%rbx),%rdx", "");
CASE("mov 0x28(%rbx,%rsi,4),%rdx", "");
CASE("mov -0x8(,%rsi,8),%rdx", "rsi=0x04000001");
CASE("mov 0x10(%rip),%rdx", "");
CASE("mov %fs:(%rcx),%rdx", "fs=host rcx=fs+0x40");
CASE("lea 0x10(%rbx,%rcx,4),%edx", "rcx=0x4000000000000001");
CASE("lea -0x8(%rbx,%rcx,8),%rdx", "rcx=-2");
CASE("lea 0x100(%rip),%rdx", "");
CASE(".byte 0x66, 0x90", "");
CASE("nop", "");
CASE("cltq", "rax=0x1234567880000000");
CASE("cltq", "rax=0xffffffff7fffffff");
CASE("rep movsb", "rcx=5 rsi=0x20000100 rdi=0x20000204");
CASE("rep movsb", "rcx=0 rsi=0x20000100");
CASE("rep stosb", "rcx=9");
CASE("test $0x80,%al", "rax=0x80");
CASE("test $0x80,%al", "rax=0x7f");
CASE("mov $0x12,%ah", "");
CASE("mov $0x12,%r9b", "");
CASE("mov $0x89abcdef,%edx", "");
CASE("movabs $0x123456789abcdef0,%rdx", "");
CASE("shl $0,%edx", "");
CASE(".byte 0xc1, 0xe2, 0x01 # shl $1,%edx", "rdx=0x80000001");
CASE(".byte 0xc1, 0xe2, 0x01 # shl $1,%edx", "rdx=0x40000000");
CASE("shl $4,%edx", "");
CASE("shl $31,%edx", "rdx=3");
CASE("shl $32,%edx", "");
CASE("shl $33,%edx", "rdx=0xc0000000");
CASE("shl $0,%rdx", "");
CASE(".byte 0x48, 0xc1, 0xe2, 0x01 # shl $1,%rdx", "rdx=0x4000000000000000");
CASE("shl $4,%rdx", "");
CASE("shl $63,%rdx", "rdx=3");
CASE("shl $64,%rdx", "");
CASE("shl $65,%rdx", "rdx=0x8000000000000001");
CASE("shlq $8,(%rbx)", "");
CASE("shr $0,%edx", "");
CASE(".byte 0xc1, 0xea, 0x01 # shr $1,%edx", "rdx=0x80000001");
CASE("shr $4,%edx", "");
CASE("shr $31,%edx", "rdx=0xc0000000");
CASE("shr $32,%edx", "");
CASE("shr $33,%edx", "rdx=3");
CASE("shr $0,%rdx", "");
CASE(".byte 0x48, 0xc1, 0xea, 0x01 # shr $1,%rdx", "rdx=0x8000000000000001");
CASE("shr $4,%rdx", "");
CASE("shr $63,%rdx", "rdx=0xc000000000000000");
CASE("shr $64,%rdx", "");
CASE("shr $65,%rdx", "rdx=3");
CASE("shr %rdx", "rdx=0x8000000000000001");
CASE("shr %rdx", "rdx=2");
CASE("ret", "m0x20000800=0x10000900");
CASE("movb $0x5a,(%rbx)", "");
CASE("movw $0x1234,(%rbx)", "");
CASE("movl $0x89abcdef,(%rbx)", "");
CASE("movq $-2,(%rbx)", "");
CASE("mov $-2,%rdx", "");
CASE("leave", "m0x20000900=0x20000a00");
CASE("int3", "");
CASE("call .+0x100", "");
CASE("call .-0x100", "");
CASE("call *%rcx", "rcx=0x10000900");
CASE("call *0x8(%rbx)", "m0x20000108=0x10000700");
CASE("call *%rsp", "rsp=0x10000900");
CASE("jmp .+0x200", "");
CASE("jmp .-0x20", "");
CASE("testb $1,(%rbx)", "m0x20000100=1");
CASE("testb $1,(%rbx)", "m0x20000100=2");
CASE("test $1,%dl", "");
CASE("neg %edx", "rdx=0xffffffff00000000");
CASE("neg %edx", "rdx=0x80000000");
CASE("neg %edx", "rdx=1");
CASE("negq (%rbx)", "m0x20000100=0x8000000000000000");
CASE("negq (%rbx)", "m0x20000100=0x10");
CASE("mul %rcx", "rax=0x100000000 rcx=0x100000000");
CASE("mul %rcx", "rax=0x10 rcx=0x10");
CASE("mulq (%rbx)", "rax=0xffffffffffffffff m0x20000100=0xffffffffffffffff");
CASE("div %rcx", "rax=0x23 rdx=0 rcx=0x10");
CASE("div %rcx", "rax=0 rdx=1 rcx=0x10");
CASE("div %rcx", "rax=0 rdx=1 rcx=1");
CASE("div %rcx", "rcx=0");
CASE("divq (%rbx)", "rax=0xffffffffffffffff rdx=0x7 m0x20000100=0xffffffffffffffff");
CASE("inc %rdx", "rdx=0xffffffffffffffff");
CASE("inc %rdx", "rdx=0x7fffffffffffffff");
CASE("incq (%rbx)", "m0x20000100=0x0f");
CASE("dec %rdx", "rdx=0");
CASE("dec %rdx", "rdx=0x8000000000000000");
CASE("decq (%rbx)", "m0x20000100=1");
CASE("syscall", "rax=0xffffffffffffffff");
CASE("nopw 0x0(%rax,%rax,1)", "rax=0x30000000");
CASE("nopl 0x0(%rax)", "rax=0x30000000");
CASE("cmovb (%rbx),%rdx", CONDITIONS);
CASE("cmovae %rcx,%rdx", CONDITIONS);
CASE("cmove %ecx,%edx", CONDITIONS);
CASE("cmove (%rbx),%rdx", CONDITIONS);
CASE("cmovne %ecx,%edx", CONDITIONS);
CASE("cmovne %rcx,%rdx", CONDITIONS);
CASE("cmova %rcx,%rdx", CONDITIONS);
CASE("jg .+0x10", "flags=0xa42,0x2c2,0xac2");
CASE("setb %dl", CONDITIONS);
CASE("setae (%rbx)", CONDITIONS);
CASE("sete %ah", CONDITIONS);
CASE("setne %sil", CONDITIONS);
CASE("seta %dl", CONDITIONS);
CASE("setle %dl", CONDITIONS);
CASE("shld $4,%rcx,%rdx", "");
CASE("shld $0,%rcx,%rdx", "");
CASE("shld $1,%rcx,%rdx", "rcx=0x8000000000000000 rdx=0x4000000000000000");
CASE("shld $63,%rcx,%rdx", "");
CASE("shld $64,%rcx,%rdx", "");
CASE("shld $8,%rcx,(%rbx)", "");
CASE("imul %ecx,%edx", "rcx=0x10000 rdx=0x10000");
CASE("imul %ecx,%edx", "rcx=-2 rdx=3");
CASE("imul (%rbx),%rdx", "rdx=0x100000000 m0x20000100=0x80000000");
CASE("imul (%rbx),%rdx", "rdx=-4 m0x20000100=0x10");
CASE("movzbl (%rbx),%edx", "m0x20000100=0x80");
CASE("movzbl %ah,%edx", "");
CASE("movzwl %cx,%edx", "rcx=0xffff8000");
CASE("movsbl %cl,%edx", "rcx=0x80");
CASE("movsbl %cl,%edx", "rcx=0x7f");
CASE("movsbq (%rbx),%rdx", "m0x20000100=0xff");
CASE("xadd %ecx,%edx", "rcx=1 rdx=0xffffffffffffffff");
CASE("lock xadd %ecx,(%rbx)", "rcx=0x7fffffff m0x20000100=1");
CASE("lock xadd %rcx,(%rbx)", "rcx=-1 m0x20000100=1");
CASE("xadd %rcx,%rcx", "rcx=0x4000000000000000");
CASE("mov (%rbx),%rdx", "rbx=0x30000000");
CASE("push %rbp", "rsp=0x20000000");
CASE("movq $1,(%rbx)", "rbx=0x10000000");
CASE("mov %rcx,0x100(%rip)", "");
CASE("cmove (%rbx),%rdx", "rbx=0x30000000 flags=0x202");
CASE("pop %rbx", "rsp=0x20001000");

int main(void) {
    int protection = PROT_READ | PROT_WRITE;
    int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE;
    if (mmap((void *)CODE, PAGE, protection, flags, -1, 0) != (void *)CODE ||
        mmap((void *)DATA, PAGE, protection, flags, -1, 0) != (void *)DATA) {
        fail("mmap", "the code or data page is taken");
    }

    // The signal frame goes on its own stack, not on the case's rsp.
    static uint8_t alternate[64 * 1024];
    stack_t stack = {.ss_sp = alternate, .ss_size = sizeof alternate};
    struct sigaction action = {.sa_sigaction = handler, .sa_flags = SA_SIGINFO | SA_ONSTACK};
    sigaltstack(&stack, NULL);
    for (int signal = 1; signal < 32; signal++) {
        sigaction(signal, &action, NULL);
    }

    printf("base");
    for (int i = 0; i < 16; i++) {
        printf(" %s=%#" PRIx64, NAMES[i], BASE[i]);
    }
    printf("\n");

    for (const struct entry *entry = __start_cases; entry < __stop_cases; entry++) {
        const char *listed = strstr(entry->inputs, "flags=");
        if (!listed) {
            run(entry, 0x202);
            run(entry, 0x202 | SET);
            continue;
        }

        for (const char *at = listed + 6; *at && *at != ' ';) {
            char *end;
            run(entry, strtoull(at, &end, 0));
            at = *end == ',' ? end + 1 : end;
        }
    }
    return 0;
}
