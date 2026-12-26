// In-kernel V8 frame-pointer walker shared by `sampler.bpf.c` and `syscalls.bpf.c`.
// Validates JS frames by chasing tagged HeapObject -> Map -> instance_type chains so native
// C++ frames along the same `rbp` chain are skipped without corrupting output.
#pragma once

#include "records.h"

#define V8_FRAMES 256

#define V8_STEPS 512

// Pre-5.17 kernels lack bpf_loop() and verify bounded loops by iterating every
// step statically; keep the fallback loop bounded well within the verifier
// instruction limit while preserving 512-step walks on >= 5.17 kernels.
#define V8_STEPS_FALLBACK 64

struct v8_stack {
	struct v8_stack_record header;
	struct v8_frame frames[V8_FRAMES];
};

static __always_inline int v8_word(u64 address, u64 *word)
{
	return bpf_probe_read_user(word, sizeof(*word), (const void *)address);
}

static __always_inline int v8_object(const struct v8_layout *layout, u64 word)
{
	return (word & layout->heap_object_tag_mask) == layout->heap_object_tag &&
	       word > layout->heap_object_tag;
}

static __always_inline s64 v8_type(const struct v8_layout *layout, u64 word)
{
	u64 map = 0;
	u16 type = 0;
	u64 base = word - layout->heap_object_tag;
	if (v8_word(base + layout->object_map, &map) || !v8_object(layout, map))
		return -1;
	if (bpf_probe_read_user(&type, sizeof(type),
				(const void *)(map - layout->heap_object_tag +
					       layout->map_instance_type)))
		return -1;
	return type;
}

__noinline int v8_frame(const struct v8_layout *layout, u64 fp, u64 pc, u32 first,
		       struct v8_frame *out)
{
	if (!layout || !out)
		return 0;
	u64 marker = 0, function = 0, shared = 0, script = 0;

	if (v8_word(fp + (s64)layout->fp_marker, &marker) || !v8_object(layout, marker))
		return 0;
	if (v8_word(fp + (s64)layout->fp_function, &function) || !v8_object(layout, function))
		return 0;
	s64 type = v8_type(layout, function);
	if (type < layout->first_function_type || type > layout->last_function_type)
		return 0;
	u64 tag = layout->heap_object_tag;
	if (v8_word(function - tag + layout->function_shared, &shared) ||
	    !v8_object(layout, shared) || v8_type(layout, shared) != layout->shared_type)
		return 0;

	out->fp = fp;
	out->pc = pc;
	out->function = function;
	out->shared = shared;
	out->script = 0;
	out->script_id = 0;
	out->bytecode = 0;
	out->bytecode_offset = 0;
	out->literal_id = -1;
	out->at_instruction = first ? 1 : 0;
	bpf_probe_read_user(&out->literal_id, sizeof(out->literal_id),
			    (const void *)(shared - tag + layout->shared_literal_id));
	if (!v8_word(shared - tag + layout->shared_script, &script) && v8_object(layout, script) &&
	    v8_type(layout, script) == layout->script_type) {
		out->script = script;
		v8_word(script - tag + layout->script_id, &out->script_id);
	}
	v8_word(fp + (s64)layout->fp_bytecode_array, &out->bytecode);
	v8_word(fp + (s64)layout->fp_bytecode_offset, &out->bytecode_offset);
	return 1;
}

struct v8_walk_state {
	const struct v8_layout *layout;
	struct v8_stack *stack;
	u64 fp;
	u64 pc;
};

static __always_inline long v8_walk_step(u32 index, struct v8_walk_state *state)
{
	struct v8_stack *stack = state->stack;
	struct v8_stack_record *header = &stack->header;
	u64 fp = state->fp;
	if (!fp) {
		header->end = V8_END_COMPLETE;
		return 1;
	}

	u32 at = header->frames;
	if (at >= V8_FRAMES)
		return 1;
	if (v8_frame(state->layout, fp, state->pc, index == 0,
		     &stack->frames[at & (V8_FRAMES - 1)]))
		header->frames = at + 1;

	u64 caller = 0;
	u64 caller_pc = 0;
	if (v8_word(fp, &caller) || v8_word(fp + 8, &caller_pc)) {
		header->end = V8_END_UNREADABLE;
		return 1;
	}

	if (caller && caller <= fp) {
		header->end = V8_END_UNREADABLE;
		return 1;
	}
	state->fp = caller;
	state->pc = caller_pc;
	return 0;
}

static long v8_walk_callback(u32 index, void *context)
{
	return v8_walk_step(index, context);
}

__noinline int v8_walk(const struct v8_layout *layout, struct v8_stack *stack, u64 fp, u64 pc)
{
	if (!layout || !stack)
		return 0;

	struct v8_stack_record *header = &stack->header;
	header->frames = 0;
	header->end = V8_END_BOUNDED;
	struct v8_walk_state state = {
		.layout = layout,
		.stack = stack,
		.fp = fp,
		.pc = pc,
	};
	if (loop_helper) {
		bpf_loop(V8_STEPS, v8_walk_callback, &state, 0);
	} else {
		for (u32 i = 0; i < V8_STEPS_FALLBACK; i++)
			if (v8_walk_step(i, &state))
				break;
	}

	return header->frames;
}
