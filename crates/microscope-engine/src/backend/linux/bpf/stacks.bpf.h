// Safe CO-RE `pt_regs` readers, descriptor metadata capture, and native/CPython/V8 stack
// emission helpers for `syscalls.bpf.c`.
//
// All kernel struct reads go through `bpf_probe_read_kernel` (`copy_from_kernel_nofault`),
// avoiding bare `BPF_PROBE_MEM` dereferences that could #GP or trigger SMAP faults on older
// 5.15+ kernels if an untrusted or non-canonical register value is encountered.
#pragma once

#define NAME_MAX 255

static __always_inline u64 read_orig_ax(const struct pt_regs *regs)
{
	unsigned long id = ~0UL;
	if (!regs || bpf_core_read(&id, sizeof(id), &regs->orig_ax))
		return ~0ULL;
	return id;
}

static __always_inline int standard_pt_regs_64(void)
{
	return bpf_core_field_offset(struct pt_regs, r9) ==
		       bpf_core_field_offset(struct pt_regs, r10) + 8 &&
	       bpf_core_field_offset(struct pt_regs, r8) ==
		       bpf_core_field_offset(struct pt_regs, r10) + 16 &&
	       bpf_core_field_offset(struct pt_regs, dx) ==
		       bpf_core_field_offset(struct pt_regs, r10) + 40 &&
	       bpf_core_field_offset(struct pt_regs, si) ==
		       bpf_core_field_offset(struct pt_regs, r10) + 48 &&
	       bpf_core_field_offset(struct pt_regs, di) ==
		       bpf_core_field_offset(struct pt_regs, r10) + 56;
}

static __always_inline int standard_pt_regs_full(void)
{
	return bpf_core_field_offset(struct pt_regs, r15) == 0 &&
	       bpf_core_field_offset(struct pt_regs, bp) == 32 &&
	       bpf_core_field_offset(struct pt_regs, bx) == 40 &&
	       bpf_core_field_offset(struct pt_regs, r11) == 48 &&
	       bpf_core_field_offset(struct pt_regs, r10) == 56 &&
	       bpf_core_field_offset(struct pt_regs, ax) == 80 &&
	       bpf_core_field_offset(struct pt_regs, cx) == 88 &&
	       bpf_core_field_offset(struct pt_regs, di) == 112 &&
	       bpf_core_field_offset(struct pt_regs, ip) == 128 &&
	       bpf_core_field_offset(struct pt_regs, sp) == 152;
}

static __always_inline void read_args(const struct pt_regs *regs, u8 abi, u64 *args)
{
	if (!regs)
		return;
	if (abi == ABI_32) {
		args[0] = BPF_CORE_READ(regs, bx) & 0xffffffffULL;
		args[1] = BPF_CORE_READ(regs, cx) & 0xffffffffULL;
		args[2] = BPF_CORE_READ(regs, dx) & 0xffffffffULL;
		args[3] = BPF_CORE_READ(regs, si) & 0xffffffffULL;
		args[4] = BPF_CORE_READ(regs, di) & 0xffffffffULL;
		args[5] = BPF_CORE_READ(regs, bp) & 0xffffffffULL;
		return;
	}
	// `bpf_probe_read_kernel` zeroes `dst` on error in the kernel, so permuting unconditionally
	// preserves zeroed args without splitting verifier states.
	if (standard_pt_regs_64()) {
		const u8 *r10 = (const u8 *)regs + bpf_core_field_offset(struct pt_regs, r10);
		const u8 *dx = (const u8 *)regs + bpf_core_field_offset(struct pt_regs, dx);
		bpf_probe_read_kernel(&args[0], 3 * sizeof(u64), dx);
		bpf_probe_read_kernel(&args[3], 3 * sizeof(u64), r10);
		u64 tmp = args[0];
		args[0] = args[2];
		args[2] = tmp;
		tmp = args[4];
		args[4] = args[5];
		args[5] = tmp;
		return;
	}
	args[0] = BPF_CORE_READ(regs, di);
	args[1] = BPF_CORE_READ(regs, si);
	args[2] = BPF_CORE_READ(regs, dx);
	args[3] = BPF_CORE_READ(regs, r10);
	args[4] = BPF_CORE_READ(regs, r8);
	args[5] = BPF_CORE_READ(regs, r9);
}

