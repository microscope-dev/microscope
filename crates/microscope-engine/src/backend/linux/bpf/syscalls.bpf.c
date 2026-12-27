// BPF syscall tracer attached via raw_syscalls/sched/signal tracepoints, fentry/fexit,
// kprobe, tp_btf, and iter/task programs.
//
// Safety invariants:
//   - All kernel pointer reads go through `bpf_probe_read_kernel` / `BPF_CORE_READ` (zero
//     `BPF_PROBE_MEM` dereferences).
//   - Rate-limiting maps (`KEPT`, `EXAMPLES`) are lockless session-tagged `BPF_MAP_TYPE_ARRAY`
//     tables updated via 64-bit CAS (zero `LRU_HASH` spinlocks).
//   - Per-CPU `BUFFER` and `STACK_HANDOFF` pools use atomic slot claims so same-CPU preemption
//     cannot corrupt in-flight scratch or tail-call state.
//   - No return-stack probes (`kretprobe` / `fprobe` exit) are ever used.
// Go stacks are copied no deeper than native ones are here.
#define STACK_COPY 8192

#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>

#include "kernel_types.h"
#include "go.bpf.h"
#include "python.bpf.h"
#include "v8.bpf.h"

#define TS_COMPAT 0x0002
#define SIGNAL_GROUP_EXIT 0x00000004
#define X32_SYSCALL_BIT 0x40000000
#define SLOTS 3072
#define PID_LIMIT 4194304

#define SCRATCH 32768
#define CAPTURES_END 16384
#define CHUNK 4096
#define MOST_ELEMENTS 64
#define MOST_IOVECS 16
#define MOST_COUNTED 4096
#define MAX_ERRNO 4095

#define STACK_FRAMES 127
#define STACK_CHUNK 512
#define STACK_CHUNKS 16

#define SCRATCHES 4
#define HANDOFFS 4
#define KEPT_SLOTS 4096
#define EXAMPLE_SLOTS 16384
#define DIRTY_WORDS (SLOTS / 64)

#define FAULT_SKIP_ENTRY 0x5ca1ab1e
#define FAULT_SKIP_EXIT 0x5ca1ab1f
#define FAULT_INTERLEAVE 0x5ca1ab20

const volatile u32 enable_faults = 0;

#include "maps.bpf.h"

static __always_inline struct config *config(void)
{
	u32 zero = 0;
	return bpf_map_lookup_elem(&CONFIG, &zero);
}

static __always_inline int sampled_in(u32 every)
{
	if (every <= 1)
		return 1;
	u32 key = 0;
	u64 *count = bpf_map_lookup_elem(&SAMPLED, &key);
	if (!count)
		return 1;
	u64 next = *count + 1;
	*count = next;
	return next % every == 0;
}

static __always_inline int sent(const struct config *settings, u8 flags)
{
	return (settings->flags & CONFIG_STREAM) && !(flags & CALL_SAMPLED_OUT);
}

static __always_inline int failed(s64 ret)
{
	return ret < 0 && ret >= -MAX_ERRNO;
}

static __always_inline u32 claim(void)
{
	u32 zero = 0;
	struct claims *claims = bpf_map_lookup_elem(&CLAIMS, &zero);
	if (!claims)
		return SCRATCHES;
	for (u32 which = 0; which < SCRATCHES; which++)
		if (!__sync_lock_test_and_set(&claims->busy[which], which + 1))
			return *(volatile u32 *)&claims->busy[which] - 1;
	return SCRATCHES;
}

static __always_inline void release(u32 which)
{
	u32 zero = 0;
	struct claims *claims = bpf_map_lookup_elem(&CLAIMS, &zero);
	if (claims && which < SCRATCHES) {
		asm volatile("" ::: "memory");
		*(volatile u32 *)&claims->busy[which] = 0;
	}
}

static __always_inline struct scratch *scratch(u32 which)
{
	return bpf_map_lookup_elem(&BUFFER, &which);
}

static __always_inline struct stack_handoff *claim_handoff(u32 tid)
{
	if (!tid)
		return 0;
	for (u32 i = 0; i < HANDOFFS; i++) {
		u32 key = i;
		struct stack_handoff *h = bpf_map_lookup_elem(&STACK_HANDOFF, &key);
		if (!h)
			return 0;
		u32 seen = *(volatile u32 *)&h->busy_tid;
		if ((!seen || seen == tid) &&
		    __sync_val_compare_and_swap(&h->busy_tid, seen, tid) == seen)
			return h;
	}
	return 0;
}

static __always_inline struct stack_handoff *find_handoff(u32 tid)
{
	if (!tid)
		return 0;
	for (u32 i = 0; i < HANDOFFS; i++) {
		u32 key = i;
		struct stack_handoff *h = bpf_map_lookup_elem(&STACK_HANDOFF, &key);
		if (h && *(volatile u32 *)&h->busy_tid == tid)
			return h;
	}
	return 0;
}

static __always_inline void release_handoff(struct stack_handoff *h)
{
	if (h) {
		asm volatile("" ::: "memory");
		*(volatile u32 *)&h->busy_tid = 0;
	}
}

#define PLACE(which, offset) (((which) << 16) | (offset))

// Inline asm barrier prevents LLVM from optimizing away the mask so the verifier keeps a tight upper bound.
static __always_inline u32 bounded(u32 value, u32 mask)
{
	asm volatile("" : "+r"(value));
	return value & mask;
}

// Clamps a syscall argument index to `0..5` in a 64-bit register right where an `args[6]`
// array is indexed; Linux < 6.8 verifiers drop scalar bounds on 32-bit stack spills.
static __always_inline u64 arg_slot(u64 index)
{
	asm volatile("" : "+r"(index));
	if (index >= 6)
		index = 0;
	asm volatile("" : "+r"(index));
	return index;
}

#define SPARE (SCRATCH - 8)

// Spills through a volatile scratch slot so the verifier forgets stale register relations
// and re-derives bounds from the mask.
static __always_inline u32 forget(struct scratch *buffer, u32 value, u32 mask)
{
	volatile u32 *spare = (volatile u32 *)(buffer->data + SPARE);
	*spare = value;
	return *spare & mask;
}

static __always_inline u64 *target_word(u32 tgid)
{
	if (tgid >= PID_LIMIT)
		return 0;
	u32 word = tgid / 64;
	return bpf_map_lookup_elem(&TARGETS, &word);
}

