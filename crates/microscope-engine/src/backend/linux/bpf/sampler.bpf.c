// Perf-event BPF programs that add to each sample what perf cannot read (`python_sample`),
// and that keep a share of samples (`thin_sample`).
#include <linux/bpf.h>
#include <linux/bpf_perf_event.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>

#include "go.bpf.h"
#include "python.bpf.h"
#include "registers.bpf.h"
#include "v8.bpf.h"

#define ENOSPC 28

// How much of each stack to copy.
const volatile u32 STACK_LIMIT = STACK_COPY;

// How much of one to copy when the ring has no room for more.
const volatile u32 SHORT_STACK = 512;

struct moment_sample {
	struct moment_record header;
	struct stack_bytes stack;
};

// Too large for a per-CPU map. One program runs on a CPU at a time.
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct moment_sample);
} MOMENTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct user_regs);
} REGISTERS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 4096);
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
	__uint(max_entries, 4096);
	__type(key, u32);
	__type(value, struct v8_layout);
} V8_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct v8_stack);
} V8_SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 4096);
	__type(key, u32);
	__type(value, struct go_layout);
} GO_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct go_stack);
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
	__type(value, struct py_stack);
} SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u64);
} LOST SEC(".maps");

#define UNSENT_STACK 0
#define UNSENT_SAMPLE 1

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 2);
	__type(key, u32);
	__type(value, u64);
} UNSENT SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u32);
} UNEXECED SEC(".maps");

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
	unsigned long orig_ax;
} __attribute__((preserve_access_index));

struct thread_info___sample {
	u32 status;
} __attribute__((preserve_access_index));

struct task_struct___sample {
	struct thread_info___sample thread_info;
} __attribute__((preserve_access_index));

static __always_inline void read_syscall(struct moment_record *record)
{
	record->syscall = ~0ULL;
	record->abi = ABI_UNKNOWN;
	struct task_struct___sample *task = (void *)bpf_get_current_task_btf();
	struct pt_regs___sample *regs = (void *)bpf_task_pt_regs((void *)task);
	u32 status = 0;
	if (!regs || bpf_core_read(&record->syscall, sizeof(record->syscall), &regs->orig_ax) ||
	    !bpf_core_field_exists(task->thread_info.status) ||
	    bpf_core_read(&status, sizeof(status), &task->thread_info.status))
		return;

	record->abi = (status & 2) ? ABI_32 : (record->syscall & (1U << 30)) ? ABI_X32 : ABI_64;
}

static __always_inline void send_runtime(struct bpf_perf_event_data *ctx, void *data, u64 size)
{
	if (bpf_perf_event_output(ctx, &OUTPUT, BPF_F_CURRENT_CPU, data, size))
		lost_record();
}

static __always_inline void count_unsent(u32 which)
{
	u64 *count = bpf_map_lookup_elem(&UNSENT, &which);
	if (count)
		__sync_fetch_and_add(count, 1);
}

// Returns whether to keep the sample: one is no use without its registers and stack.
static __always_inline int send_moment(struct bpf_perf_event_data *ctx,
				       const struct user_regs *user, u32 tgid, u32 tid)
{
	u32 cpu = bpf_get_smp_processor_id();
	struct moment_sample *sample = bpf_map_lookup_elem(&MOMENTS, &cpu);
	if (!sample)
		return 1;
	struct moment_record *record = &sample->header;
	record->header.kind = RECORD_MOMENT;
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->known = user->where != INTERRUPTED_ENTERING;
	record->asked = STACK_LIMIT;
	record->copied = 0;
	__builtin_memcpy(record->regs, user->dwarf, sizeof(record->regs));
	read_syscall(record);
	if (record->known)
		record->copied = copy_stack(&sample->stack, user->dwarf[USER_SP], KERNEL_ADDRESS,
					    STACK_LIMIT);

	u64 size = sizeof(*record) + record->copied;
	record->header.size = size;
	// Without this, clang checks `copied` in place of `size`, and the verifiers of Linux 6.1
	// and 6.6 do not see that it bounds both.
	asm volatile("" : "+r"(size));
	if (size > sizeof(*record) + STACK_COPY ||
	    bpf_perf_event_output(ctx, &OUTPUT, BPF_F_CURRENT_CPU, sample, size) != -ENOSPC)
		return 1;

	// The reader is behind. It shortens stacks to this size too.
	if (record->copied > SHORT_STACK) {
		record->copied = SHORT_STACK;
		record->asked = SHORT_STACK;
		size = sizeof(*record) + SHORT_STACK;
		record->header.size = size;
		if (size <= sizeof(*record) + STACK_COPY &&
		    !bpf_perf_event_output(ctx, &OUTPUT, BPF_F_CURRENT_CPU, sample, size)) {
			count_unsent(UNSENT_STACK);
			return 1;
		}
	}
	count_unsent(UNSENT_SAMPLE);
	return 0;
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
	// The slot is zero until the dynamic linker fills it.
	if (layout->isolate_place == V8_ISOLATE_SLOT &&
	    (bpf_probe_read_user(&offset, sizeof(offset), (const void *)layout->isolate_slot) ||
	     !offset))
		return;
	u64 isolate = 0;
	if (bpf_probe_read_user(&isolate, sizeof(isolate), (const void *)(fsbase + offset)))
		return;
	header->isolate = isolate;
	header->isolate_read = V8_ISOLATE_READ;
}

