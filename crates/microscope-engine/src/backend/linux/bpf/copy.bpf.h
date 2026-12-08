// Bounded user-memory argument capture helpers for `syscalls.bpf.c`.
// Kept in per-CPU `BUFFER` scratch rather than the BPF stack so nested calls stay well under
// the 512-byte stack limit, and alignment padding is zeroed before ringbuf emission.
#pragma once

#define STRINGS_UNENDED 0xffffffff
#define STRINGS_UNREADABLE 0xfffffffe
#define IOVECS_UNREADABLE 0xffffffff

static __always_inline u64 count_of(const struct arg_copy *copy, const u64 *args, s64 ret)
{
	u64 at = arg_slot(copy->count_arg);
	u32 value = 0;
	switch (copy->count) {
	case COUNT_ARG:
		return args[at] & 0xffffffffffffULL;
	case COUNT_RETURN:
		return failed(ret) || ret < 0 ? 0 : (u64)ret;
	case COUNT_POINTED:
		if (bpf_probe_read_user(&value, 4, (const void *)args[at]))
			return 0;
		return value;
	default:
		return 1;
	}
}

static __always_inline u32 copy_bytes(u8 *out, u64 address, u64 wanted, u32 limit, u8 *state)
{
	u64 take = wanted < limit ? wanted : limit;
	if (take > CHUNK)
		take = CHUNK;
	if (take && bpf_probe_read_user(out, take & (CHUNK * 2 - 1), (const void *)address)) {
		*state = CAPTURE_UNREADABLE;
		return 0;
	}
	*state = wanted > take ? CAPTURE_TRUNCATED : CAPTURE_COMPLETE;
	return take;
}

// Zeroes 8 bytes starting right after the payload (`start + len`) so 8-byte alignment
// padding `[start + len .. (start + len + 7) & ~7)` never leaks prior per-CPU scratch bytes.
static __always_inline void zero_tail(struct scratch *buffer, u32 start, u32 len)
{
	u64 zero = 0;
	u32 tail = bounded(start + len, SCRATCH - 1);
	if (tail <= SCRATCH - 16)
		__builtin_memcpy(buffer->data + tail, &zero, sizeof(zero));
}

struct counting {
	u64 address;
	u32 abi, most, result;
};

static __always_inline long count_step(u32 i, struct counting *counting)
{
	u32 step = counting->abi == ABI_32 ? 4 : 8;
	if (i >= counting->most) {
		counting->result = STRINGS_UNENDED;
		return 1;
	}
	u64 pointer = 0;
	if (bpf_probe_read_user(&pointer, step, (const void *)(counting->address + (u64)i * step))) {
		counting->result = i == 0 ? STRINGS_UNREADABLE : STRINGS_UNENDED;
		return 1;
	}
	if (!pointer) {
		counting->result = i;
		return 1;
	}
	return 0;
}

static long count_callback(u32 i, void *context)
{
	return count_step(i, context);
}

__noinline u32 count_strings(u64 address, u32 abi, u32 most)
{
	struct counting counting = {
		.address = address,
		.abi = abi,
		.most = most,
		.result = STRINGS_UNENDED,
	};
	if (loop_helper) {
		bpf_loop(MOST_COUNTED, count_callback, &counting, 0);
	} else {
		for (u32 i = 0; i < MOST_COUNTED; i++)
			if (count_step(i, &counting))
				break;
	}
	return counting.result;
}

__noinline u32 copy_strings(u32 place, u64 address, u32 abi, u32 limit, u32 count)
{
	u32 start = place & 0xffff;
	struct scratch *buffer = scratch(place >> 16);
	if (!buffer)
		return 4;
	u32 step = abi == ABI_32 ? 4 : 8;
	u32 size = limit + 2;
	if (size > 512)
		size = 512;
	u32 pos = 4;
	for (u32 i = 0; i < MOST_ELEMENTS; i++) {
		if (i >= count || pos > CHUNK - 512)
			break;
		u64 pointer = 0;
		if (bpf_probe_read_user(&pointer, step, (const void *)(address + (u64)i * step)))
			break;
		u32 at = bounded(start + pos, SCRATCH - 1);
		if (at > SCRATCH - 512)
			break;
		long read = bpf_probe_read_user_str(buffer->data + at, size, (const void *)pointer);
		u32 kept = 0;
		if (read >= size)
			kept = limit + 1 < size ? limit + 1 : size - 1;
		else if (read > 0)
			kept = read - 1;
		kept = forget(buffer, kept, 511);
		buffer->data[(at + kept) & (SCRATCH - 1)] = 0;
		pos += kept + 1;
	}
	return pos;
}

__noinline u32 copy_iovecs(u32 place, u64 address, u32 shape, u64 left, u32 limit)
{
	u32 abi = shape >> 8;
	u32 count = shape & 0xff;
	u32 start = place & 0xffff;
	struct scratch *buffer = scratch(place >> 16);
	if (!buffer)
		return 0;
	u32 step = abi == ABI_32 ? 4 : 8;
	u32 most = limit < 512 ? limit : 512;
	u32 pos = 0;
	for (u32 i = 0; i < MOST_IOVECS; i++) {
		if (i >= count || pos > CHUNK - 512 - 20)
			break;
		u64 base = 0, size = 0;
		u64 element = address + (u64)i * step * 2;
		if (bpf_probe_read_user(&base, step, (const void *)element) ||
		    bpf_probe_read_user(&size, step, (const void *)(element + step)))
			return i == 0 ? IOVECS_UNREADABLE : pos;
		u32 at = bounded(start + pos, SCRATCH - 1);
		if (at > SCRATCH - 512 - 64)
			break;
		u64 want = size < left ? size : left;
		left -= want;
		u32 take = forget(buffer, want < most ? want : most, 511);
		if (take && bpf_probe_read_user(buffer->data + at + 20, take, (const void *)base))
			take = 0;
		take = forget(buffer, take, 511);
		__builtin_memcpy(buffer->data + at, &base, 8);
		__builtin_memcpy(buffer->data + at + 8, &size, 8);
		__builtin_memcpy(buffer->data + at + 16, &take, 4);
		pos += 20 + take;
	}
	return pos;
}