static __always_inline int traced(u32 tgid)
{
	u64 *word = target_word(tgid);
	return word && ((*word >> (tgid % 64)) & 1);
}

static __always_inline void set_traced(u32 tgid)
{
	u64 *word = target_word(tgid);
	if (word)
		__sync_fetch_and_or(word, 1ULL << (tgid % 64));
}

static __always_inline void clear_traced(u32 tgid)
{
	u64 *word = target_word(tgid);
	if (word)
		__sync_fetch_and_and(word, ~(1ULL << (tgid % 64)));
}

static __always_inline void lost_as(u32 why)
{
	u64 *count = bpf_map_lookup_elem(&LOST, &why);
	if (count)
		*count += 1;
}

static __always_inline void lost(void)
{
	lost_as(LOSS_DROPPED);
}

static __always_inline void *ring(void)
{
	u32 cpu = bpf_get_smp_processor_id();
	return bpf_map_lookup_elem(&EVENTS, &cpu);
}

static __always_inline u64 wakeup(void *events, u64 size, u64 wake_mark, u64 otherwise)
{
	if (!wake_mark)
		return otherwise;
	u64 held = bpf_ringbuf_query(events, BPF_RB_AVAIL_DATA);
	return held <= wake_mark && held + size > wake_mark ? BPF_RB_FORCE_WAKEUP : otherwise;
}

static __always_inline void *reserve(u64 size, u64 wake_mark, u64 otherwise, u64 *wake)
{
	void *events = ring();
	if (!events)
		return 0;
	*wake = wakeup(events, size, wake_mark, otherwise);
	return bpf_ringbuf_reserve(events, size, 0);
}

static __always_inline int output(void *data, u64 size, u64 wake_mark)
{
	void *events = ring();
	if (events &&
	    !bpf_ringbuf_output(events, data, size, wakeup(events, size, wake_mark, BPF_RB_NO_WAKEUP)))
		return 0;
	lost();
	return -1;
}

static __always_inline int emit(void *data, u64 size, u64 wake_mark)
{
	void *events = ring();
	return events ?
		bpf_ringbuf_output(events, data, size, wakeup(events, size, wake_mark, BPF_RB_NO_WAKEUP)) :
		-1;
}

static __always_inline u64 mix64(u64 x)
{
	x ^= x >> 30;
	x *= 0xbf58476d1ce4e5b9ULL;
	x ^= x >> 27;
	x *= 0x94d049bb133111ebULL;
	x ^= x >> 31;
	return x;
}

static __always_inline int counted_slot(u64 *counter, u64 identity, u64 count_mask, u32 most)
{
	for (int tries = 0; tries < 4; tries++) {
		u64 seen = *(volatile u64 *)counter;
		u64 count = (seen & ~count_mask) == identity ? (seen & count_mask) : 0;
		if (count >= most)
			return 0;
		u64 next = identity | (count + 1);
		if (__sync_val_compare_and_swap(counter, seen, next) == seen)
			return 1;
	}
	return 0;
}

// Lockless per-process 1-second rate limiter: `[63:48] tag16 | [47:24] sec24 | [23:0] count24`.
static __always_inline int admitted(const struct config *settings, u32 tgid, u64 now)
{
	u32 cap = settings->cap;
	if (!cap || cap >= (1U << 24))
		return 1;
	u64 hash = mix64(((u64)settings->session << 32) | tgid);
	u32 key = (u32)hash & (KEPT_SLOTS - 1);
	u64 *slot = bpf_map_lookup_elem(&KEPT, &key);
	if (!slot)
		return 1;
	u64 tag = ((hash >> 48) | 1ULL) << 48;
	u64 period = ((now / 1000000000ULL) & 0xffffffULL) << 24;
	return counted_slot(slot, tag | period, 0xffffffULL, cap);
}

static __always_inline void streamed(const struct config *settings, u32 tgid, struct entry *entry,
				     u64 now)
{
	if ((settings->flags & CONFIG_STREAM) && !sampled_in(settings->sample))
		entry->flags |= CALL_SAMPLED_OUT;
	if ((settings->flags & CONFIG_CAP_STREAM) && sent(settings, entry->flags) &&
	    !admitted(settings, tgid, now)) {
		entry->flags |= CALL_SAMPLED_OUT;
		entry->capped = 1;
		lost_as(LOSS_CAPPED);
	}
}

// Lockless per-(tgid, call, errno) 1-minute example limiter:
// `[63:36] tag28 | [35:16] min20 | [15:0] count16`.
static __always_inline int exemplary(const struct config *settings, u32 tgid, u32 call_slot,
				     u32 err, u64 now)
{
	u32 most = settings->examples;
	if (!most || most >= (1U << 16))
		return 1;
	u64 raw_a = ((u64)settings->session << 32) | tgid;
	u64 raw_b = ((u64)call_slot << 32) | err;
	u64 hash = mix64(raw_a ^ mix64(raw_b));
	u32 key = (u32)hash & (EXAMPLE_SLOTS - 1);
	u64 *slot = bpf_map_lookup_elem(&EXAMPLES, &key);
	if (!slot)
		return 1;
	u64 tag = ((hash >> 36) | 1ULL) << 36;
	u64 period = ((now / 60000000000ULL) & 0xfffffULL) << 16;
	return counted_slot(slot, tag | period, 0xffffULL, most);
}

static __always_inline u8 exception(const struct config *settings, u64 entered, u64 exited, s64 ret,
				    int returned)
{
	if (!(settings->flags & CONFIG_EXCEPTIONS))
		return 0;
	if (returned && failed(ret))
		return CALL_KEPT_FAILED;
	if (entered && exited - entered >= settings->slow_ns)
		return CALL_KEPT_SLOW;
	return 0;
}

__noinline u8 keep_exception(u32 tgid, u32 slot, u64 entered, u64 now, s64 ret)
{
	const struct config *settings = config();
	if (!settings)
		return 0;
	u8 kept = exception(settings, entered, now, ret, 1);
	if (!kept)
		return 0;
	u32 err = kept == CALL_KEPT_FAILED ? (u32)-ret : 0;
	if (!exemplary(settings, tgid, slot, err, now))
		return 0;
	if (!admitted(settings, tgid, now)) {
		lost_as(LOSS_CAPPED);
		return 0;
	}
	return kept;
}

