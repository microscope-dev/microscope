// Always-on process lifecycle BPF program: exec, exit, and OOM kill events.
// Kept independent of `syscalls.bpf.c` so it runs continuously without syscall capture overhead.

#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>

#define __VMLINUX_H__
#include "kernel_types.h"
#include <bpf/bpf_tracing.h>

#define LIFECYCLE_EXEC 1
#define LIFECYCLE_EXIT 2
#define LIFECYCLE_OOM  3

struct oom_control {
	struct task_struct *chosen;
} __kernel_preserve;

struct lifecycle_event {
	u64 ts_ns;
	u32 kind;
	u32 pid;
	u32 tgid;
	u32 ppid;
	s32 exit_code;
	u32 reserved;
	char comm[16];
	char filename[128];
};

struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 * 1024);
} LIFECYCLE_EVENTS SEC(".maps");

static __always_inline u32 read_ppid(struct task_struct *task)
{
	struct task_struct *parent = NULL;
	if (bpf_core_read(&parent, sizeof(parent), &task->real_parent) != 0 || !parent)
		return 0;
	int tgid = 0;
	if (bpf_core_read(&tgid, sizeof(tgid), &parent->tgid) != 0)
		return 0;
	return tgid > 0 ? (u32)tgid : 0;
}

SEC("tp_btf/sched_process_exec")
int on_sched_process_exec(u64 *ctx)
{
	struct task_struct *task = (struct task_struct *)ctx[0];
	struct linux_binprm *bprm = (struct linux_binprm *)ctx[2];

	struct lifecycle_event *ev = bpf_ringbuf_reserve(&LIFECYCLE_EVENTS, sizeof(*ev), 0);
	if (!ev)
		return 0;

	ev->ts_ns = bpf_ktime_get_ns();
	ev->kind = LIFECYCLE_EXEC;
	u64 pid_tgid = bpf_get_current_pid_tgid();
	ev->pid = (u32)pid_tgid;
	ev->tgid = (u32)(pid_tgid >> 32);
	ev->ppid = read_ppid(task);
	ev->exit_code = 0;
	ev->reserved = 0;
	bpf_get_current_comm(ev->comm, sizeof(ev->comm));
	ev->filename[0] = '\0';
	if (bprm) {
		const char *fname = NULL;
		if (bpf_core_read(&fname, sizeof(fname), &bprm->filename) == 0 && fname)
			bpf_probe_read_kernel_str(ev->filename, sizeof(ev->filename), fname);
	}
	bpf_ringbuf_submit(ev, 0);
	return 0;
}

SEC("tp_btf/sched_process_exit")
int on_sched_process_exit(u64 *ctx)
{
	struct task_struct *task = (struct task_struct *)ctx[0];
	int pid = 0;
	int tgid = 0;
	if (bpf_core_read(&pid, sizeof(pid), &task->pid) != 0)
		return 0;
	if (bpf_core_read(&tgid, sizeof(tgid), &task->tgid) != 0)
		return 0;
	// Emit process_exit only for thread-group leaders (whole process exit).
	if (pid != tgid)
		return 0;

	struct lifecycle_event *ev = bpf_ringbuf_reserve(&LIFECYCLE_EVENTS, sizeof(*ev), 0);
	if (!ev)
		return 0;

	ev->ts_ns = bpf_ktime_get_ns();
	ev->kind = LIFECYCLE_EXIT;
	ev->pid = (u32)pid;
	ev->tgid = (u32)tgid;
	ev->ppid = read_ppid(task);
	int exit_code = 0;
	bpf_core_read(&exit_code, sizeof(exit_code), &task->exit_code);
	ev->exit_code = exit_code;
	ev->reserved = 0;
	bpf_get_current_comm(ev->comm, sizeof(ev->comm));
	ev->filename[0] = '\0';
	bpf_ringbuf_submit(ev, 0);
	return 0;
}

SEC("tp_btf/mark_victim")
int on_oom_mark_victim(u64 *ctx)
{
	struct task_struct *victim = (struct task_struct *)ctx[0];
	if (!victim)
		return 0;

	int pid = 0;
	int tgid = 0;
	bpf_core_read(&pid, sizeof(pid), &victim->pid);
	bpf_core_read(&tgid, sizeof(tgid), &victim->tgid);

	struct lifecycle_event *ev = bpf_ringbuf_reserve(&LIFECYCLE_EVENTS, sizeof(*ev), 0);
	if (!ev)
		return 0;

	ev->ts_ns = bpf_ktime_get_ns();
	ev->kind = LIFECYCLE_OOM;
	ev->pid = pid > 0 ? (u32)pid : 0;
	ev->tgid = tgid > 0 ? (u32)tgid : ev->pid;
	ev->ppid = read_ppid(victim);
	ev->exit_code = 9;
	ev->reserved = 0;
	ev->comm[0] = '\0';
	bpf_core_read_str(ev->comm, sizeof(ev->comm), &victim->comm);
	ev->filename[0] = '\0';
	bpf_ringbuf_submit(ev, 0);
	return 0;
}

SEC("kprobe/oom_kill_process")
int on_oom_kill_process_kprobe(struct pt_regs *ctx)
{
	struct oom_control *oc = (struct oom_control *)PT_REGS_PARM1(ctx);
	if (!oc)
		return 0;
	struct task_struct *chosen = NULL;
	if (bpf_core_read(&chosen, sizeof(chosen), &oc->chosen) != 0 || !chosen)
		return 0;

	int pid = 0;
	int tgid = 0;
	bpf_core_read(&pid, sizeof(pid), &chosen->pid);
	bpf_core_read(&tgid, sizeof(tgid), &chosen->tgid);

	struct lifecycle_event *ev = bpf_ringbuf_reserve(&LIFECYCLE_EVENTS, sizeof(*ev), 0);
	if (!ev)
		return 0;

	ev->ts_ns = bpf_ktime_get_ns();
	ev->kind = LIFECYCLE_OOM;
	ev->pid = tgid > 0 ? (u32)tgid : (pid > 0 ? (u32)pid : 0);
	ev->tgid = ev->pid;
	ev->ppid = read_ppid(chosen);
	ev->exit_code = 9;
	ev->reserved = 0;
	ev->comm[0] = '\0';
	bpf_core_read_str(ev->comm, sizeof(ev->comm), &chosen->comm);
	ev->filename[0] = '\0';
	bpf_ringbuf_submit(ev, 0);
	return 0;
}

char LICENSE[] SEC("license") = "Dual MIT/GPL";
