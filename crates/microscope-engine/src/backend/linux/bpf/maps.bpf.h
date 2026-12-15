// BPF map declarations for `syscalls.bpf.c`.
//
// Rate-limiting maps (`KEPT`, `EXAMPLES`) are lockless session-tagged `BPF_MAP_TYPE_ARRAY`
// tables updated via 64-bit CAS (never `BPF_MAP_TYPE_LRU_HASH`, whose bucket spinlocks can
// contend or recurse under NMI/tracepoint nesting).
#pragma once

#define TARGET_WORDS (PID_LIMIT / 64)

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, TARGET_WORDS);
	__type(key, u32);
	__type(value, u64);
} TARGETS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, SLOTS);
	__type(key, u32);
	__type(value, struct call_spec);
} CALLS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct config);
} CONFIG SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_TASK_STORAGE);
	__uint(map_flags, BPF_F_NO_PREALLOC);
	__type(key, int);
	__type(value, struct entry);
} ENTRIES SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_TASK_STORAGE);
	__uint(map_flags, BPF_F_NO_PREALLOC);
	__type(key, int);
	__type(value, u64);
} PY_STATES SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 8192);
	__type(key, struct stat_key);
	__type(value, struct stat_value);
} THREAD_STATS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct stat_value);
} STATS SEC(".maps");

struct dirty_half {
	u64 words[DIRTY_WORDS];
};

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 2);
	__type(key, u32);
	__type(value, struct dirty_half);
} DIRTY_STATS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct stat_value);
} BLANK SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_HASH);
	__uint(max_entries, 8192);
	__type(key, struct errno_key);
	__type(value, u64);
} ERRNOS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, LOSSES);
	__type(key, u32);
	__type(value, u64);
} LOST SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, KEPT_SLOTS);
	__type(key, u32);
	__type(value, u64);
} KEPT SEC(".maps");

// A launched program is traced from its exec. Until then the process is still
// the launcher's, between fork and exec, and only its execve is the program's.
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u32);
} UNEXECED SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, EXAMPLE_SLOTS);
	__type(key, u32);
	__type(value, u64);
} EXAMPLES SEC(".maps");

// Never referenced in BPF C; userspace updates FENCE to force synchronize_rcu()
// on live STATS flips and teardown.
struct fence_token {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u32);
} FENCE_TOKEN SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY_OF_MAPS);
	__uint(max_entries, 1);
	__type(key, u32);
	__array(values, struct fence_token);
} FENCE SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u64);
} RUNS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, u64);
} SAMPLED SEC(".maps");

struct scratch {
	union {
		u8 data[SCRATCH];
		struct call_record call;
		struct capture_header capture;
		struct spawn_record spawn;
		struct exec_record exec;
		struct handoff_record handoff;
		struct exit_record exit;
		struct signal_record signal;
		struct file_record file;
		struct stack_record stack;
		struct in_flight_record in_flight;
	};
};

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, SCRATCHES);
	__type(key, u32);
	__type(value, struct scratch);
} BUFFER SEC(".maps");

struct claims {
	u32 busy[SCRATCHES];
};

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct claims);
} CLAIMS SEC(".maps");

struct ring {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 4096);
};

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY_OF_MAPS);
	__uint(max_entries, 1);
	__type(key, u32);
	__array(values, struct ring);
} EVENTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct py_layout);
} LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, SCRATCHES);
	__type(key, u32);
	__type(value, struct py_stack);
} PY_SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct v8_layout);
} V8_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, SCRATCHES);
	__type(key, u32);
	__type(value, struct v8_stack);
} V8_SCRATCH SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, u32);
	__type(value, struct go_layout);
} GO_LAYOUTS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, SCRATCHES);
	__type(key, u32);
	__type(value, struct go_stack);
} GO_SCRATCH SEC(".maps");

enum tail_slot {
	TAIL_WALK_STACK = 0,
	TAIL_EXIT_FINISH = 1,
	TAIL_SLOTS = 2,
};

enum handoff_caller {
	CALLER_ENTER = 0,
	CALLER_EXIT = 1,
	CALLER_SIGNAL = 2,
};

struct stack_handoff {
	u32 busy_tid;
	u32 tid;
	u32 tgid;
	u32 flags;
	u64 entered;
	u64 now;
	s64 ret;
	u64 info;
	u64 wake_mark;
	u32 slot;
	s32 signal;
	u8 caller;
	u8 counted;
	u8 pad[6];
	struct entry entry;
};

struct {
	__uint(type, BPF_MAP_TYPE_PROG_ARRAY);
	__uint(max_entries, TAIL_SLOTS);
	__type(key, u32);
	__type(value, u32);
} TAIL_CALLS SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, HANDOFFS);
	__type(key, u32);
	__type(value, struct stack_handoff);
} STACK_HANDOFF SEC(".maps");