static __always_inline u8 abi_of(u64 id, u8 *flags)
{
	struct task_struct *task = bpf_get_current_task_btf();
	if (bpf_core_field_exists(task->thread_info.status)) {
		u32 status = BPF_CORE_READ(task, thread_info.status);
		if (status & TS_COMPAT)
			return ABI_32;
	} else {
		*flags |= CALL_ABI_UNCERTAIN;
	}
	return (id & X32_SYSCALL_BIT) ? ABI_X32 : ABI_64;
}

static __always_inline u32 slot_of(u8 abi, u32 nr)
{
	return ((u32)(abi & 3) << 10) | (nr & 1023);
}

#include "copy.bpf.h"
#include "stacks.bpf.h"

__noinline int send_bare_call(u64 ids)
{
	struct entry *entry = bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0, 0);
	if (!entry)
		return -1;
	u32 tgid = ids >> 32, tid = (u32)ids;
	struct config *cfg = config();
	u64 wake_mark = cfg ? cfg->wake_mark : 0;
	if (entry->exec_tid && entry->exec_tid != tid) {
		u64 wake = 0;
		struct handoff_record *handoff =
			reserve(sizeof(*handoff), wake_mark, BPF_RB_NO_WAKEUP, &wake);
		if (handoff) {
			handoff->header.kind = RECORD_HANDOFF;
			handoff->header.size = sizeof(*handoff);
			handoff->header.tid = tid;
			handoff->header.tgid = tgid;
			handoff->entered = entry->entered;
			handoff->former = entry->exec_tid;
			handoff->pad = 0;
			bpf_ringbuf_submit(handoff, wake);
		} else {
			lost();
		}
	}
	u64 wake = 0;
	struct call_record *record = reserve(sizeof(*record), wake_mark, BPF_RB_NO_WAKEUP, &wake);
	if (!record)
		return -1;
	record->header.kind = RECORD_CALL;
	record->header.size = sizeof(*record);
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->entered = entry->entered;
	record->exited = 0;
	record->ret = 0;
	__builtin_memcpy(record->args, entry->args, sizeof(entry->args));
	record->nr = entry->nr;
	record->abi = entry->abi;
	record->flags = entry->flags;
	record->captures = 0;
	bpf_ringbuf_submit(record, wake);
	return 0;
}

#define PACK_CALL(kind, phase) ((((u64)(phase)) << 32) | (u32)(kind))

#define CALL_FROM_ENTRIES 0
#define CALL_FROM_HANDOFF 1

__noinline int send_call(u64 ids, u32 source, u64 kind_phase, s64 ret, u64 exited)
{
	u32 tgid = ids >> 32, tid = (u32)ids;
	struct entry *entry;
	if (source == CALL_FROM_HANDOFF) {
		u32 current_tid = (u32)bpf_get_current_pid_tgid();
		struct stack_handoff *h = find_handoff(current_tid);
		if (!h)
			return -1;
		entry = &h->entry;
	} else {
		entry = bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0, 0);
		if (!entry)
			return -1;
	}
	u32 kind = (u32)kind_phase, phase = kind_phase >> 32;
	struct config *cfg = config();
	u64 wake_mark = cfg ? cfg->wake_mark : 0;
	// Linux rewrites a non-leader thread's pid to tgid across execve; emit a handoff so userspace links entry and exit.
	if (kind == RECORD_CALL && entry->exec_tid && entry->exec_tid != tid) {
		u64 wake = 0;
		struct handoff_record *handoff =
			reserve(sizeof(*handoff), wake_mark, BPF_RB_NO_WAKEUP, &wake);
		if (handoff) {
			handoff->header.kind = RECORD_HANDOFF;
			handoff->header.size = sizeof(*handoff);
			handoff->header.tid = tid;
			handoff->header.tgid = tgid;
			handoff->entered = entry->entered;
			handoff->former = entry->exec_tid;
			handoff->pad = 0;
			bpf_ringbuf_submit(handoff, wake);
		} else {
			lost();
		}
	}
	u32 which = claim();
	struct scratch *buffer = scratch(which);
	if (!buffer)
		return -1;
	struct call_record *record = (void *)buffer->data;
	record->header.kind = kind;
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->entered = entry->entered;
	record->exited = exited;
	record->ret = ret;
	__builtin_memcpy(record->args, entry->args, sizeof(entry->args));
	record->nr = entry->nr;
	record->abi = entry->abi;
	record->flags = entry->flags;
	record->captures = 0;
	u32 slot = slot_of(entry->abi, entry->nr);
	u32 off = sizeof(struct call_record);
	if (phase <= READ_EXIT) {
		for (u32 index = 0; index < 6; index++)
			off = copy_arg(slot, index, PLACE(which, off), phase, ret);
	}
	if (off > SCRATCH)
		off = SCRATCH;
	if (enable_faults && kind == RECORD_CALL && entry->nr == 121 && entry->args[1] == FAULT_INTERLEAVE) {
		u32 another = claim();
		struct scratch *other = scratch(another);
		if (other)
			other->call.nr = 39;
		release(another);
	}
	record->header.size = off;
	int unsent = emit(buffer->data, off, wake_mark);
	release(which);
	return unsent;
}

static __always_inline void mark_stat_dirty(u32 generation, u32 stat_row)
{
	struct dirty_half *dirty = bpf_map_lookup_elem(&DIRTY_STATS, &generation);
	u64 word_idx = stat_row / 64;
	asm volatile("" : "+r"(word_idx));
	if (!dirty || word_idx >= DIRTY_WORDS)
		return;
	asm volatile("" : "+r"(word_idx));
	u64 mask = 1ULL << (stat_row % 64);
	if (!(dirty->words[word_idx] & mask))
		__sync_fetch_and_or(&dirty->words[word_idx], mask);
}

