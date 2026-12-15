// Perf-event BPF programs for in-kernel CPython/V8 stack walking (`python_sample`) and
// standalone sample thinning (`thin_sample`).
#include <linux/bpf.h>
#include <linux/bpf_perf_event.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>

#include "go.bpf.h"
#include "python.bpf.h"
#include "v8.bpf.h"

const volatile u32 KERNEL_SAMPLES = 0;

struct kernel_sample_record {
	u64 syscall;
	u32 abi;
	u32 reserved;
};

struct sampled_python {
	struct py_stack stack;
	struct kernel_sample_record kernel;
};

struct sampled_v8 {
	struct v8_stack stack;
	struct kernel_sample_record kernel;
};

struct sampled_go {
	struct go_stack stack;
	struct kernel_sample_record kernel;
};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct py_layout);
} LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 65536);
	__type(key, u32);
	__type(value, struct py_thread);
} THREADS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct v8_layout);
} V8_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct sampled_v8);
} V8_SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct go_layout);
} GO_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct sampled_go);
} GO_SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERF_EVENT_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u32);
} OUTPUT SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct sampled_python);
} SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u64);
} LOST SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct share_config);
} SHARE SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 4);
	__type(key, u32);
	__type(value, u64);
} SHARED SEC(".maps");

static __always_inline void tally(u32 which)
{
	u64 *count = bpf_map_lookup_elem(&SHARED, &which);
	if (count)
		__sync_fetch_and_add(count, 1);
}

static __always_inline int kept(void)
{
	u32 zero = 0;
	struct share_config *cfg = bpf_map_lookup_elem(&SHARE, &zero);
	if (!cfg || !cfg->enabled)
		return 1;

	u64 now = bpf_ktime_get_ns();
	u64 boundary = cfg->boundary;
	u64 threshold = cfg->threshold;
	u32 epoch = (u32)(boundary & 1);
	boundary &= ~1ULL;
	if (now < boundary)
		epoch ^= 1;

	// Drop samples inside `boundary +/- guard` so clock skew between PERF_SAMPLE_TIME
	// and bpf_ktime_get_ns() cannot place a kept sample on the wrong side of `boundary`.
	u64 guard = cfg->guard;
	tally(epoch * 2);
	if (now + guard > boundary && now < boundary + guard)
		return 0;
	if (threshold && bpf_get_prandom_u32() >= threshold)
		return 0;
	tally(epoch * 2 + 1);
	return 1;
}

SEC("perf_event")
int thin_sample(struct bpf_perf_event_data *ctx)
{
	return kept();
}

static __always_inline void lost_record(void)
{
	u32 zero = 0;
	u64 *lost = bpf_map_lookup_elem(&LOST, &zero);
	if (lost)
		__sync_fetch_and_add(lost, 1);
}

struct pt_regs___sample {
	unsigned long bp;
	unsigned long orig_ax;
	unsigned long ip;
} __attribute__((preserve_access_index));

struct thread_info___sample {
	u32 status;
} __attribute__((preserve_access_index));

struct task_struct___sample {
	struct thread_info___sample thread_info;
} __attribute__((preserve_access_index));

static __always_inline struct kernel_sample_record kernel_record(struct bpf_perf_event_data *ctx)
{
	struct kernel_sample_record record = { .syscall = ~0ULL, .abi = 3 };
	// Only attribute a syscall when the sample interrupted kernel mode (`cs & 3 == 0`).
	if (ctx->regs.cs & 3)
		return record;
	struct task_struct___sample *task = (void *)bpf_get_current_task_btf();
	struct pt_regs___sample *regs = (void *)bpf_task_pt_regs((void *)task);
	u32 status = 0;
	if (!regs || bpf_core_read(&record.syscall, sizeof(record.syscall), &regs->orig_ax) ||
	    !bpf_core_field_exists(task->thread_info.status) ||
	    bpf_core_read(&status, sizeof(status), &task->thread_info.status))
		return record;

	record.abi = (status & 2) ? ABI_32 : (record.syscall & (1U << 30)) ? ABI_X32 : ABI_64;
	return record;
}

static __always_inline int send_sample(struct bpf_perf_event_data *ctx, void *data,
				      u64 size, u64 capacity)
{
	if (KERNEL_SAMPLES) {
		if (size > capacity - sizeof(struct kernel_sample_record))
			return 0;
		struct kernel_sample_record record = kernel_record(ctx);
		__builtin_memcpy((u8 *)data + size, &record, sizeof(record));
		size += sizeof(record);
	}
	if (bpf_perf_event_output(ctx, &OUTPUT, BPF_F_CURRENT_CPU, data, size)) {
		lost_record();
		return KERNEL_SAMPLES ? 0 : 1;
	}
	return 1;
}

struct thread_struct___v8 {
	unsigned long fsbase;
} __attribute__((preserve_access_index));

struct task_struct___v8 {
	struct thread_struct___v8 thread;
} __attribute__((preserve_access_index));

