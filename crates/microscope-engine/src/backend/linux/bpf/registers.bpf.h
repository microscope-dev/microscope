// The registers a sampled thread had in its own code when it was interrupted, wherever
// the interrupt landed.
//
// An NMI can land while the kernel is still saving them. Each register is then read from
// where it is: `pt_regs` once it is saved, and the processor until then.
#pragma once

#include <bpf/bpf_core_read.h>

#include "records.h"

#define USER_REGS 17
#define USER_BP 6
#define USER_SP 7
#define USER_IP 16

#define KERNEL_ADDRESS (1ULL << 63)
#define FLAG_INTERRUPTS (1ULL << 9)

// Set where precise events record their registers with the instruction they tag, so both are
// of one moment: Intel from Ice Lake on. Others report the registers of the interrupt, with
// the instruction's address in place of the interrupted one.
const volatile u32 REGISTERS_AT_INSTRUCTION = 0;

struct pt_regs___saved {
	unsigned long r15, r14, r13, r12, bp, bx, r11, r10, r9, r8;
	unsigned long ax, cx, dx, si, di, orig_ax, ip, cs, flags, sp, ss;
};

#define SAVED_WORDS (sizeof(struct pt_regs___saved) / 8)
#define SAVED_IP 16
#define SAVED_SP 19

enum interrupted {
	// In its own code.
	INTERRUPTED_USER = 0,
	// In the kernel, with every register known.
	INTERRUPTED_KERNEL = 1,
	// In the kernel, before it had saved where the thread's stack is.
	INTERRUPTED_ENTERING = 2,
};

struct user_regs {
	u64 dwarf[USER_REGS];
	u64 saved[SAVED_WORDS];
	u64 saved_at;
	u32 where;
	u32 pad;
};

#define LIVE_REGS(out, regs)                                                          \
	do {                                                                          \
		(out)[0] = (regs)->rax;                                               \
		(out)[1] = (regs)->rdx;                                               \
		(out)[2] = (regs)->rcx;                                               \
		(out)[3] = (regs)->rbx;                                               \
		(out)[4] = (regs)->rsi;                                               \
		(out)[5] = (regs)->rdi;                                               \
		(out)[6] = (regs)->rbp;                                               \
		(out)[7] = (regs)->rsp;                                               \
		(out)[8] = (regs)->r8;                                                \
		(out)[9] = (regs)->r9;                                                \
		(out)[10] = (regs)->r10;                                              \
		(out)[11] = (regs)->r11;                                              \
		(out)[12] = (regs)->r12;                                              \
		(out)[13] = (regs)->r13;                                              \
		(out)[14] = (regs)->r14;                                              \
		(out)[15] = (regs)->r15;                                              \
		(out)[16] = (regs)->rip;                                              \
	} while (0)

#define SAVED_REG(dwarf_number, word)                                                 \
	do {                                                                          \
		if ((word) * 8 >= unsaved)                                            \
			user->dwarf[dwarf_number] = user->saved[word];                \
	} while (0)

static __always_inline void interrupted_regs(struct bpf_perf_event_data *ctx,
					     struct user_regs *user)
{
	u64 sp = ctx->regs.rsp, flags = ctx->regs.eflags;
	LIVE_REGS(user->dwarf, &ctx->regs);
	struct pt_regs___saved *regs = (void *)bpf_task_pt_regs(bpf_get_current_task_btf());
	int saved = regs && !bpf_probe_read_kernel(user->saved, sizeof(user->saved), regs);
	user->where = INTERRUPTED_USER;
	if (!(sp & KERNEL_ADDRESS)) {
		// User code cannot disable interrupts, so this is the first or last few
		// instructions of a system call, before the kernel moves to its own stack.
		// `syscall` puts the return address in `rcx` and the flags in `r11`.
		if (!(flags & FLAG_INTERRUPTS) && (ctx->regs.r11 & FLAG_INTERRUPTS)) {
			user->dwarf[USER_IP] = ctx->regs.rcx;
			user->where = INTERRUPTED_KERNEL;
			return;
		}
		// The interrupt left the address it came from in `pt_regs`. `bpf_get_stack`
		// has it too, but cuts perf's own call chain to the size of the buffer.
		if (!REGISTERS_AT_INSTRUCTION && saved && user->saved[SAVED_SP] == sp)
			user->dwarf[USER_IP] = user->saved[SAVED_IP];
		return;
	}

	user->where = INTERRUPTED_KERNEL;
	if (!saved) {
		user->where = INTERRUPTED_ENTERING;
		return;
	}

	// How much of the end of `pt_regs` is not pushed yet, or is popped already.
	// The verifier allows no arithmetic on a kernel pointer, but forgets it is one here.
	*(volatile u64 *)&user->saved_at = (u64)regs;
	u64 depth = sp - *(volatile u64 *)&user->saved_at, unsaved = 0;
	if (depth && depth <= sizeof(user->saved))
		unsaved = depth;
	user->dwarf[USER_IP] = ctx->regs.rcx;
	SAVED_REG(0, 10);
	SAVED_REG(1, 12);
	SAVED_REG(2, 11);
	SAVED_REG(3, 5);
	SAVED_REG(4, 13);
	SAVED_REG(5, 14);
	SAVED_REG(6, 4);
	SAVED_REG(7, SAVED_SP);
	SAVED_REG(8, 9);
	SAVED_REG(9, 8);
	SAVED_REG(10, 7);
	SAVED_REG(11, 6);
	SAVED_REG(12, 3);
	SAVED_REG(13, 2);
	SAVED_REG(14, 1);
	SAVED_REG(15, 0);
	SAVED_REG(16, SAVED_IP);
	if (user->dwarf[USER_SP] & KERNEL_ADDRESS)
		user->where = INTERRUPTED_ENTERING;
}