static __always_inline struct stat_value *stats_of(const struct config *settings, u32 *tid,
						   u32 *tgid, u32 generation, u32 stat_row,
						   u32 row, int *percpu)
{
	// Single-process `counts` mode writes directly into per-CPU `STATS` with zero hash lookups,
	// zero atomics, and zero cross-CPU cacheline sharing; multi-process `counts` mode keys by
	// `(0, tgid)` so map cardinality scales with processes rather than threads.
	if (!(settings->flags & CONFIG_THREAD_STATS)) {
		if (settings->single_tgid == *tgid) {
			*tid = 0;
			*tgid = 0;
			*percpu = 1;
			mark_stat_dirty(generation, stat_row);
			return bpf_map_lookup_elem(&STATS, &row);
		}
		*tid = 0;
	}
	struct stat_key key = { .tid = *tid, .tgid = *tgid, .row = row };
	struct stat_value *value = bpf_map_lookup_elem(&THREAD_STATS, &key);
	if (value) {
		*percpu = 0;
		return value;
	}
	u32 zero = 0;
	struct stat_value *blank = bpf_map_lookup_elem(&BLANK, &zero);
	if (blank && !bpf_map_update_elem(&THREAD_STATS, &key, blank, BPF_NOEXIST)) {
		value = bpf_map_lookup_elem(&THREAD_STATS, &key);
		if (value) {
			*percpu = 0;
			return value;
		}
	}
	*tid = 0;
	*tgid = 0;
	*percpu = 1;
	mark_stat_dirty(generation, stat_row);
	return bpf_map_lookup_elem(&STATS, &row);
}

#define RETURNED_BIT (1U << 30)

__noinline int count(u32 slot_and_returned, u64 ids, u64 entered, u64 exited, s64 ret)
{
	u32 slot = slot_and_returned & ~RETURNED_BIT;
	int returned = (slot_and_returned & RETURNED_BIT) != 0;
	u32 tgid = ids >> 32, tid = (u32)ids;
	const struct config *settings = config();
	const struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	if (!settings || !spec)
		return 0;
	u32 generation = (settings->flags & CONFIG_GENERATION) ? 1 : 0;
	u32 stat_row = spec->stat;
	u32 row = stat_row + generation * settings->rows;
	int percpu = 0;
	struct stat_value *value =
		stats_of(settings, &tid, &tgid, generation, stat_row, row, &percpu);
	if (!value)
		return 0;
	if (percpu)
		value->calls += 1;
	else
		__sync_fetch_and_add(&value->calls, 1);
	if (returned && failed(ret)) {
		if (percpu)
			value->errors += 1;
		else
			__sync_fetch_and_add(&value->errors, 1);
		struct errno_key which = {
			.tid = tid,
			.tgid = tgid,
			.slot = slot | (generation << 31),
			.err = (u32)-ret,
		};
		u64 one = 1;
		u64 *errors = bpf_map_lookup_elem(&ERRNOS, &which);
		if (errors) {
			*errors += 1;
		} else if (bpf_map_update_elem(&ERRNOS, &which, &one, BPF_NOEXIST)) {
			errors = bpf_map_lookup_elem(&ERRNOS, &which);
			if (errors)
				*errors += 1;
		}
	}
	if (entered && exited) {
		u64 duration = exited - entered;
		u64 bucket = duration ? 64 - __builtin_clzll(duration) : 0;
		asm volatile("" : "+r"(bucket));
		if (bucket > 39)
			bucket = 39;
		asm volatile("" : "+r"(bucket));
		if (percpu) {
			u64 min_cur = value->min_ns;
			if (!duration || !min_cur || duration < min_cur)
				value->min_ns = duration;
			if (duration > value->max_ns)
				value->max_ns = duration;
			value->timed += 1;
			value->total_ns += duration;
			value->log2_ns[bucket] += 1;
		} else {
			u64 min_cur = *(volatile u64 *)&value->min_ns;
			if (!duration)
				*(volatile u64 *)&value->min_ns = 0;
			else if (!min_cur || duration < min_cur)
				__sync_val_compare_and_swap(&value->min_ns, min_cur, duration);
			u64 max_cur = *(volatile u64 *)&value->max_ns;
			if (duration > max_cur)
				__sync_val_compare_and_swap(&value->max_ns, max_cur, duration);
			__sync_fetch_and_add(&value->timed, 1);
			__sync_fetch_and_add(&value->total_ns, duration);
			__sync_fetch_and_add(&value->log2_ns[bucket], 1);
		}
	}
	if (returned && spec->moves && ret > 0) {
		if (percpu)
			value->bytes += (u64)ret;
		else
			__sync_fetch_and_add(&value->bytes, (u64)ret);
	}
	return 0;
}

static __always_inline void unsent(const struct config *settings, u32 slot, u32 tid, u32 tgid,
				   u64 entered, u64 exited, s64 ret, int returned)
{
	if (!(settings->flags & CONFIG_COUNT)) {
		lost();
		return;
	}
	count(slot | (returned ? RETURNED_BIT : 0), ((u64)tgid << 32) | tid, entered, exited, ret);
	lost_as(LOSS_OVERFLOWED);
}

// Tail-position helper for `fexit_exit` with 5 scalar/ctx arguments that are invariant across
// the seen, unseen, and exception-kept paths: zero live caller slots remain after `call`, so the
// kernel verifier walks `send_files` + `send_stack` + `send_call` once instead of per path.
static __noinline int finish_fexit(void *ctx, u64 regs_ptr, u64 ids, s64 ret, u64 now)
{
	const struct config *settings = config();
	struct entry *found = bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0, 0);
	if (!settings || !found)
		return 0;
	u32 tgid = ids >> 32, tid = (u32)ids;
	u32 slot = slot_of(found->abi, found->nr);
	u64 wake_mark = settings->wake_mark;
	send_files(ids, slot, ret, wake_mark);
	if ((settings->flags & CONFIG_STACKS) && !found->stacked &&
	    send_stack(ctx, ids, (const struct pt_regs *)regs_ptr, settings->flags, 0))
		found->flags |= CALL_STACK_LOST;
	int unsent_call = send_call(ids, CALL_FROM_ENTRIES, PACK_CALL(RECORD_CALL, READ_EXIT), ret,
				    now);
	u64 entered = found->entered;
	u8 already_counted = (found->flags & (CALL_KEPT_FAILED | CALL_KEPT_SLOW)) != 0;
	found->entered = 0;
	if (unsent_call) {
		if (already_counted)
			lost();
		else
			unsent(settings, slot, tid, tgid, entered, now, ret, 1);
	}
	return 0;
}

