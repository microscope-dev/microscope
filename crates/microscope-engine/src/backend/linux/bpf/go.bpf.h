// Reads which stacks a Go thread runs on, shared by `sampler.bpf.c` and `syscalls.bpf.c`.
//
// Go moves between a goroutine's stack and the thread's own (`g0`) to run its scheduler,
// allocator, and C. When the thread is off its goroutine's stack, this copies that stack
// too, so the unwinder can go on to it.
#pragma once

#include "copy_stack.bpf.h"
#include "records.h"

#define GO_VDSO_FRAME 128

struct go_stack {
	struct go_stack_record header;
	struct stack_bytes stack;
};

struct thread_struct___go {
	unsigned long fsbase;
} __attribute__((preserve_access_index));

struct task_struct___go {
	struct thread_struct___go thread;
} __attribute__((preserve_access_index));

static __always_inline int go_word(u64 address, u64 *word)
{
	return bpf_probe_read_user(word, sizeof(*word), (const void *)address);
}

static __always_inline int go_tls_g(const struct go_layout *layout, u64 *g)
{
	if (layout->tls_place != GO_TLS_OFFSET && layout->tls_place != GO_TLS_SLOT)
		return -1;
	struct task_struct___go *task = (void *)bpf_get_current_task_btf();
	u64 fsbase = 0;
	if (bpf_core_read(&fsbase, sizeof(fsbase), &task->thread.fsbase) || !fsbase)
		return -1;
	s64 offset = layout->tls_offset;
	if (layout->tls_place == GO_TLS_SLOT &&
	    bpf_probe_read_user(&offset, sizeof(offset), (const void *)layout->tls_slot))
		return -1;
	return go_word(fsbase + offset, g);
}

// Fills the record's fields after its header. `sp` is the thread's stack pointer.
static __noinline int go_stacks(const struct go_layout *layout, struct go_stack *out, u64 sp,
				u32 limit)
{
	if (!layout || !out)
		return 0;
	struct go_stack_record *go = &out->header;
	__builtin_memset((u8 *)go + sizeof(go->header), 0, sizeof(*go) - sizeof(go->header));

	u64 m = 0;
	if (go_tls_g(layout, &go->g))
		return 0;
	if (!go->g) {
		go->read = 1;
		return 0;
	}
	if (go_word(go->g + layout->g_m, &m) || !m || go_word(m + layout->m_g0, &go->g0) ||
	    go_word(m + layout->m_curg, &go->curg) ||
	    go_word(go->g0 + layout->g_stack_lo, &go->g0_lo) ||
	    go_word(go->g0 + layout->g_stack_hi, &go->g0_hi) ||
	    go_word(go->g0 + layout->sched_sp, &go->g0_sp) ||
	    go_word(m + layout->m_vdso_sp, &go->vdso_sp))
		return 0;

	// No goroutine is this thread's while the scheduler picks one, or hands one over.
	u64 curg = go->curg, curg_m = 0;
	if (curg && go_word(curg + layout->g_m, &curg_m))
		return 0;
	if (!curg || curg_m != m) {
		go->curg = 0;
		go->read = 1;
		return 0;
	}
	if (go_word(curg + layout->g_stack_lo, &go->lo) ||
	    go_word(curg + layout->g_stack_hi, &go->hi) ||
	    go_word(curg + layout->sched_sp, &go->sched_sp) ||
	    go_word(curg + layout->sched_pc, &go->sched_pc) ||
	    go_word(curg + layout->sched_bp, &go->sched_bp))
		return 0;
	go->read = 1;

	if (sp >= go->lo && sp < go->hi)
		return 0;
	// Go calls the vDSO on the thread's stack without saving the goroutine's registers.
	// It keeps the stack pointer of the caller, and its own frame is just below.
	u64 from = go->sched_sp;
	if (go->vdso_sp >= go->lo && go->vdso_sp < go->hi)
		from = go->vdso_sp - go->lo > GO_VDSO_FRAME ? go->vdso_sp - GO_VDSO_FRAME : go->lo;
	if (from < go->lo || from >= go->hi)
		return 0;
	go->copied_from = from;
	go->copied = copy_stack(&out->stack, from, go->hi, limit);
	return 0;
}