static __always_inline void read_dwarf_regs(const struct pt_regs *regs, u64 *out, u64 *raw)
{
	if (!regs) {
		__builtin_memset(out, 0, 17 * sizeof(u64));
		return;
	}
	if (standard_pt_regs_full()) {
		bpf_probe_read_kernel(raw, 20 * sizeof(u64), regs);
		out[0] = raw[10];
		out[1] = raw[12];
		out[2] = raw[11];
		out[3] = raw[5];
		out[4] = raw[13];
		out[5] = raw[14];
		out[6] = raw[4];
		out[7] = raw[19];
		out[8] = raw[9];
		out[9] = raw[8];
		out[10] = raw[7];
		out[11] = raw[6];
		out[12] = raw[3];
		out[13] = raw[2];
		out[14] = raw[1];
		out[15] = raw[0];
		out[16] = raw[16];
		return;
	}
	out[0] = BPF_CORE_READ(regs, ax);
	out[1] = BPF_CORE_READ(regs, dx);
	out[2] = BPF_CORE_READ(regs, cx);
	out[3] = BPF_CORE_READ(regs, bx);
	out[4] = BPF_CORE_READ(regs, si);
	out[5] = BPF_CORE_READ(regs, di);
	out[6] = BPF_CORE_READ(regs, bp);
	out[7] = BPF_CORE_READ(regs, sp);
	out[8] = BPF_CORE_READ(regs, r8);
	out[9] = BPF_CORE_READ(regs, r9);
	out[10] = BPF_CORE_READ(regs, r10);
	out[11] = BPF_CORE_READ(regs, r11);
	out[12] = BPF_CORE_READ(regs, r12);
	out[13] = BPF_CORE_READ(regs, r13);
	out[14] = BPF_CORE_READ(regs, r14);
	out[15] = BPF_CORE_READ(regs, r15);
	out[16] = BPF_CORE_READ(regs, ip);
}

__noinline int send_file(u32 tid, u32 tgid, s32 fd, u64 wake_mark)
{
	struct task_struct *task = bpf_get_current_task_btf();
	struct fdtable *table = BPF_CORE_READ(task, files, fdt);
	if (!table || fd < 0 || (u32)fd >= BPF_CORE_READ(table, max_fds))
		return 0;
	struct file **fds = BPF_CORE_READ(table, fd);
	struct file *file = 0;
	if (bpf_probe_read_kernel(&file, sizeof(file), &fds[fd]) || !file)
		return 0;
	u32 which = claim();
	struct scratch *buffer = scratch(which);
	if (!buffer) {
		lost();
		return 0;
	}
	struct file_record *record = &buffer->file;
	struct inode *inode = BPF_CORE_READ(file, f_inode);
	record->header.kind = RECORD_FILE;
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->fd = fd;
	record->mode = BPF_CORE_READ(inode, i_mode);
	record->ino = BPF_CORE_READ(inode, i_ino);
	record->magic = BPF_CORE_READ(inode, i_sb, s_magic);
	record->rdev = BPF_CORE_READ(inode, i_rdev);
	unsigned long *cloexec = BPF_CORE_READ(table, close_on_exec);
	unsigned long word = 0;
	bpf_probe_read_kernel(&word, sizeof(word), &cloexec[(u32)fd / 64]);
	record->cloexec = (word >> ((u32)fd % 64)) & 1;
	record->pad = 0;
	long read = bpf_probe_read_kernel_str(buffer->data + sizeof(*record), NAME_MAX + 1,
					      BPF_CORE_READ(file, f_path.dentry, d_name.name));
	u32 len = read > 0 ? read - 1 : 0;
	if (len > NAME_MAX)
		len = NAME_MAX;
	zero_tail(buffer, sizeof(*record), len);
	record->len = len;
	u32 size = (sizeof(*record) + len + 7) & ~7;
	if (size > sizeof(*record) + NAME_MAX + 8)
		size = sizeof(*record) + NAME_MAX + 8;
	record->header.size = size;
	output(buffer->data, size, wake_mark);
	release(which);
	return 0;
}