__noinline int copy_arg(u32 slot, u32 index, u32 place, u32 phase, s64 ret)
{
	u32 which = place >> 16;
	u32 off = place & 0xffff;
	struct scratch *buffer = scratch(which);
	struct call_spec *spec = bpf_map_lookup_elem(&CALLS, &slot);
	struct config *settings = config();
	if (!buffer || !spec || !settings || index >= 6)
		return off;
	const struct arg_copy *copy = &spec->args[arg_slot(index)];
	u8 kind = copy->kind;
	if (kind == COPY_NONE || copy->when != phase)
		return off;
	struct call_record *record = (void *)buffer->data;
	const u64 *args = record->args;
	u64 address = args[arg_slot(index)];
	u8 abi = record->abi;
	if (!address)
		return off;

	if (phase == READ_EXIT && copy->writes && failed(ret))
		return off;
	if (off >= CAPTURES_END)
		return off;
	u64 at = bounded(off, CAPTURES_END - 1);
	u32 data_off = (u32)at + sizeof(struct capture_header);
	u8 *data = (void *)buffer->data + data_off;
	u8 state = CAPTURE_COMPLETE;
	u32 len = 0;
	u64 wanted = 0;
	u32 limit = copy->limit;
	switch (kind) {
	case COPY_PATH:
	case COPY_STRING: {
		u32 size = limit + 2;
		if (size > CHUNK)
			size = CHUNK;
		// Linux 6.12's `strncpy_from_user_nofault` returns `0` instead of `1` on an
		// empty user string `""`; faults always return a negative errno.
		long read = bpf_probe_read_user_str(data, size, (const void *)address);
		if (read < 0) {
			state = CAPTURE_UNREADABLE;
		} else if (read >= size) {
			len = limit < CHUNK ? limit : CHUNK;
			state = CAPTURE_TRUNCATED;
			wanted = 0xffffffff;
		} else {
			len = read > 0 ? read - 1 : 0;
		}
		break;
	}
	case COPY_STRINGS:
	case COPY_STRINGS_COUNTED: {
		u32 most = MOST_COUNTED;
		if (kind == COPY_STRINGS)
			most = settings->elements < MOST_ELEMENTS ? settings->elements : MOST_ELEMENTS;
		u32 count = count_strings(address, abi, most);
		if (count == STRINGS_UNREADABLE) {
			state = CAPTURE_UNREADABLE;
			break;
		}
		__builtin_memcpy(
			buffer->data + bounded(off, CAPTURES_END - 1) + sizeof(struct capture_header),
			&count, 4);
		len = 4;
		if (kind == COPY_STRINGS)
			len = copy_strings(PLACE(which, data_off), address, abi, limit,
					   count == STRINGS_UNENDED ? most : count);
		if (count == STRINGS_UNENDED) {
			state = CAPTURE_TRUNCATED;
			wanted = 0xffffffff;
		}
		break;
	}
	case COPY_BYTES:
		wanted = count_of(copy, args, ret);
		len = copy_bytes(data, address, wanted, limit, &state);
		break;
	case COPY_SOCKADDR:
		wanted = copy->count == COUNT_ONE ? copy->size : count_of(copy, args, ret);
		len = copy_bytes(data, address, wanted, copy->size, &state);
		break;
	case COPY_STRUCT:
		wanted = count_of(copy, args, ret) * copy->size;
		len = copy_bytes(data, address, wanted, limit, &state);
		break;
	case COPY_FD_SET:
		wanted = (((args[0] & 0xffffffff) + 63) / 64) * 8;
		len = copy_bytes(data, address, wanted, 128, &state);
		break;
	case COPY_IOVEC: {
		u64 count = count_of(copy, args, 0);
		u64 left = copy->writes ? (failed(ret) || ret < 0 ? 0 : (u64)ret) : ~0ULL;
		u32 shown = count < MOST_IOVECS ? count : MOST_IOVECS;
		len = copy_iovecs(PLACE(which, data_off), address, (abi << 8) | shown, left, limit);
		if (len == IOVECS_UNREADABLE) {
			state = CAPTURE_UNREADABLE;
			len = 0;
		} else if (count > MOST_IOVECS) {
			state = CAPTURE_TRUNCATED;
			wanted = 0xffffffff;
		}
		break;
	}
	default:
		return off;
	}
	if (state == CAPTURE_UNREADABLE)
		len = 0;
	if (len > CHUNK)
		len = CHUNK;
	u64 head_off = bounded(off, CAPTURES_END - 1);
	zero_tail(buffer, (u32)head_off + sizeof(struct capture_header), len);
	struct capture_header *header = (void *)(buffer->data + head_off);
	header->arg = index;
	header->when = phase;
	header->state = state;
	header->pad = 0;
	header->len = len;
	header->wanted = wanted > 0xffffffff ? 0xffffffff : (u32)wanted;
	header->pad2 = 0;
	record->captures += 1;
	return off + sizeof(struct capture_header) + ((len + 7) & ~7);
}