__noinline int send_signal_record(u64 ids, s32 signal, u64 info_ptr, u32 flags, u64 wake_mark)
{
	u32 tgid = ids >> 32, tid = (u32)ids;
	u64 wake = 0;
	struct signal_record *record = reserve(sizeof(*record), wake_mark, BPF_RB_NO_WAKEUP, &wake);
	if (!record) {
		lost();
		return 0;
	}
	record->header.kind = RECORD_SIGNAL;
	record->header.size = sizeof(*record);
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->time = bpf_ktime_get_ns();
	record->signal = signal;
	record->flags = flags;
	if (bpf_probe_read_kernel(record->info, sizeof(record->info), (const void *)info_ptr)) {
		__builtin_memset(record->info, 0, sizeof(record->info));
		record->flags |= SIGNAL_INFO_LOST;
	}
	bpf_ringbuf_submit(record, wake);
	return 0;
}

static __always_inline int waits(const struct call_spec *spec, const u64 *args)
{
	if (spec->waits != WAITS_BY_FUTEX_OP)
		return spec->waits;
	u32 op = args[1] & ~(u32)(128 | 256);
	return op == 0 || op == 6 || op == 9 || op == 11 || op == 13;
}

static __always_inline void know(struct task_struct *task, u32 session)
{
	struct entry *held = bpf_task_storage_get(&ENTRIES, task, 0,
						  BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (held) {
		if (held->session != session) {
			held->entered = 0;
			held->session = session;
		}
		held->known = 1;
	}
}

static __always_inline void send_unreturned(const struct config *settings, u32 tid, u32 tgid,
					    struct entry *entry)
{
	u32 slot = slot_of(entry->abi, entry->nr);
	struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	if (!spec || !spec->selected)
		return;
	if (!sent(settings, entry->flags)) {
		if (settings->flags & CONFIG_COUNT)
			count(slot, ((u64)tgid << 32) | tid, 0, 0, 0);
	} else if (send_bare_call(((u64)tgid << 32) | tid)) {
		unsent(settings, slot, tid, tgid, 0, 0, 0, 0);
	}
}

SEC("raw_tp")
int walk_stack(struct bpf_raw_tracepoint_args *ctx)
{
	u32 current_tid = (u32)bpf_get_current_pid_tgid();
	struct stack_handoff *h = find_handoff(current_tid);
	if (!h)
		return 0;
	struct pt_regs *regs = (struct pt_regs *)bpf_task_pt_regs(bpf_get_current_task_btf());
	if (!regs) {
		release_handoff(h);
		return 0;
	}
	u32 which = claim();
	int allow_alloc = h->caller != CALLER_SIGNAL;
	u32 interpreted = send_python(which, h->tid, h->tgid, h->wake_mark, allow_alloc) |
			  send_v8(which, h->tid, h->tgid, regs, h->wake_mark) |
			  send_go(which, h->tid, h->tgid, regs, h->wake_mark);
	int unsent = send_native_stack_with(ctx, which, h->tid, h->tgid, regs, h->flags,
					    h->entered, interpreted, h->wake_mark);
	if (h->caller == CALLER_ENTER) {
		u64 entered = h->entered;
		release_handoff(h);
		if (unsent) {
			struct config *settings = config();
			struct entry *held = bpf_task_storage_get(&ENTRIES,
								  bpf_get_current_task_btf(), 0, 0);
			if (held && settings && held->session == settings->session &&
			    held->entered == entered)
				held->flags |= CALL_STACK_LOST;
		}
		return 0;
	}
	if (h->caller == CALLER_SIGNAL) {
		u64 ids = ((u64)h->tgid << 32) | h->tid;
		s32 signal = h->signal;
		u64 info = h->info;
		u64 wake_mark = h->wake_mark;
		release_handoff(h);
		send_signal_record(ids, signal, info, unsent ? CALL_STACK_LOST : 0, wake_mark);
		return 0;
	}
	if (unsent)
		h->entry.flags |= CALL_STACK_LOST;
	bpf_tail_call(ctx, &TAIL_CALLS, TAIL_EXIT_FINISH);
	release_handoff(h);
	lost();
	return 0;
}

SEC("raw_tp")
int exit_finish(struct bpf_raw_tracepoint_args *ctx)
{
	u32 current_tid = (u32)bpf_get_current_pid_tgid();
	struct stack_handoff *h = find_handoff(current_tid);
	if (!h)
		return 0;
	struct config *settings = config();
	if (!settings) {
		release_handoff(h);
		return 0;
	}
	u32 slot = h->slot;
	struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	if (!spec || !spec->selected) {
		release_handoff(h);
		return 0;
	}
	if (send_call(((u64)h->tgid << 32) | h->tid, CALL_FROM_HANDOFF,
		      PACK_CALL(RECORD_CALL, READ_EXIT), h->ret, h->now)) {
		if (h->counted)
			lost();
		else
			unsent(settings, slot, h->tid, h->tgid, h->entry.entered, h->now, h->ret,
			       1);
	}
	release_handoff(h);
	return 0;
}

static __always_inline int on_enter(void *ctx, const struct pt_regs *regs, u64 id, u32 tgid,
				    u32 tid, const struct config *settings, int ending, int tail)
{
	if (enable_faults && id == 121 && BPF_CORE_READ(regs, si) == FAULT_SKIP_ENTRY)
		return 0;
	u8 flags = 0;
	u8 abi = abi_of(id, &flags);
	u32 nr = abi == ABI_X32 ? (id & ~X32_SYSCALL_BIT) : id;
	u32 slot = slot_of(abi, nr);
	struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	if (!spec || !spec->selected || spec->ends != ending)
		return 0;
	u32 first = 0;
	u32 *unexeced = bpf_map_lookup_elem(&UNEXECED, &first);
	u8 launching = (unexeced && *unexeced == tgid) ? 1 : 0;
	if (launching && !spec->execs)
		return 0;

	struct entry *held = bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0,
						  BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (!held) {
		lost();
		return 0;
	}
	if (held->session == settings->session && held->entered) {
		held->flags |= CALL_EXIT_SKIPPED;
		send_unreturned(settings, tid, tgid, held);
	}

	// In `counts` mode (without `CONFIG_STREAM`), skip reading syscall arguments on entry;
	// Linux preserves all 6 syscall argument registers in `pt_regs` until `sys_exit`, so we
	// read them lazily in `on_exit` only for the rare slow/failed calls actually kept.
	if (settings->flags & CONFIG_STREAM) {
		__builtin_memset(held, 0, sizeof(*held));
		read_args(regs, abi, held->args);
	} else {
		held->capped = 0;
		held->stacked = 0;
	}
	held->abi = abi;
	held->nr = nr;
	held->flags = flags;
	held->tgid = tgid;
	held->exec_tid = spec->execs ? tid : 0;
	held->known = 1;
	held->launching = launching;
	held->session = settings->session;
	u64 entered = bpf_ktime_get_ns();
	held->entered = entered;
	if (settings->flags & CONFIG_STREAM)
		streamed(settings, tgid, held, entered);
	if (!sent(settings, held->flags))
		return 0;

	if (ending)
		return 0;

	u64 wake_mark = settings->wake_mark;
	u64 ids = ((u64)tgid << 32) | tid;
	if (tail) {
		for (u32 index = 0; index < 6; index++) {
			if (spec->args[index].kind != COPY_NONE &&
			    spec->args[index].when == READ_ENTRY) {
				if (send_call(ids, CALL_FROM_ENTRIES,
					      PACK_CALL(RECORD_ENTRY, READ_ENTRY), 0, 0))
					lost();
				break;
			}
		}
		if ((settings->flags & CONFIG_STACKS) && waits(spec, held->args)) {
			held->stacked = 1;
			struct stack_handoff *h = claim_handoff(tid);
			if (h) {
				h->caller = CALLER_ENTER;
				h->tid = tid;
				h->tgid = tgid;
				h->flags = settings->flags;
				h->entered = entered;
				h->wake_mark = wake_mark;
				bpf_tail_call(ctx, &TAIL_CALLS, TAIL_WALK_STACK);
				release_handoff(h);
			}
			held->flags |= CALL_STACK_LOST;
			lost();
		}
		return 0;
	}

	if ((settings->flags & CONFIG_STACKS) && waits(spec, held->args)) {
		held->stacked = 1;
		if (send_stack(ctx, ids, regs, settings->flags, entered))
			held->flags |= CALL_STACK_LOST;
	}

	for (u32 index = 0; index < 6; index++) {
		if (spec->args[index].kind != COPY_NONE && spec->args[index].when == READ_ENTRY) {
			if (send_call(ids, CALL_FROM_ENTRIES, PACK_CALL(RECORD_ENTRY, READ_ENTRY),
				      0, 0))
				lost();
			break;
		}
	}
	return 0;
}

static __always_inline int on_exit(void *ctx, const struct pt_regs *regs, s64 ret, u32 tgid,
				   u32 tid, const struct config *settings, int tail)
{
	u64 id = read_orig_ax(regs);
	if (enable_faults && id == 121 && BPF_CORE_READ(regs, si) == FAULT_SKIP_EXIT)
		return 0;
	u64 now = bpf_ktime_get_ns();

	struct entry *found = bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0,
						   BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (!found) {
		lost();
		return 0;
	}
	if (found->session != settings->session) {
		found->entered = 0;
		found->known = 0;
		found->session = settings->session;
	}
	u8 known = found->known;

	if (found->entered && !found->exec_tid && id != ~0ULL &&
	    found->nr != (u32)(id & ~(u64)X32_SYSCALL_BIT)) {
		found->flags |= CALL_EXIT_SKIPPED;
		send_unreturned(settings, tid, tgid, found);
		found->entered = 0;
	}
	if (found->entered) {
		u32 s_slot = slot_of(found->abi, found->nr);
		struct call_spec *s = bpf_map_lookup_elem(&CALLS, &s_slot);
		if (!s || !s->selected) {
			found->entered = 0;
			return 0;
		}
	} else {
		if ((settings->flags & CONFIG_SKIP_UNSEEN) && !known)
			return 0;
		if (id == ~0ULL)
			return 0;
		__builtin_memset(found, 0, sizeof(*found));
		found->session = settings->session;
		found->known = known;
		found->flags = CALL_ENTRY_UNSEEN;
		found->abi = abi_of(id, &found->flags);
		found->nr = found->abi == ABI_X32 ? (id & ~X32_SYSCALL_BIT) : id;
		u32 s_slot = slot_of(found->abi, found->nr);
		struct call_spec *s = bpf_map_lookup_elem(&CALLS, &s_slot);
		if (!s || !s->selected)
			return 0;
		s64 fork_ret = ret;
		asm volatile("" : "+r"(fork_ret));
		if (s->forks && fork_ret == 0)
			return 0;
		read_args(regs, found->abi, found->args);
		streamed(settings, tgid, found, now);
	}
	// Anchor the seen/unseen join point so LLVM does not tail-duplicate `send_stack` +
	// `send_call` into two disjoint PC ranges that defeat BPF verifier state pruning.
	asm volatile("" : "+r"(found));
	u32 slot = slot_of(found->abi, found->nr);
	u32 zero = 0;
	u64 *runs = bpf_map_lookup_elem(&RUNS, &zero);
	if (runs)
		*runs += 1;
	int send = sent(settings, found->flags);
	if ((settings->flags & CONFIG_COUNT) && !send) {
		count(slot | RETURNED_BIT, ((u64)tgid << 32) | tid, found->entered, now, ret);
		u8 kept = (!found->capped && !found->launching &&
			   exception(settings, found->entered, now, ret, 1)) ?
			keep_exception(tgid, slot, found->entered, now, ret) :
			0;
		if (kept) {
			if (!(settings->flags & CONFIG_STREAM))
				read_args(regs, found->abi, found->args);
			found->flags |= kept;
			send = 1;
		}
	}
	// Force a single `call finish_fexit` callsite PC: Linux's verifier keys subprogram state
	// pruning by caller `callsite`, so LLVM jump-threading `if (send)` would verify `finish_fexit`
	// multiple times.
	asm volatile("" : "+r"(send));
	if (send) {
		if (!tail)
			return finish_fexit(ctx, (u64)regs, ((u64)tgid << 32) | tid, ret, now);
		u64 wake_mark = settings->wake_mark;
		send_files(((u64)tgid << 32) | tid, slot, ret, wake_mark);
		struct stack_handoff *h = claim_handoff(tid);
		if (!h) {
			found->entered = 0;
			lost();
			return 0;
		}
		h->caller = CALLER_EXIT;
		h->tid = tid;
		h->tgid = tgid;
		h->flags = settings->flags;
		h->entered = 0;
		h->now = now;
		h->ret = ret;
		h->wake_mark = wake_mark;
		h->slot = slot;
		h->counted = (found->flags & (CALL_KEPT_FAILED | CALL_KEPT_SLOW)) != 0;
		h->entry = *found;
		found->entered = 0;
		if ((settings->flags & CONFIG_STACKS) && !h->entry.stacked)
			bpf_tail_call(ctx, &TAIL_CALLS, TAIL_WALK_STACK);
		else
			bpf_tail_call(ctx, &TAIL_CALLS, TAIL_EXIT_FINISH);
		release_handoff(h);
		lost();
		return 0;
	}
	found->entered = 0;
	return 0;
}

SEC("raw_tp/sys_enter")
int sys_enter(struct bpf_raw_tracepoint_args *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	struct pt_regs *regs = (struct pt_regs *)bpf_task_pt_regs(bpf_get_current_task_btf());
	if (!regs)
		return 0;
	return on_enter(ctx, regs, ctx->args[1], tgid, tid, settings, 0, 1);
}

SEC("raw_tp/sys_exit")
int sys_exit(struct bpf_raw_tracepoint_args *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	struct pt_regs *regs = (struct pt_regs *)bpf_task_pt_regs(bpf_get_current_task_btf());
	if (!regs)
		return 0;
	return on_exit(ctx, regs, (s64)ctx->args[1], tgid, tid, settings, 1);
}

SEC("kprobe")
int terminal_enter(void *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	struct pt_regs *regs = (struct pt_regs *)bpf_task_pt_regs(bpf_get_current_task_btf());
	if (!regs)
		return 0;
	u64 id = read_orig_ax(regs);
	if (id == ~0ULL)
		return 0;
	return on_enter(ctx, regs, id, tgid, tid, settings, 1, 0);
}

static __noinline int fentry_enter(void *ctx, u64 regs_ptr)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	const struct pt_regs *regs = (const struct pt_regs *)regs_ptr;
	u64 id = read_orig_ax(regs);
	if (id == ~0ULL)
		return 0;
	return on_enter(ctx, regs, id, tgid, tid, settings, 0, 0);
}