__noinline int send_files(u64 ids, u32 slot, s64 ret, u64 wake_mark)
{
	u32 tgid = ids >> 32, tid = (u32)ids;
	struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	if (!spec)
		return 0;
	if (spec->makes == MAKES_RESULT && ret >= 0) {
		send_file(tid, tgid, ret, wake_mark);
	} else if (spec->makes == MAKES_PAIR && ret == 0 && spec->makes_arg < 6) {
		struct entry *entry =
			bpf_task_storage_get(&ENTRIES, bpf_get_current_task_btf(), 0, 0);
		if (!entry)
			return 0;
		s32 pair[2] = {};
		u64 address = entry->args[arg_slot(spec->makes_arg)];
		if (bpf_probe_read_user(pair, sizeof(pair), (const void *)address))
			return 0;
		send_file(tid, tgid, pair[0], wake_mark);
		send_file(tid, tgid, pair[1], wake_mark);
	}
	return 0;
}

// `allow_alloc` is cleared when called from `raw_tp/signal_deliver` (`sighand->siglock` held
// with IRQs disabled), preventing `BPF_LOCAL_STORAGE_GET_F_CREATE` allocations and 1,024-step
// `py_find` scans while interrupts are off.
static __always_inline int send_python(u32 which, u32 tid, u32 tgid, u64 wake_mark, int allow_alloc)
{
	struct py_layout *layout = bpf_map_lookup_elem(&LAYOUTS, &tgid);
	if (!layout)
		return 0;
	struct py_stack *stack = bpf_map_lookup_elem(&PY_SCRATCH, &which);
	if (!stack)
		return 0;
	struct py_stack_record *header = &stack->header;
	header->header.kind = RECORD_PY_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->pad = 0;
	u64 flags = allow_alloc ? BPF_LOCAL_STORAGE_GET_F_CREATE : 0;
	u64 *known = bpf_task_storage_get(&PY_STATES, bpf_get_current_task_btf(), 0, flags);
	u64 state = known ? *known : 0;
	if (allow_alloc) {
		state = py_resolve_state(layout, state);
	} else if (state) {
		u64 native = py_native(layout), named = 0;
		if (!native || py_word(state + layout->thread_native_id, &named) || named != native)
			state = 0;
	}
	if (!allow_alloc && !state)
		return 0;
	py_walk(layout, stack, state);
	if (known && header->state)
		*known = header->state;
	u32 frames = header->frames;
	if (frames > PY_FRAMES)
		frames = PY_FRAMES;
	u64 size = sizeof(struct py_stack_record) + (u64)frames * sizeof(struct py_frame);
	header->header.size = size;
	if (size > sizeof(struct py_stack))
		return 0;
	return !output(stack, size, wake_mark);
}

static __always_inline int send_v8(u32 which, u32 tid, u32 tgid, const struct pt_regs *regs,
				   u64 wake_mark)
{
	struct v8_layout *layout = bpf_map_lookup_elem(&V8_LAYOUTS, &tgid);
	if (!layout || !regs)
		return 0;
	struct v8_stack *stack = bpf_map_lookup_elem(&V8_SCRATCH, &which);
	if (!stack)
		return 0;
	struct v8_stack_record *header = &stack->header;
	header->header.kind = RECORD_V8_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->isolate_read = V8_ISOLATE_NOT_READ;
	header->pad[0] = header->pad[1] = 0;
	header->isolate = 0;
	u64 bp = BPF_CORE_READ(regs, bp);
	u64 ip = BPF_CORE_READ(regs, ip);
	v8_walk(layout, stack, bp, ip);
	u32 frames = header->frames;
	if (frames > V8_FRAMES)
		frames = V8_FRAMES;
	u64 size = sizeof(struct v8_stack_record) + (u64)frames * sizeof(struct v8_frame);
	header->header.size = size;
	if (size > sizeof(struct v8_stack))
		return 0;
	return !output(stack, size, wake_mark);
}

