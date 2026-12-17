// In-kernel Go goroutine frame-pointer walker shared by `sampler.bpf.c` and
// `syscalls.bpf.c`. Runs only when a Go thread has switched onto its system or
// signal stack (`g0` or `gsignal`), capturing the calling goroutine (`curg`)
// stack so offline unwinding can cross `runtime.asmcgocall`, `systemstack`,
// `mcall`, and `morestack`.
#pragma once

#include "records.h"

#define GO_FRAMES 64

struct go_stack {
	struct go_stack_record header;
	u64 pcs[GO_FRAMES];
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

static __always_inline u64 go_tls_g(const struct go_layout *layout)
{
	if (layout->tls_place != GO_TLS_OFFSET && layout->tls_place != GO_TLS_SLOT)
		return 0;
	struct task_struct___go *task = (void *)bpf_get_current_task_btf();
	u64 fsbase = 0;
	if (bpf_core_read(&fsbase, sizeof(fsbase), &task->thread.fsbase) || !fsbase)
		return 0;
	s64 offset = layout->tls_offset;
	if (layout->tls_place == GO_TLS_SLOT &&
	    bpf_probe_read_user(&offset, sizeof(offset), (const void *)layout->tls_slot))
		return 0;
	u64 g = 0;
	if (go_word(fsbase + offset, &g))
		return 0;
	return g;
}

__noinline int go_walk(const struct go_layout *layout, struct go_stack *stack)
{
	if (!layout || !stack)
		return 0;

	u64 g = go_tls_g(layout);
	if (!g)
		return 0;

	u64 m = 0;
	if (go_word(g + layout->g_m, &m) || !m)
		return 0;

	u64 g0 = 0, gsignal = 0, curg = 0;
	if (go_word(m + layout->m_g0, &g0) ||
	    go_word(m + layout->m_gsignal, &gsignal) ||
	    go_word(m + layout->m_curg, &curg))
		return 0;

	if (g != g0 && g != gsignal)
		return 0;
	u64 curg_m = 0, lo = 0, hi = 0;
	u64 sched_sp = 0, sched_pc = 0, sched_bp = 0;
	if (!curg || curg == g || go_word(curg + layout->g_m, &curg_m) || curg_m != m) {
		// On g0/gsignal with no bound goroutine (e.g. after dropg() inside
		// runtime.mcall -> park_m -> schedule, or mid-handoff in runtime.execute):
		// emit an empty complete record so userspace does not report a false
		// StackSwitch truncation.
		struct go_stack_record *header = &stack->header;
		header->sched_pc = 0;
		header->sp_ret = 0;
		header->frames = 0;
		header->end = GO_END_COMPLETE;
		return 1;
	}
	if (go_word(curg + layout->g_stack_lo, &lo) ||
	    go_word(curg + layout->g_stack_hi, &hi) || lo >= hi)
		return 0;
	if (go_word(curg + layout->sched_sp, &sched_sp) ||
	    go_word(curg + layout->sched_pc, &sched_pc) ||
	    go_word(curg + layout->sched_bp, &sched_bp))
		return 0;
	if (sched_sp < lo || sched_sp >= hi)
		return 0;

	u64 sp_ret = 0;
	if (sched_sp != sched_bp)
		go_word(sched_sp, &sp_ret);

	struct go_stack_record *header = &stack->header;
	header->sched_pc = sched_pc;
	header->sp_ret = sp_ret;
	header->frames = 0;
	header->end = GO_END_BOUNDED;

	u64 fp = sched_bp;
	for (u32 i = 0; i < GO_FRAMES; i++) {
		if (!fp) {
			header->end = GO_END_COMPLETE;
			break;
		}
		if (fp < lo || fp + 16 > hi) {
			header->end = GO_END_UNREADABLE;
			break;
		}
		u64 next_fp = 0, ret_pc = 0;
		if (go_word(fp, &next_fp) || go_word(fp + 8, &ret_pc)) {
			header->end = GO_END_UNREADABLE;
			break;
		}
		if (!ret_pc) {
			header->end = GO_END_COMPLETE;
			break;
		}
		stack->pcs[i] = ret_pc;
		header->frames = i + 1;
		if (next_fp && next_fp <= fp) {
			header->end = GO_END_UNREADABLE;
			break;
		}
		fp = next_fp;
	}

	return 1;
}