static __always_inline void v8_sample(struct bpf_perf_event_data *ctx, struct v8_layout *layout,
				      const struct user_regs *user, u32 tgid, u32 tid)
{
	u32 zero = 0;
	struct v8_stack *stack = bpf_map_lookup_elem(&V8_SCRATCH, &zero);
	if (!stack)
		return;
	struct v8_stack_record *header = &stack->header;
	header->header.kind = RECORD_V8_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->pad[0] = header->pad[1] = 0;
	v8_isolate(layout, header);

	if (user->where == INTERRUPTED_ENTERING) {
		header->frames = 0;
		header->end = V8_END_UNREADABLE;
	} else {
		v8_walk(layout, stack, user->dwarf[USER_BP], user->dwarf[USER_IP]);
	}

	u32 frames = header->frames;
	if (frames > V8_FRAMES)
		frames = V8_FRAMES;
	u64 size = sizeof(struct v8_stack_record) + (u64)frames * sizeof(struct v8_frame);
	header->header.size = size;
	if (size <= sizeof(struct v8_stack))
		send_runtime(ctx, stack, size);
}

static __always_inline void go_sample(struct bpf_perf_event_data *ctx, struct go_layout *layout,
				      const struct user_regs *user, u32 tgid, u32 tid)
{
	u32 cpu = bpf_get_smp_processor_id();
	struct go_stack *stack = bpf_map_lookup_elem(&GO_SCRATCH, &cpu);
	if (!stack || user->where == INTERRUPTED_ENTERING)
		return;
	struct go_stack_record *header = &stack->header;
	header->header.kind = RECORD_GO_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	go_stacks(layout, stack, user->dwarf[USER_SP], STACK_LIMIT);

	u64 size = sizeof(*header) + header->copied;
	header->header.size = size;
	// As in `send_moment`, the verifier has to see `size` itself checked.
	asm volatile("" : "+r"(size));
	if (size <= sizeof(*header) + STACK_COPY)
		send_runtime(ctx, stack, size);
}

static __always_inline void py_sample(struct bpf_perf_event_data *ctx, struct py_layout *layout,
				      u32 tgid, u32 tid)
{
	u32 zero = 0;
	struct py_stack *stack = bpf_map_lookup_elem(&SCRATCH, &zero);
	if (!stack)
		return;
	struct py_stack_record *header = &stack->header;
	header->header.kind = RECORD_PY_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->state = 0;
	header->running_task = 0;
	header->frames = 0;
	header->gil = PY_GIL_UNKNOWN;
	header->pad = 0;

	struct py_thread *thread = bpf_map_lookup_elem(&THREADS, &tid);
	u64 state = py_resolve_state(layout, thread ? thread->state : 0);
	py_walk(layout, stack, state);

	u32 frames = header->frames;
	if (frames > PY_FRAMES)
		frames = PY_FRAMES;
	u64 size = sizeof(struct py_stack_record) + (u64)frames * sizeof(struct py_frame);
	header->header.size = size;
	if (size <= sizeof(struct py_stack))
		send_runtime(ctx, stack, size);
}