static __noinline int fexit_exit(void *ctx, u64 regs_ptr, s64 ret)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	const struct pt_regs *regs = (const struct pt_regs *)regs_ptr;
	if (!regs)
		return 0;
	return on_exit(ctx, regs, ret, tgid, tid, settings, 0);
}

#define FUNCTION_SLOT(n)                                                           \
	SEC("fentry")                                                              \
	int enter_##n(u64 *ctx)                                                    \
	{                                                                          \
		return fentry_enter(ctx, ctx[0]);                                  \
	}                                                                          \
	SEC("fexit")                                                               \
	int exit_##n(u64 *ctx)                                                     \
	{                                                                          \
		return fexit_exit(ctx, ctx[0], (s64)ctx[1]);                       \
	}

FUNCTION_SLOT(0) FUNCTION_SLOT(1) FUNCTION_SLOT(2) FUNCTION_SLOT(3)
FUNCTION_SLOT(4) FUNCTION_SLOT(5) FUNCTION_SLOT(6) FUNCTION_SLOT(7)
FUNCTION_SLOT(8) FUNCTION_SLOT(9) FUNCTION_SLOT(10) FUNCTION_SLOT(11)
FUNCTION_SLOT(12) FUNCTION_SLOT(13) FUNCTION_SLOT(14) FUNCTION_SLOT(15)
FUNCTION_SLOT(16) FUNCTION_SLOT(17) FUNCTION_SLOT(18) FUNCTION_SLOT(19)
FUNCTION_SLOT(20) FUNCTION_SLOT(21) FUNCTION_SLOT(22) FUNCTION_SLOT(23)
FUNCTION_SLOT(24) FUNCTION_SLOT(25) FUNCTION_SLOT(26) FUNCTION_SLOT(27)
FUNCTION_SLOT(28) FUNCTION_SLOT(29) FUNCTION_SLOT(30) FUNCTION_SLOT(31)