static __always_inline int send_go(u32 which, u32 tid, u32 tgid, u64 wake_mark)
{
	struct go_layout *layout = bpf_map_lookup_elem(&GO_LAYOUTS, &tgid);
	if (!layout)
		return 0;
	struct go_stack *stack = bpf_map_lookup_elem(&GO_SCRATCH, &which);
	if (!stack)
		return 0;
	struct go_stack_record *header = &stack->header;
	header->header.kind = RECORD_GO_STACK;
	header->header.tid = tid;
	header->header.tgid = tgid;
	header->sched_pc = 0;
	header->sp_ret = 0;
	header->frames = 0;
	header->end = GO_END_COMPLETE;
	header->pad[0] = header->pad[1] = header->pad[2] = 0;
	if (!go_walk(layout, stack))
		return 0;
	u32 frames = header->frames;
	if (frames > GO_FRAMES)
		frames = GO_FRAMES;
	u64 size = sizeof(struct go_stack_record) + (u64)frames * sizeof(u64);
	header->header.size = size;
	if (size > sizeof(struct go_stack))
		return 0;
	return !output(stack, size, wake_mark);
}

static __always_inline int send_native_stack_with(void *ctx, u32 which, u32 tid, u32 tgid,
						  const struct pt_regs *regs, u32 flags,
						  u64 entered, u32 interpreted, u64 wake_mark)
{
	struct scratch *buffer = scratch(which);
	if (!buffer) {
		release(which);
		lost();
		return -1;
	}
	struct stack_record *record = &buffer->stack;
	record->header.kind = RECORD_STACK;
	record->header.tid = tid;
	record->header.tgid = tgid;
	record->entered = entered;
	record->interpreted = interpreted;
	record->pad = 0;
	read_dwarf_regs(regs, record->regs, (u64 *)(buffer->data + sizeof(*record)));
	long walked = bpf_get_stack(ctx, buffer->data + sizeof(*record), STACK_FRAMES * 8,
				    BPF_F_USER_STACK);
	u32 frames = walked > 0 ? (u32)walked / 8 : 0;
	if (frames > STACK_FRAMES)
		frames = STACK_FRAMES;
	record->frames = frames;
	u32 copied = 0;
	if (flags & CONFIG_STACK_COPY) {
		u32 base = sizeof(*record) + bounded(frames * 8, 1023);
		u64 sp = record->regs[7];
		for (u32 chunk = 0; chunk < STACK_CHUNKS; chunk++) {
			if (bpf_probe_read_user(buffer->data + base + chunk * STACK_CHUNK,
						STACK_CHUNK,
						(const void *)(sp + chunk * STACK_CHUNK)))
				break;
			copied += STACK_CHUNK;
		}
	}
	record->copied = copied;
	u32 size = sizeof(*record) + frames * 8 + copied;
	record->header.size = size;
	int unsent = output(buffer->data, bounded(size, 16383), wake_mark);
	release(which);
	return unsent;
}

static __noinline int send_stack(void *ctx, u64 ids, const struct pt_regs *regs, u32 flags,
				 u64 entered)
{
	u32 tgid = ids >> 32, tid = (u32)ids;
	const struct config *cfg = config();
	u64 wake_mark = cfg ? cfg->wake_mark : 0;
	u32 which = claim();
	u32 interpreted = send_python(which, tid, tgid, wake_mark, 1) |
			  send_v8(which, tid, tgid, regs, wake_mark) |
			  send_go(which, tid, tgid, wake_mark);
	return send_native_stack_with(ctx, which, tid, tgid, regs, flags, entered, interpreted,
				      wake_mark);
}