SEC("perf_event")
int python_sample(struct bpf_perf_event_data *ctx)
{
	if (!kept())
		return 0;

	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;

	u32 zero = 0;
	struct user_regs *user = bpf_map_lookup_elem(&REGISTERS, &zero);
	if (!user)
		return 1;
	interrupted_regs(ctx, user);
	if (!send_moment(ctx, user, tgid, tid))
		return 0;

	struct v8_layout *v8 = bpf_map_lookup_elem(&V8_LAYOUTS, &tgid);
	if (v8) {
		v8_sample(ctx, v8, user, tgid, tid);
		return 1;
	}

	struct go_layout *go = bpf_map_lookup_elem(&GO_LAYOUTS, &tgid);
	if (go) {
		go_sample(ctx, go, user, tgid, tid);
		return 1;
	}

	struct py_layout *layout = bpf_map_lookup_elem(&LAYOUTS, &tgid);
	if (layout)
		py_sample(ctx, layout, tgid, tid);
	return 1;
}

typedef struct {
	int counter;
} atomic_t___fork;

struct signal_struct___fork {
	atomic_t___fork live;
} __attribute__((preserve_access_index));

struct task_struct___fork {
	int pid;
	int tgid;
	struct signal_struct___fork *signal;
} __attribute__((preserve_access_index));

// A forked child starts with its parent's exact memory layout, so copying the
// parent's layout immediately avoids losing interpreter names during startup.
SEC("tp_btf/sched_process_fork")
int sampler_fork(u64 *ctx)
{
	struct task_struct___fork *parent = (void *)ctx[0];
	struct task_struct___fork *child = (void *)ctx[1];
	u32 parent_tgid = 0, child_tgid = 0;
	if (bpf_core_read(&parent_tgid, sizeof(parent_tgid), &parent->tgid) ||
	    bpf_core_read(&child_tgid, sizeof(child_tgid), &child->tgid))
		return 0;
	if (child_tgid == parent_tgid)
		return 0;

	struct py_layout *py = bpf_map_lookup_elem(&LAYOUTS, &parent_tgid);
	if (py)
		bpf_map_update_elem(&LAYOUTS, &child_tgid, py, BPF_NOEXIST);

	struct v8_layout *v8 = bpf_map_lookup_elem(&V8_LAYOUTS, &parent_tgid);
	if (v8)
		bpf_map_update_elem(&V8_LAYOUTS, &child_tgid, v8, BPF_NOEXIST);

	struct go_layout *go = bpf_map_lookup_elem(&GO_LAYOUTS, &parent_tgid);
	if (go)
		bpf_map_update_elem(&GO_LAYOUTS, &child_tgid, go, BPF_NOEXIST);

	return 0;
}

// Clear inherited layouts when a process execs a new image so stale offsets
// from the parent are never read against the replacement binary. Skip clearing
// the launched root's initial execve when `lay_out_before` pre-loaded its new
// V8/Go layout before exec.
SEC("tp_btf/sched_process_exec")
int sampler_exec(u64 *ctx)
{
	struct task_struct___fork *task = (void *)ctx[0];
	u32 tgid = 0;
	if (bpf_core_read(&tgid, sizeof(tgid), &task->tgid))
		return 0;
	u32 zero = 0;
	u32 *unexeced = bpf_map_lookup_elem(&UNEXECED, &zero);
	if (unexeced && *unexeced == tgid) {
		*unexeced = 0;
		return 0;
	}
	bpf_map_delete_elem(&LAYOUTS, &tgid);
	bpf_map_delete_elem(&V8_LAYOUTS, &tgid);
	bpf_map_delete_elem(&GO_LAYOUTS, &tgid);
	return 0;
}

// Reclaim entries for short-lived threads and forked children that exit before
// userspace's periodic refresh runs.
SEC("tp_btf/sched_process_exit")
int sampler_exit(u64 *ctx)
{
	struct task_struct___fork *task = (void *)ctx[0];
	u32 tid = 0, tgid = 0;
	if (bpf_core_read(&tid, sizeof(tid), &task->pid) ||
	    bpf_core_read(&tgid, sizeof(tgid), &task->tgid))
		return 0;
	bpf_map_delete_elem(&THREADS, &tid);

	struct signal_struct___fork *sig = NULL;
	int live = 1;
	if (!bpf_core_read(&sig, sizeof(sig), &task->signal) && sig &&
	    !bpf_core_read(&live, sizeof(live), &sig->live.counter) && live == 0) {
		bpf_map_delete_elem(&LAYOUTS, &tgid);
		bpf_map_delete_elem(&V8_LAYOUTS, &tgid);
		bpf_map_delete_elem(&GO_LAYOUTS, &tgid);
	}
	return 0;
}

char LICENSE[] SEC("license") = "GPL";
