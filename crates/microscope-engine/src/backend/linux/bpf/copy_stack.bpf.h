// Copies a thread's stack a page at a time, so that an unreadable page costs only what
// is past it.
#pragma once

#include "records.h"

#ifndef STACK_COPY
#define STACK_COPY 65536
#endif
#define STACK_PIECE 4096
#define STACK_PIECES (STACK_COPY / STACK_PIECE + 1)

struct stack_bytes {
	// The last piece may begin just inside the limit.
	u8 bytes[STACK_COPY + STACK_PIECE];
};

// Copies `[at, end)`, up to `limit` bytes. Returns how much it copied.
static __noinline u32 copy_stack(struct stack_bytes *out, u64 at, u64 end, u32 limit)
{
	if (!out)
		return 0;
	u32 copied = 0;
	for (u32 i = 0; i < STACK_PIECES; i++) {
		if (at >= end || copied >= limit || copied >= STACK_COPY)
			break;

		// Pieces end where pages do.
		u64 size = STACK_PIECE - (at & (STACK_PIECE - 1));
		if (size > end - at)
			size = end - at;
		if (size > limit - copied)
			size = limit - copied;
		// clang knows `size` is in bounds and drops the check, but the verifiers of
		// Linux 6.1 and 6.6 do not follow why.
		asm volatile("" : "+r"(size));
		if (!size || size > STACK_PIECE)
			break;
		if (bpf_probe_read_user(out->bytes + (copied & (STACK_COPY - 1)), size,
					(const void *)at))
			break;
		copied += size;
		at += size;
	}
	return copied;
}