SEC("tp_btf/sched_process_fork")
int process_fork(u64 *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	struct task_struct *parent = (struct task_struct *)ctx[0];
	struct task_struct *child = (struct task_struct *)ctx[1];
	u32 parent_tgid = BPF_CORE_READ(parent, tgid);
	if (!traced(parent_tgid))
		return 0;
	u32 child_tgid = BPF_CORE_READ(child, tgid);
	if (child_tgid != parent_tgid && (settings->flags & CONFIG_FOLLOW)) {
		set_traced(child_tgid);
		struct py_layout *py = bpf_map_lookup_elem(&LAYOUTS, &parent_tgid);
		if (py)
			bpf_map_update_elem(&LAYOUTS, &child_tgid, py, BPF_NOEXIST);
		struct v8_layout *v8 = bpf_map_lookup_elem(&V8_LAYOUTS, &parent_tgid);
		if (v8)
			bpf_map_update_elem(&V8_LAYOUTS, &child_tgid, v8, BPF_NOEXIST);
		struct go_layout *go = bpf_map_lookup_elem(&GO_LAYOUTS, &parent_tgid);
		if (go)
			bpf_map_update_elem(&GO_LAYOUTS, &child_tgid, go, BPF_NOEXIST);
	}

	if (child_tgid == parent_tgid || (settings->flags & CONFIG_FOLLOW))
		know(child, settings->session);

	u64 wake = 0;
	struct spawn_record *record =
		reserve(sizeof(*record), settings->wake_mark, BPF_RB_NO_WAKEUP, &wake);
	if (!record) {
		lost();
		return 0;
	}
	u32 parent_tid = (u32)bpf_get_current_pid_tgid();
	u32 child_tid = BPF_CORE_READ(child, pid);
	record->header.kind = RECORD_SPAWN;
	record->header.size = sizeof(*record);
	record->header.tid = parent_tid;
	record->header.tgid = parent_tgid;
	record->time = bpf_ktime_get_ns();
	record->child = child_tid;
	record->child_tgid = child_tgid;
	bpf_ringbuf_submit(record, wake);
	return 0;
}