static __always_inline void v8_isolate(const struct v8_layout *layout,
				       struct v8_stack_record *header)
{
	header->isolate_read = V8_ISOLATE_NOT_READ;
	header->isolate = 0;
	if (layout->isolate_place != V8_ISOLATE_OFFSET && layout->isolate_place != V8_ISOLATE_SLOT)
		return;
	header->isolate_read = V8_ISOLATE_UNREADABLE;
	struct task_struct___v8 *task = (void *)bpf_get_current_task_btf();
	u64 fsbase = 0;
	if (bpf_core_read(&fsbase, sizeof(fsbase), &task->thread.fsbase) || !fsbase)
		return;
	s64 offset = layout->isolate_offset;
	if (layout->isolate_place == V8_ISOLATE_SLOT &&
	    bpf_probe_read_user(&offset, sizeof(offset), (const void *)layout->isolate_slot))
		return;
	u64 isolate = 0;
	if (bpf_probe_read_user(&isolate, sizeof(isolate), (const void *)(fsbase + offset)))
		return;
	header->isolate = isolate;
	header->isolate_read = V8_ISOLATE_READ;
}

static __always_inline int v8_sample(struct bpf_perf_event_data *ctx, struct v8_layout *layout,
				     u32 tgid, u32 tid)
{
	u32 zero = 0;
	struct sampled_v8 *storage = bpf_map_lookup_elem(&V8_SCRATCH, &zero);
	if (!storage)
		return 1;
	struct v8_stack *stack = &storage->stack;
	struct v8_stack_record *header = &stack->header;
	header->header.kind = RECORD_V8_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->pad[0] = header->pad[1] = 0;
	v8_isolate(layout, header);

	// If the perf sample fired in kernel mode, read the task's saved userspace `bp`/`ip`
	// via CO-RE rather than copying a full `struct pt_regs` onto the BPF stack.
	u64 rbp = ctx->regs.rbp;
	u64 rip = ctx->regs.rip;
	if (!(ctx->regs.cs & 3)) {
		struct pt_regs___sample *user =
			(void *)bpf_task_pt_regs(bpf_get_current_task_btf());
		if (!user || bpf_core_read(&rbp, sizeof(rbp), &user->bp) ||
		    bpf_core_read(&rip, sizeof(rip), &user->ip)) {
			rbp = 0;
			rip = 0;
		}
	}
	v8_walk(layout, stack, rbp, rip);

	u32 frames = header->frames;
	if (frames > V8_FRAMES)
		frames = V8_FRAMES;
	u64 size = sizeof(struct v8_stack_record) + (u64)frames * sizeof(struct v8_frame);
	header->header.size = size;
	if (size > sizeof(struct v8_stack))
		return 1;
	return send_sample(ctx, storage, size, sizeof(*storage));
}

static __always_inline int go_sample(struct bpf_perf_event_data *ctx, struct go_layout *layout,
				     u32 tgid, u32 tid)
{
	u32 zero = 0;
	struct sampled_go *storage = bpf_map_lookup_elem(&GO_SCRATCH, &zero);
	if (!storage)
		return 1;
	struct go_stack *stack = &storage->stack;
	struct go_stack_record *header = &stack->header;
	header->header.kind = RECORD_GO_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->sched_pc = 0;
	header->sp_ret = 0;
	header->frames = 0;
	header->end = GO_END_COMPLETE;
	header->pad[0] = header->pad[1] = header->pad[2] = 0;

	int walked = go_walk(layout, stack);
	if (!walked && (!KERNEL_SAMPLES || (ctx->regs.cs & 3)))
		return 1;

	u32 frames = header->frames;
	if (frames > GO_FRAMES)
		frames = GO_FRAMES;
	u64 size = sizeof(struct go_stack_record) + (u64)frames * sizeof(u64);
	header->header.size = size;
	if (size > sizeof(struct go_stack))
		return 1;
	return send_sample(ctx, storage, size, sizeof(*storage));
}

SEC("perf_event")
int python_sample(struct bpf_perf_event_data *ctx)
{
	if (!kept())
		return 0;

	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;

	struct v8_layout *v8 = bpf_map_lookup_elem(&V8_LAYOUTS, &tgid);
	if (v8)
		return v8_sample(ctx, v8, tgid, tid);

	struct go_layout *go = bpf_map_lookup_elem(&GO_LAYOUTS, &tgid);
	if (go)
		return go_sample(ctx, go, tgid, tid);

	struct py_layout *layout = bpf_map_lookup_elem(&LAYOUTS, &tgid);
	// Skip auxiliary perf ring output on native processes unless a kernel-mode sample needs
	// its `kernel_sample_record` trailer for `--kernel-stacks` syscall attribution.
	if (!layout && (!KERNEL_SAMPLES || (ctx->regs.cs & 3)))
		return 1;

	u32 zero = 0;
	struct sampled_python *storage = bpf_map_lookup_elem(&SCRATCH, &zero);
	if (!storage)
		return 1;
	struct py_stack *stack = &storage->stack;
	struct py_stack_record *header = &stack->header;
	header->header.kind = RECORD_PY_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->state = 0;
	header->running_task = 0;
	header->frames = 0;
	header->gil = PY_GIL_UNKNOWN;
	header->pad = 0;

	if (!layout) {
		header->end = PY_END_NO_LAYOUT;
	} else {
		struct py_thread *thread = bpf_map_lookup_elem(&THREADS, &tid);
		u64 state = py_resolve_state(layout, thread ? thread->state : 0);
		py_walk(layout, stack, state);
	}

	u32 frames = header->frames;
	if (frames > PY_FRAMES)
		frames = PY_FRAMES;
	u64 size = sizeof(struct py_stack_record) + (u64)frames * sizeof(struct py_frame);
	header->header.size = size;
	if (size > sizeof(struct py_stack))
		return 1;
	return send_sample(ctx, storage, size, sizeof(*storage));
}

char LICENSE[] SEC("license") = "GPL";