SEC("tp_btf/sched_process_exec")
int process_exec(u64 *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	struct task_struct *task = (struct task_struct *)ctx[0];
	struct linux_binprm *binary = (struct linux_binprm *)ctx[2];
	u32 tgid = BPF_CORE_READ(task, tgid);
	if (!traced(tgid))
		return 0;
	u32 first = 0;
	u32 *unexeced = bpf_map_lookup_elem(&UNEXECED, &first);
	if (unexeced && *unexeced == tgid) {
		*unexeced = 0;
	} else {
		bpf_map_delete_elem(&LAYOUTS, &tgid);
		bpf_map_delete_elem(&V8_LAYOUTS, &tgid);
		bpf_map_delete_elem(&GO_LAYOUTS, &tgid);
	}

	know(task, settings->session);
	if (!(settings->flags & CONFIG_STREAM))
		return 0;
	u32 which = claim();
	struct scratch *buffer = scratch(which);
	if (!buffer) {
		lost();
		return 0;
	}
	struct exec_record *record = (void *)buffer->data;
	u32 tid = BPF_CORE_READ(task, pid);
	record->header.kind = RECORD_EXEC;
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->time = bpf_ktime_get_ns();
	record->pad = 0;
	long read = bpf_probe_read_kernel_str(buffer->data + sizeof(*record), 4096,
					      BPF_CORE_READ(binary, filename));
	u32 len = read > 0 ? read - 1 : 0;
	if (len > 4095)
		len = 4095;
	zero_tail(buffer, sizeof(*record), len);
	record->len = len;
	u32 size = (sizeof(*record) + len + 7) & ~7;
	if (size > SCRATCH)
		size = SCRATCH;
	record->header.size = size;
	output(buffer->data, size, settings->wake_mark);
	release(which);
	return 0;
}

static __always_inline void send_exit(u32 tid, u32 tgid, u64 now, s32 code, u32 last, u64 wake_mark)
{
	u64 wake = 0;
	u64 otherwise = last ? 0 : BPF_RB_NO_WAKEUP;
	struct exit_record *record = reserve(sizeof(*record), wake_mark, otherwise, &wake);
	if (!record) {
		lost();
		return;
	}
	record->header.kind = RECORD_EXIT;
	record->header.size = sizeof(*record);
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->time = now;
	record->code = code;
	record->last = last;
	bpf_ringbuf_submit(record, wake);
}

// Hook the exported `do_exit(long code)` rather than static `exit_notify`,
// which Clang/LTO and GCC kernels inline into `do_exit`.
SEC("kprobe/do_exit")
int process_exit(struct pt_regs *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	struct task_struct *task = bpf_get_current_task_btf();
	u64 now = bpf_ktime_get_ns();

	struct entry *found = bpf_task_storage_get(&ENTRIES, task, 0, 0);
	if (found && found->session == settings->session && found->entered) {
		found->flags |= CALL_PROCESS_EXITED;
		send_unreturned(settings, tid, tgid, found);
		found->entered = 0;
	}
	s32 code = (s32)BPF_CORE_READ(ctx, di);
	if (tid != tgid && (settings->flags & CONFIG_STREAM))
		send_exit(tid, tgid, now, code, 0, settings->wake_mark);
	return 0;
}

SEC("fentry/do_notify_parent")
int process_end(u64 *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	struct task_struct *task = (struct task_struct *)ctx[0];
	u32 host = BPF_CORE_READ(task, tgid);
	if (!traced(host))
		return 0;
	if (task != BPF_CORE_READ(task, group_leader) ||
	    BPF_CORE_READ(task, signal, live.counter) != 0 ||
	    BPF_CORE_READ(task, signal, nr_threads) != 1)
		return 0;
	u32 tid = BPF_CORE_READ(task, pid);
	s32 code = (BPF_CORE_READ(task, signal, flags) & SIGNAL_GROUP_EXIT) ?
		BPF_CORE_READ(task, signal, group_exit_code) :
		BPF_CORE_READ(task, exit_code);
	send_exit(tid, host, bpf_ktime_get_ns(), code, 1, settings->wake_mark);
	bpf_map_delete_elem(&LAYOUTS, &host);
	bpf_map_delete_elem(&V8_LAYOUTS, &host);
	bpf_map_delete_elem(&GO_LAYOUTS, &host);
	clear_traced(host);
	return 0;
}

SEC("raw_tp/signal_deliver")
int signal_deliver(struct bpf_raw_tracepoint_args *ctx)
{
	struct config *settings = config();
	if (!settings || !settings->active || !(settings->flags & CONFIG_STREAM))
		return 0;
	u64 ids = bpf_get_current_pid_tgid();
	u32 tgid = ids >> 32, tid = (u32)ids;
	if (!traced(tgid))
		return 0;
	s32 signal = (s32)ctx->args[0];
	const void *info = (const void *)ctx->args[1];

	if (signal == 9 && !info)
		return 0;
	u64 wake_mark = settings->wake_mark;
	u8 flags = 0;
	if (settings->flags & CONFIG_STACKS) {
		struct stack_handoff *h = claim_handoff(tid);
		if (h) {
			h->caller = CALLER_SIGNAL;
			h->tid = tid;
			h->tgid = tgid;
			h->flags = settings->flags;
			h->entered = 0;
			h->wake_mark = wake_mark;
			h->signal = signal;
			h->info = (u64)info;
			bpf_tail_call(ctx, &TAIL_CALLS, TAIL_WALK_STACK);
			release_handoff(h);
		}
		flags = CALL_STACK_LOST;
	}
	send_signal_record(ids, signal, (u64)info, flags, wake_mark);
	return 0;
}

SEC("iter/task")
int in_flight(struct bpf_iter__task *ctx)
{
	struct task_struct *task = ctx->task;
	if (!task)
		return 0;
	struct config *settings = config();
	if (!settings || !settings->active)
		return 0;
	if (!traced(BPF_CORE_READ(task, tgid)))
		return 0;
	struct entry *held = bpf_task_storage_get(&ENTRIES, task, 0, 0);
	if (!held || held->session != settings->session || !held->entered)
		return 0;
	struct seq_file *seq = ctx->meta ? ctx->meta->seq : 0;
	if (!seq)
		return 0;
	struct in_flight_record record = {};
	record.tid = BPF_CORE_READ(task, pid);
	record.entry = *held;
	bpf_seq_write(seq, &record, sizeof(record));
	return 0;
}

char LICENSE[] SEC("license") = "GPL";
