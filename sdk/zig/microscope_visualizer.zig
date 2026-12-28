//! SPDX-License-Identifier: MIT OR Apache-2.0
//! Freestanding Zig SDK for Microscope Wasm visualizers (microscope_visual_v1).
//!
//! Dynamic Wasm linear memory growth via `std.heap.wasm_allocator`, zero-copy
//! input/context/theme/state decoder, all 9 wire shapes with full styling,
//! nested groups with deferred mark-count patching, interactive controls,
//! and `last_panic` hook (`pub const panic = mv.panic;`).
//!
//! Compile with:
//!   zig build-exe -target wasm32-freestanding -O ReleaseSmall -fno-entry -rdynamic \
//!     --stack 65536 --dep microscope_visualizer \
//!     -Mroot=my_viz.zig -Mmicroscope_visualizer=sdk/zig/microscope_visualizer.zig \
//!     -femit-bin=my_viz.wasm

const std = @import("std");

pub const allocator: std.mem.Allocator = std.heap.wasm_allocator;

pub const max_depth: usize = 32;
pub const max_controls: usize = 32;
pub const max_choices: usize = 32;
pub const max_palette_slots: usize = 16;
pub const max_value_depth: usize = 64;
pub const max_panic_bytes: usize = 4096;

// ---------------------------------------------------------------------------
// Custom section & ABI exports (`reserve`, `last_panic`, `panic` hook)
// ---------------------------------------------------------------------------

pub fn namesSection(comptime names: []const u8) []const u8 {
    comptime {
        var out: []const u8 = ".section .custom_section.microscope.visualizers,\"\",@\n.ascii \"";
        for (names) |ch| {
            out = out ++ switch (ch) {
                '\n' => "\\n",
                '\r' => "",
                '"' => "\\\"",
                '\\' => "\\\\",
                else => &[_]u8{ch},
            };
        }
        return out ++ "\\n\"\n.text\n";
    }
}

var panic_buf: [max_panic_bytes]u8 = undefined;
var panic_len: usize = 0;

pub fn recordPanic(msg: []const u8) void {
    const n = @min(msg.len, panic_buf.len);
    @memcpy(panic_buf[0..n], msg[0..n]);
    panic_len = n;
}

fn panicHandler(msg: []const u8, first_trace_addr: ?usize) noreturn {
    _ = first_trace_addr;
    if (msg.len > 0) {
        recordPanic(msg);
    } else {
        recordPanic("visualizer panicked");
    }
    @trap();
}

/// Assign `pub const panic = mv.panic;` in your root Zig file so panics report
/// their message to the host via `last_panic`.
pub const panic = std.debug.FullPanic(panicHandler);

pub export fn last_panic() u64 {
    return (@as(u64, @intFromPtr(&panic_buf)) << 32) | @as(u64, panic_len);
}

var input_buf: []u8 = &.{};
var input_len: usize = 0;
var empty_sentinel: [8]u8 = .{ 0, 0, 0, 0, 0, 0, 0, 0 };

pub export fn reserve(bytes: u32) u32 {
    const needed: usize = @intCast(bytes);
    input_len = needed;
    if (needed == 0) {
        return @intCast(@intFromPtr(&empty_sentinel));
    }
    if (needed > input_buf.len) {
        input_buf = allocator.alloc(u8, needed) catch {
            recordPanic("out of wasm linear memory in reserve");
            @trap();
        };
    }
    return @intCast(@intFromPtr(input_buf.ptr));
}

pub fn inputBytes() []const u8 {
    if (input_len == 0) return &.{};
    return input_buf[0..input_len];
}

// ---------------------------------------------------------------------------
// Colors
// ---------------------------------------------------------------------------

pub const COLOR_NONE: u32 = @as(u32, 1) << 24;
pub const COLOR_TRANSPARENT: u32 = @as(u32, 2) << 24;

pub fn rgb(r: u8, g: u8, b: u8) u32 {
    return (@as(u32, r) << 16) | (@as(u32, g) << 8) | @as(u32, b);
}

pub fn hex(value: u32) u32 {
    return value & 0x00ff_ffff;
}

pub const RgbaColor = struct {
    color: u32,
    opacity: f64,
};

pub fn rgba(r: u8, g: u8, b: u8, alpha: f64) RgbaColor {
    return .{
        .color = rgb(r, g, b),
        .opacity = std.math.clamp(alpha, 0.0, 1.0),
    };
}

pub fn parseColor(text: []const u8) ?u32 {
    if (text.len != 7 or text[0] != '#') return null;
    var acc: u32 = 0;
    for (text[1..]) |ch| {
        const nib: u32 = switch (ch) {
            '0'...'9' => ch - '0',
            'a'...'f' => 10 + (ch - 'a'),
            'A'...'F' => 10 + (ch - 'A'),
            else => return null,
        };
        acc = (acc << 4) | nib;
    }
    return acc;
}

// ---------------------------------------------------------------------------
// Zero-copy `microscope_visual_v1` input value decoder
// ---------------------------------------------------------------------------

pub const ValueKind = enum(u8) {
    null_val = 0,
    bool_val = 1,
    num = 3,
    int = 4,
    wide = 5,
    str = 6,
    list = 7,
    record = 8,
    array = 9,
    table = 10,
    enum_val = 11,
    map = 12,
    table_row = 13,
};

pub const ArrayKind = enum(u8) {
    u8 = 0,
    u8_clamped = 1,
    i8 = 2,
    u16 = 3,
    i16 = 4,
    u32 = 5,
    i32 = 6,
    u64 = 7,
    i64 = 8,
    f32 = 9,
    f64 = 10,

    pub fn elemSize(self: ArrayKind) usize {
        return switch (self) {
            .u8, .u8_clamped, .i8 => 1,
            .u16, .i16 => 2,
            .u32, .i32, .f32 => 4,
            .u64, .i64, .f64 => 8,
        };
    }
};

fn readU16(bytes: []const u8, at: usize) u16 {
    return std.mem.readInt(u16, bytes[at..][0..2], .little);
}

fn readU32(bytes: []const u8, at: usize) u32 {
    return std.mem.readInt(u32, bytes[at..][0..4], .little);
}

fn readU64(bytes: []const u8, at: usize) u64 {
    return std.mem.readInt(u64, bytes[at..][0..8], .little);
}

fn readI128(bytes: []const u8, at: usize) i128 {
    return std.mem.readInt(i128, bytes[at..][0..16], .little);
}

fn readU128(bytes: []const u8, at: usize) u128 {
    return std.mem.readInt(u128, bytes[at..][0..16], .little);
}

fn readF32(bytes: []const u8, at: usize) f32 {
    return @bitCast(readU32(bytes, at));
}

fn readF64(bytes: []const u8, at: usize) f64 {
    return @bitCast(readU64(bytes, at));
}

fn takeSlice(bytes: []const u8, at: *usize, n: usize) ?[]const u8 {
    if (n > bytes.len - at.*) return null;
    const s = bytes[at.*..][0..n];
    at.* += n;
    return s;
}

fn skipStr(bytes: []const u8, at: *usize) ?[]const u8 {
    if (bytes.len - at.* < 4) return null;
    const n: usize = @intCast(readU32(bytes, at.*));
    at.* += 4;
    return takeSlice(bytes, at, n);
}

fn skipValidity(bytes: []const u8, at: *usize, row_count: usize) ??[]const u8 {
    if (at.* >= bytes.len) return null;
    const flag = bytes[at.*];
    at.* += 1;
    return switch (flag) {
        0 => @as(?[]const u8, null),
        1 => takeSlice(bytes, at, (row_count + 7) / 8) orelse return null,
        else => null,
    };
}

fn skipColumn(bytes: []const u8, at: *usize, row_count: usize, depth: usize) bool {
    if (at.* >= bytes.len) return false;
    const kind = bytes[at.*];
    at.* += 1;
    switch (kind) {
        0 => return true, // Nulls
        1 => { // F64
            if (skipValidity(bytes, at, row_count) == null) return false;
            const total = std.math.mul(usize, row_count, 8) catch return false;
            return takeSlice(bytes, at, total) != null;
        },
        2 => { // I128
            if (skipValidity(bytes, at, row_count) == null) return false;
            const total = std.math.mul(usize, row_count, 16) catch return false;
            return takeSlice(bytes, at, total) != null;
        },
        3 => { // Bool
            if (skipValidity(bytes, at, row_count) == null) return false;
            return takeSlice(bytes, at, (row_count + 7) / 8) != null;
        },
        4 => { // Str
            if (skipValidity(bytes, at, row_count) == null) return false;
            const offset_count = std.math.add(usize, row_count, 1) catch return false;
            const offset_bytes = std.math.mul(usize, offset_count, 4) catch return false;
            const offsets = takeSlice(bytes, at, offset_bytes) orelse return false;
            const total: usize = @intCast(readU32(offsets, row_count * 4));
            return takeSlice(bytes, at, total) != null;
        },
        5 => { // Any
            var r: usize = 0;
            while (r < row_count) : (r += 1) {
                if (!skipValue(bytes, at, depth + 1)) return false;
            }
            return true;
        },
        else => return false,
    }
}

fn skipValue(bytes: []const u8, at: *usize, depth: usize) bool {
    if (depth > max_value_depth or at.* >= bytes.len) return false;
    const tag = bytes[at.*];
    at.* += 1;
    switch (tag) {
        0, 1, 2 => return true,
        3 => return takeSlice(bytes, at, 8) != null,
        4, 5 => return takeSlice(bytes, at, 16) != null,
        6 => return skipStr(bytes, at) != null,
        7 => {
            if (bytes.len - at.* < 4) return false;
            const n: usize = @intCast(readU32(bytes, at.*));
            at.* += 4;
            var i: usize = 0;
            while (i < n) : (i += 1) {
                if (!skipValue(bytes, at, depth + 1)) return false;
            }
            return true;
        },
        8 => {
            if (bytes.len - at.* < 4) return false;
            const n: usize = @intCast(readU32(bytes, at.*));
            at.* += 4;
            var i: usize = 0;
            while (i < n) : (i += 1) {
                if (skipStr(bytes, at) == null) return false;
                if (!skipValue(bytes, at, depth + 1)) return false;
            }
            return true;
        },
        9 => {
            if (at.* >= bytes.len) return false;
            const ak = bytes[at.*];
            at.* += 1;
            if (ak > @intFromEnum(ArrayKind.f64)) return false;
            if (bytes.len - at.* < 4) return false;
            const n: usize = @intCast(readU32(bytes, at.*));
            at.* += 4;
            return takeSlice(bytes, at, n) != null;
        },
        10 => {
            if (bytes.len - at.* < 8) return false;
            const rows: usize = @intCast(readU32(bytes, at.*));
            const cols: usize = @intCast(readU32(bytes, at.* + 4));
            at.* += 8;
            var c: usize = 0;
            while (c < cols) : (c += 1) {
                if (skipStr(bytes, at) == null) return false;
                if (!skipColumn(bytes, at, rows, depth)) return false;
            }
            return true;
        },
        11 => {
            if (at.* >= bytes.len) return false;
            const has_name = bytes[at.*];
            at.* += 1;
            if (has_name == 1) {
                if (skipStr(bytes, at) == null) return false;
            } else if (has_name != 0) {
                return false;
            }
            return skipValue(bytes, at, depth + 1);
        },
        12 => {
            if (bytes.len - at.* < 4) return false;
            const n: usize = @intCast(readU32(bytes, at.*));
            at.* += 4;
            var i: usize = 0;
            while (i < n) : (i += 1) {
                if (!skipValue(bytes, at, depth + 1)) return false;
                if (!skipValue(bytes, at, depth + 1)) return false;
            }
            return true;
        },
        else => return false,
    }
}

pub const Value = struct {
    kind: ValueKind,
    payload: Payload,

    const Payload = union {
        none: void,
        wire: []const u8,
        bool_val: bool,
        num_val: f64,
        int_val: i128,
        str_val: []const u8,
        table_row: struct {
            wire: []const u8,
            row: usize,
        },
    };

    pub fn nullValue() Value {
        return .{ .kind = .null_val, .payload = .{ .none = {} } };
    }

    pub fn parse(bytes: []const u8) ?Value {
        var pos: usize = 0;
        return parseAt(bytes, &pos);
    }

    fn parseAt(bytes: []const u8, pos: *usize) ?Value {
        const start = pos.*;
        if (!skipValue(bytes, pos, 0)) return null;
        const slice = bytes[start..pos.*];
        const tag = slice[0];
        return switch (tag) {
            0 => .{ .kind = .null_val, .payload = .{ .none = {} } },
            1 => .{ .kind = .bool_val, .payload = .{ .bool_val = false } },
            2 => .{ .kind = .bool_val, .payload = .{ .bool_val = true } },
            3 => .{ .kind = .num, .payload = .{ .num_val = readF64(slice, 1) } },
            4 => .{ .kind = .int, .payload = .{ .int_val = readI128(slice, 1) } },
            5 => .{ .kind = .wide, .payload = .{ .wire = slice } },
            6 => .{
                .kind = .str,
                .payload = .{ .str_val = slice[5..][0..@as(usize, @intCast(readU32(slice, 1)))] },
            },
            7 => .{ .kind = .list, .payload = .{ .wire = slice } },
            8 => .{ .kind = .record, .payload = .{ .wire = slice } },
            9 => .{ .kind = .array, .payload = .{ .wire = slice } },
            10 => .{ .kind = .table, .payload = .{ .wire = slice } },
            11 => .{ .kind = .enum_val, .payload = .{ .wire = slice } },
            12 => .{ .kind = .map, .payload = .{ .wire = slice } },
            else => null,
        };
    }

    pub fn isNull(self: Value) bool {
        return self.kind == .null_val;
    }

    pub fn asBool(self: Value) ?bool {
        if (self.kind != .bool_val) return null;
        return self.payload.bool_val;
    }

    pub fn asF64(self: Value) ?f64 {
        return switch (self.kind) {
            .num => self.payload.num_val,
            .int => @floatFromInt(self.payload.int_val),
            .wide => @floatFromInt(readU128(self.payload.wire, 1)),
            else => null,
        };
    }

    pub fn asI128(self: Value) ?i128 {
        return switch (self.kind) {
            .int => self.payload.int_val,
            .num => blk: {
                const v = self.payload.num_val;
                if (std.math.isFinite(v) and @floor(v) == v and @abs(v) < 9_007_199_254_740_992.0) {
                    break :blk @intFromFloat(v);
                }
                break :blk null;
            },
            else => null,
        };
    }

    pub fn asI64(self: Value) ?i64 {
        const iv = self.asI128() orelse return null;
        return std.math.cast(i64, iv);
    }

    pub fn asU128(self: Value) ?u128 {
        if (self.kind == .wide) return readU128(self.payload.wire, 1);
        const iv = self.asI128() orelse return null;
        return std.math.cast(u128, iv);
    }

    pub fn asU64(self: Value) ?u64 {
        const uv = self.asU128() orelse return null;
        return std.math.cast(u64, uv);
    }

    pub fn asStr(self: Value) ?[]const u8 {
        if (self.kind != .str) return null;
        return self.payload.str_val;
    }

    pub fn arrayKind(self: Value) ?ArrayKind {
        if (self.kind != .array) return null;
        return @enumFromInt(self.payload.wire[1]);
    }

    pub fn asBytes(self: Value) ?[]const u8 {
        if (self.kind == .array) {
            const blen: usize = @intCast(readU32(self.payload.wire, 2));
            return self.payload.wire[6..][0..blen];
        }
        if (self.kind == .str) {
            return self.payload.str_val;
        }
        return null;
    }

    pub fn len(self: Value) usize {
        return switch (self.kind) {
            .list, .record, .map, .table => @intCast(readU32(self.payload.wire, 1)),
            .array => blk: {
                const ak: ArrayKind = @enumFromInt(self.payload.wire[1]);
                const blen: usize = @intCast(readU32(self.payload.wire, 2));
                break :blk blen / ak.elemSize();
            },
            .table_row => @intCast(readU32(self.payload.table_row.wire, 5)),
            else => 0,
        };
    }

    pub fn at(self: Value, idx: usize) ?Value {
        switch (self.kind) {
            .list => {
                const wire = self.payload.wire;
                const count: usize = @intCast(readU32(wire, 1));
                if (idx >= count) return null;
                var pos: usize = 5;
                var i: usize = 0;
                while (i < idx) : (i += 1) {
                    if (!skipValue(wire, &pos, 1)) return null;
                }
                return parseAt(wire, &pos);
            },
            .array => {
                const wire = self.payload.wire;
                const ak: ArrayKind = @enumFromInt(wire[1]);
                const sz = ak.elemSize();
                const blen: usize = @intCast(readU32(wire, 2));
                if (idx >= blen / sz) return null;
                const off = 6 + idx * sz;
                return switch (ak) {
                    .u8, .u8_clamped => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(wire[off]) } },
                    .i8 => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(@as(i8, @bitCast(wire[off]))) } },
                    .u16 => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(readU16(wire, off)) } },
                    .i16 => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(@as(i16, @bitCast(readU16(wire, off)))) } },
                    .u32 => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(readU32(wire, off)) } },
                    .i32 => .{ .kind = .num, .payload = .{ .num_val = @floatFromInt(@as(i32, @bitCast(readU32(wire, off)))) } },
                    .f32 => .{ .kind = .num, .payload = .{ .num_val = @floatCast(readF32(wire, off)) } },
                    .f64 => .{ .kind = .num, .payload = .{ .num_val = readF64(wire, off) } },
                    .u64 => .{ .kind = .int, .payload = .{ .int_val = @intCast(readU64(wire, off)) } },
                    .i64 => .{ .kind = .int, .payload = .{ .int_val = @intCast(@as(i64, @bitCast(readU64(wire, off)))) } },
                };
            },
            .table => {
                const wire = self.payload.wire;
                const rows: usize = @intCast(readU32(wire, 1));
                if (idx >= rows) return null;
                return .{
                    .kind = .table_row,
                    .payload = .{ .table_row = .{ .wire = wire, .row = idx } },
                };
            },
            else => return null,
        }
    }

    fn readTableCell(wire: []const u8, col_start: usize, row_count: usize, row: usize) ?Value {
        var pos = col_start;
        if (pos >= wire.len or row >= row_count) return null;
        const col_kind = wire[pos];
        pos += 1;
        switch (col_kind) {
            0 => return Value.nullValue(),
            1 => { // F64
                const valid = skipValidity(wire, &pos, row_count) orelse return null;
                if (valid) |bits| {
                    if (((bits[row / 8] >> @intCast(row % 8)) & 1) == 0) return Value.nullValue();
                }
                return .{ .kind = .num, .payload = .{ .num_val = readF64(wire, pos + row * 8) } };
            },
            2 => { // I128
                const valid = skipValidity(wire, &pos, row_count) orelse return null;
                if (valid) |bits| {
                    if (((bits[row / 8] >> @intCast(row % 8)) & 1) == 0) return Value.nullValue();
                }
                return .{ .kind = .int, .payload = .{ .int_val = readI128(wire, pos + row * 16) } };
            },
            3 => { // Bool
                const valid = skipValidity(wire, &pos, row_count) orelse return null;
                if (valid) |bits| {
                    if (((bits[row / 8] >> @intCast(row % 8)) & 1) == 0) return Value.nullValue();
                }
                const bit = ((wire[pos + row / 8] >> @intCast(row % 8)) & 1) == 1;
                return .{ .kind = .bool_val, .payload = .{ .bool_val = bit } };
            },
            4 => { // Str
                const valid = skipValidity(wire, &pos, row_count) orelse return null;
                if (valid) |bits| {
                    if (((bits[row / 8] >> @intCast(row % 8)) & 1) == 0) return Value.nullValue();
                }
                const offsets = wire[pos..];
                const data_off = pos + (row_count + 1) * 4;
                const o0: usize = @intCast(readU32(offsets, row * 4));
                const o1: usize = @intCast(readU32(offsets, (row + 1) * 4));
                if (o1 < o0 or data_off + o1 > wire.len) return null;
                return .{ .kind = .str, .payload = .{ .str_val = wire[data_off + o0 .. data_off + o1] } };
            },
            5 => { // Any
                var r: usize = 0;
                while (r < row) : (r += 1) {
                    if (!skipValue(wire, &pos, 1)) return null;
                }
                return parseAt(wire, &pos);
            },
            else => return null,
        }
    }

    /// Returns a member even if it is null.
    pub fn member(self: Value, key: []const u8) ?Value {
        switch (self.kind) {
            .record => {
                const wire = self.payload.wire;
                const count: usize = @intCast(readU32(wire, 1));
                var pos: usize = 5;
                var i: usize = 0;
                while (i < count) : (i += 1) {
                    const k = skipStr(wire, &pos) orelse return null;
                    if (std.mem.eql(u8, k, key)) {
                        return parseAt(wire, &pos);
                    }
                    if (!skipValue(wire, &pos, 1)) return null;
                }
                return null;
            },
            .table_row => {
                const tr = self.payload.table_row;
                const rows: usize = @intCast(readU32(tr.wire, 1));
                const cols: usize = @intCast(readU32(tr.wire, 5));
                var pos: usize = 9;
                var c: usize = 0;
                while (c < cols) : (c += 1) {
                    const cname = skipStr(tr.wire, &pos) orelse return null;
                    if (std.mem.eql(u8, cname, key)) {
                        return readTableCell(tr.wire, pos, rows, tr.row);
                    }
                    if (!skipColumn(tr.wire, &pos, rows, 0)) return null;
                }
                return null;
            },
            else => return null,
        }
    }

    /// Returns a member if present and non-null (matches Rust `Value::get`).
    pub fn get(self: Value, key: []const u8) ?Value {
        const m = self.member(key) orelse return null;
        return if (m.isNull()) null else m;
    }

    pub fn enumName(self: Value) ?[]const u8 {
        if (self.kind != .enum_val) return null;
        const wire = self.payload.wire;
        if (wire.len < 2 or wire[1] != 1) return null;
        var pos: usize = 2;
        return skipStr(wire, &pos);
    }

    pub fn enumValue(self: Value) ?Value {
        if (self.kind != .enum_val) return null;
        const wire = self.payload.wire;
        if (wire.len < 2) return null;
        var pos: usize = 2;
        if (wire[1] == 1) {
            _ = skipStr(wire, &pos) orelse return null;
        } else if (wire[1] != 0) {
            return null;
        }
        return parseAt(wire, &pos);
    }

    pub fn listIter(self: Value) ListIter {
        return switch (self.kind) {
            .list => .{
                .parent = self,
                .index = 0,
                .count = @intCast(readU32(self.payload.wire, 1)),
                .pos = 5,
            },
            .array, .table => .{
                .parent = self,
                .index = 0,
                .count = self.len(),
                .pos = 0,
            },
            else => .{ .parent = self, .index = 0, .count = 0, .pos = 0 },
        };
    }

    pub fn recordIter(self: Value) RecordIter {
        return switch (self.kind) {
            .record => .{
                .parent = self,
                .index = 0,
                .count = @intCast(readU32(self.payload.wire, 1)),
                .pos = 5,
                .table_rows = 0,
            },
            .table_row => .{
                .parent = self,
                .index = 0,
                .count = @intCast(readU32(self.payload.table_row.wire, 5)),
                .pos = 9,
                .table_rows = @intCast(readU32(self.payload.table_row.wire, 1)),
            },
            else => .{ .parent = self, .index = 0, .count = 0, .pos = 0, .table_rows = 0 },
        };
    }

    pub fn mapIter(self: Value) MapIter {
        if (self.kind != .map) {
            return .{ .wire = &.{}, .index = 0, .count = 0, .pos = 0 };
        }
        return .{
            .wire = self.payload.wire,
            .index = 0,
            .count = @intCast(readU32(self.payload.wire, 1)),
            .pos = 5,
        };
    }
};

pub const ListIter = struct {
    parent: Value,
    index: usize,
    count: usize,
    pos: usize,

    pub fn next(self: *ListIter) ?Value {
        if (self.index >= self.count) return null;
        if (self.parent.kind == .list) {
            const v = Value.parseAt(self.parent.payload.wire, &self.pos) orelse return null;
            self.index += 1;
            return v;
        }
        const v = self.parent.at(self.index) orelse return null;
        self.index += 1;
        return v;
    }
};

pub const RecordEntry = struct {
    key: []const u8,
    value: Value,
};

pub const RecordIter = struct {
    parent: Value,
    index: usize,
    count: usize,
    pos: usize,
    table_rows: usize,

    pub fn next(self: *RecordIter) ?RecordEntry {
        if (self.index >= self.count) return null;
        if (self.parent.kind == .record) {
            const wire = self.parent.payload.wire;
            const k = skipStr(wire, &self.pos) orelse return null;
            const v = Value.parseAt(wire, &self.pos) orelse return null;
            self.index += 1;
            return .{ .key = k, .value = v };
        }
        const tr = self.parent.payload.table_row;
        const k = skipStr(tr.wire, &self.pos) orelse return null;
        const v = Value.readTableCell(tr.wire, self.pos, self.table_rows, tr.row) orelse return null;
        if (!skipColumn(tr.wire, &self.pos, self.table_rows, 0)) return null;
        self.index += 1;
        return .{ .key = k, .value = v };
    }
};

pub const MapEntry = struct {
    key: Value,
    value: Value,
};

pub const MapIter = struct {
    wire: []const u8,
    index: usize,
    count: usize,
    pos: usize,

    pub fn next(self: *MapIter) ?MapEntry {
        if (self.index >= self.count) return null;
        const k = Value.parseAt(self.wire, &self.pos) orelse return null;
        const v = Value.parseAt(self.wire, &self.pos) orelse return null;
        self.index += 1;
        return .{ .key = k, .value = v };
    }
};

// ---------------------------------------------------------------------------
// Theme, Context, State, Message
// ---------------------------------------------------------------------------

pub const Theme = struct {
    ink: u32 = hex(0x1b2230),
    ink2: u32 = hex(0x3f4756),
    ink3: u32 = hex(0x565e6d),
    paper: u32 = hex(0xf6f7f9),
    surface: u32 = hex(0xffffff),
    line: u32 = hex(0xd8dce3),
    accent: u32 = hex(0x2463c4),
    changed: u32 = hex(0xa85b00),
    good: u32 = hex(0x1f7a4d),
    bad: u32 = hex(0xc0322b),
    dark: bool = false,
    series_colors: [max_palette_slots]u32 = .{
        hex(0x2463c4), hex(0xd97b1c), hex(0x3b8f4e), hex(0xc9a21b),
        hex(0x8a54c2), hex(0x1c97a0), hex(0xd977a8), hex(0x6a5a3a),
        0,             0,             0,             0,
        0,             0,             0,             0,
    },
    series_len: usize = 8,
    heat_colors: [max_palette_slots]u32 = .{
        hex(0xf2f5fb), hex(0xd2dff3), hex(0xa8c1e8), hex(0x7a9fdb),
        hex(0x2463c4), hex(0x214f95), hex(0x1e3966), 0,
        0,             0,             0,             0,
        0,             0,             0,             0,
    },
    heat_len: usize = 7,

    pub fn series(self: *const Theme, nth: usize) u32 {
        return if (nth < self.series_len) self.series_colors[nth] else self.ink3;
    }

    pub fn heat(self: *const Theme, amount: f64) u32 {
        if (self.heat_len == 0) return self.accent;
        if (self.heat_len == 1) return self.heat_colors[0];
        const clamped = if (std.math.isFinite(amount)) std.math.clamp(amount, 0.0, 1.0) else 0.0;
        const scaled = clamped * @as(f64, @floatFromInt(self.heat_len - 1));
        const step: usize = @intFromFloat(scaled);
        if (step >= self.heat_len - 1) return self.heat_colors[self.heat_len - 1];
        const frac = scaled - @as(f64, @floatFromInt(step));
        const a = self.heat_colors[step];
        const b = self.heat_colors[step + 1];
        const ar: f64 = @floatFromInt((a >> 16) & 0xff);
        const ag: f64 = @floatFromInt((a >> 8) & 0xff);
        const ab: f64 = @floatFromInt(a & 0xff);
        const br: f64 = @floatFromInt((b >> 16) & 0xff);
        const bg: f64 = @floatFromInt((b >> 8) & 0xff);
        const bb: f64 = @floatFromInt(b & 0xff);
        return rgb(
            @intFromFloat(@round(ar + (br - ar) * frac)),
            @intFromFloat(@round(ag + (bg - ag) * frac)),
            @intFromFloat(@round(ab + (bb - ab) * frac)),
        );
    }

    fn readColor(pal: Value, name: []const u8, dst: *u32) void {
        if (pal.get(name)) |v| {
            if (v.asStr()) |s| {
                if (parseColor(s)) |c| dst.* = c;
            }
        }
    }

    fn readList(pal: Value, name: []const u8, dst: *[max_palette_slots]u32, dst_len: *usize) void {
        const list = pal.get(name) orelse return;
        var it = list.listIter();
        var n: usize = 0;
        while (n < max_palette_slots) {
            const item = it.next() orelse break;
            if (item.asStr()) |s| {
                if (parseColor(s)) |c| {
                    dst[n] = c;
                    n += 1;
                }
            }
        }
        if (n > 0) dst_len.* = n;
    }
};

pub const Context = struct {
    width: f64 = 640.0,
    height: f64 = 240.0,
    theme: Theme = .{},
    previous: ?Value = null,
    paths: ?Value = null,
    path_offsets: ?Value = null,
    zones: ?Value = null,
    state: ?Value = null,
    controls: ?Value = null,
    selected: ?[]const u8 = null,
    hover: ?[]const u8 = null,
    raw: ?Value = null,

    pub fn isSelected(self: *const Context, path: []const u8) bool {
        return if (self.selected) |s| std.mem.eql(u8, s, path) else false;
    }

    pub fn isHovered(self: *const Context, path: []const u8) bool {
        return if (self.hover) |h| std.mem.eql(u8, h, path) else false;
    }
};

pub const Message = struct {
    root: ?Value = null,
    input: Value = Value.nullValue(),
    ctx: Context = .{},
    state: ?Value = null,

    pub fn parse() Message {
        return parseBytes(inputBytes());
    }

    pub fn parseBytes(bytes: []const u8) Message {
        var msg: Message = .{};
        if (bytes.len == 0) return msg;
        const root = Value.parse(bytes) orelse return msg;
        if (root.kind != .record) return msg;
        msg.root = root;
        msg.input = root.get("input") orelse Value.nullValue();
        msg.state = root.get("state");
        msg.ctx.state = msg.state;

        if (root.get("context")) |ctx| {
            msg.ctx.raw = ctx;
            if (ctx.get("width")) |v| {
                if (v.asF64()) |w| {
                    if (std.math.isFinite(w) and w >= 1.0) msg.ctx.width = w;
                }
            }
            if (ctx.get("height")) |v| {
                if (v.asF64()) |h| {
                    if (std.math.isFinite(h) and h >= 1.0) msg.ctx.height = h;
                }
            }
            if (ctx.get("theme")) |v| {
                if (v.asStr()) |s| msg.ctx.theme.dark = std.mem.eql(u8, s, "dark");
            }
            if (ctx.get("palette")) |pal| {
                Theme.readColor(pal, "ink", &msg.ctx.theme.ink);
                Theme.readColor(pal, "ink2", &msg.ctx.theme.ink2);
                Theme.readColor(pal, "ink3", &msg.ctx.theme.ink3);
                Theme.readColor(pal, "paper", &msg.ctx.theme.paper);
                Theme.readColor(pal, "surface", &msg.ctx.theme.surface);
                Theme.readColor(pal, "line", &msg.ctx.theme.line);
                Theme.readColor(pal, "accent", &msg.ctx.theme.accent);
                Theme.readColor(pal, "changed", &msg.ctx.theme.changed);
                Theme.readColor(pal, "good", &msg.ctx.theme.good);
                Theme.readColor(pal, "bad", &msg.ctx.theme.bad);
                Theme.readList(pal, "series", &msg.ctx.theme.series_colors, &msg.ctx.theme.series_len);
                Theme.readList(pal, "heat", &msg.ctx.theme.heat_colors, &msg.ctx.theme.heat_len);
            }
            msg.ctx.previous = ctx.get("previous");
            msg.ctx.paths = ctx.get("paths");
            msg.ctx.path_offsets = ctx.get("path_offsets");
            msg.ctx.zones = ctx.get("zones");
        }

        if (msg.state) |st| {
            if (st.get("height")) |v| {
                if (v.asF64()) |sh| {
                    if (std.math.isFinite(sh) and sh >= 1.0) msg.ctx.height = sh;
                }
            }
            msg.ctx.controls = st.get("controls");
            if (st.get("selected")) |v| msg.ctx.selected = v.asStr();
            if (st.get("hover")) |v| msg.ctx.hover = v.asStr();
        }
        return msg;
    }
};

// ---------------------------------------------------------------------------
// Styling (`Look`, `Stroke`, `Meaning`, `Anchor`, `TextOpts`)
// ---------------------------------------------------------------------------

pub const Stroke = struct {
    color: u32,
    width: f64 = 1.0,
    dashes: []const f64 = &.{},
};

pub const Meaning = union(enum) {
    none,
    shows: []const u8,
    time: struct {
        start: i128,
        end: i128,
    },
};

pub const Look = struct {
    fill: ?u32 = null,
    stroke: ?Stroke = null,
    opacity: ?f64 = null,
    tooltip: ?[]const u8 = null,
    meaning: Meaning = .none,

    pub fn fromFill(color: u32) Look {
        return .{ .fill = color };
    }

    pub fn fromRgba(c: RgbaColor) Look {
        return .{ .fill = c.color, .opacity = c.opacity };
    }

    pub fn fromStroke(color: u32, width: f64) Look {
        return .{ .stroke = .{ .color = color, .width = width } };
    }
};

pub const Anchor = enum {
    left,
    center,
    right,
    baseline_left,
    baseline_center,
    baseline_right,
};

pub const TextOpts = struct {
    size: f64 = 12.0,
    weight: u16 = 0,
    anchor: Anchor = .left,
    mono: bool = false,
};

// ---------------------------------------------------------------------------
// SVG Path Step Builder
// ---------------------------------------------------------------------------

pub const PathBuilder = struct {
    buf: std.ArrayList(u8) = .empty,
    cur: ?[2]f64 = null,

    pub fn init() PathBuilder {
        return .{};
    }

    fn appendBytes(self: *PathBuilder, slice: []const u8) void {
        self.buf.appendSlice(allocator, slice) catch {
            recordPanic("out of memory in PathBuilder");
            @trap();
        };
    }

    fn appendF64(self: *PathBuilder, v: f64) void {
        var tmp: [64]u8 = undefined;
        const formatted = std.fmt.bufPrint(&tmp, "{d:.4}", .{v}) catch "0";
        // Trim trailing zeros after decimal point for compact SVG `d`
        var end = formatted.len;
        if (std.mem.indexOfScalar(u8, formatted, '.') != null) {
            while (end > 0 and formatted[end - 1] == '0') end -= 1;
            if (end > 0 and formatted[end - 1] == '.') end -= 1;
        }
        self.appendBytes(formatted[0..end]);
    }

    pub fn move(self: *PathBuilder, x: f64, y: f64) void {
        self.appendBytes("M");
        self.appendF64(x);
        self.appendBytes(" ");
        self.appendF64(y);
        self.cur = .{ x, y };
    }

    pub fn line(self: *PathBuilder, x: f64, y: f64) void {
        self.appendBytes("L");
        self.appendF64(x);
        self.appendBytes(" ");
        self.appendF64(y);
        self.cur = .{ x, y };
    }

    pub fn curve(self: *PathBuilder, x1: f64, y1: f64, x2: f64, y2: f64, x: f64, y: f64) void {
        self.appendBytes("C");
        self.appendF64(x1);
        self.appendBytes(" ");
        self.appendF64(y1);
        self.appendBytes(" ");
        self.appendF64(x2);
        self.appendBytes(" ");
        self.appendF64(y2);
        self.appendBytes(" ");
        self.appendF64(x);
        self.appendBytes(" ");
        self.appendF64(y);
        self.cur = .{ x, y };
    }

    pub fn arc(self: *PathBuilder, cx: f64, cy: f64, turn_rad: f64) void {
        const from = self.cur orelse [2]f64{ cx, cy };
        const dx = from[0] - cx;
        const dy = from[1] - cy;
        const radius = std.math.hypot(dx, dy);
        const cw: []const u8 = if (turn_rad > 0.0) "1" else "0";
        inline for ([2]f64{ 0.5, 1.0 }) |part| {
            const angle = turn_rad * part;
            const s = @sin(angle);
            const c = @cos(angle);
            const tx = cx + dx * c - dy * s;
            const ty = cy + dx * s + dy * c;
            self.appendBytes("A");
            self.appendF64(radius);
            self.appendBytes(" ");
            self.appendF64(radius);
            self.appendBytes(" 0 0 ");
            self.appendBytes(cw);
            self.appendBytes(" ");
            self.appendF64(tx);
            self.appendBytes(" ");
            self.appendF64(ty);
            self.cur = .{ tx, ty };
        }
    }

    pub fn close(self: *PathBuilder) void {
        self.appendBytes("Z");
    }

    pub fn bytes(self: *const PathBuilder) []const u8 {
        return self.buf.items;
    }
};

// ---------------------------------------------------------------------------
// Drawing Encoder with Controls & Deferred `mark_count` Patching
// ---------------------------------------------------------------------------

const ControlEntry = struct {
    name: []const u8,
    spec: union(enum) {
        slider: struct { least: f64, most: f64, now: f64 },
        toggle: bool,
        choice: struct { options: []const []const u8, now: usize },
    },

    fn eql(a: ControlEntry, b: ControlEntry) bool {
        return switch (a.spec) {
            .slider => |sa| switch (b.spec) {
                .slider => |sb| sa.least == sb.least and sa.most == sb.most and sa.now == sb.now,
                else => false,
            },
            .toggle => |ta| switch (b.spec) {
                .toggle => |tb| ta == tb,
                else => false,
            },
            .choice => |ca| switch (b.spec) {
                .choice => |cb| blk: {
                    if (ca.now != cb.now or ca.options.len != cb.options.len) break :blk false;
                    for (ca.options, cb.options) |oa, ob| {
                        if (!std.mem.eql(u8, oa, ob)) break :blk false;
                    }
                    break :blk true;
                },
                else => false,
            },
        };
    }
};

const GroupFrame = struct {
    count_off: usize,
    count: u32,
};

fn bufAppend(list: *std.ArrayList(u8), data: []const u8) void {
    list.appendSlice(allocator, data) catch {
        recordPanic("out of wasm linear memory");
        @trap();
    };
}

fn bufByte(list: *std.ArrayList(u8), b: u8) void {
    list.append(allocator, b) catch {
        recordPanic("out of wasm linear memory");
        @trap();
    };
}

fn bufU32(list: *std.ArrayList(u8), v: u32) void {
    var tmp: [4]u8 = undefined;
    std.mem.writeInt(u32, &tmp, v, .little);
    bufAppend(list, &tmp);
}

fn bufI128(list: *std.ArrayList(u8), v: i128) void {
    var tmp: [16]u8 = undefined;
    std.mem.writeInt(i128, &tmp, v, .little);
    bufAppend(list, &tmp);
}

fn bufF64(list: *std.ArrayList(u8), v: f64) void {
    var tmp: [8]u8 = undefined;
    std.mem.writeInt(u64, &tmp, @bitCast(v), .little);
    bufAppend(list, &tmp);
}

fn bufStr(list: *std.ArrayList(u8), s: []const u8) void {
    bufU32(list, @intCast(s.len));
    bufAppend(list, s);
}

fn packSlice(bytes: []const u8) u64 {
    return (@as(u64, @intFromPtr(bytes.ptr)) << 32) | @as(u64, bytes.len);
}

pub fn err(msg: []const u8) u64 {
    var out: std.ArrayList(u8) = .empty;
    bufByte(&out, 1);
    bufAppend(&out, msg);
    return packSlice(out.items);
}

pub const Drawing = struct {
    body: std.ArrayList(u8) = .empty,
    stack: [max_depth + 2]GroupFrame = undefined,
    depth: usize = 0,
    controls: [max_controls]ControlEntry = undefined,
    control_count: usize = 0,
    err_msg: ?[]const u8 = null,

    pub fn init() Drawing {
        return .{};
    }

    fn setErr(self: *Drawing, msg: []const u8) void {
        if (self.err_msg == null) self.err_msg = msg;
    }

    fn registerControl(self: *Drawing, entry: ControlEntry) void {
        for (self.controls[0..self.control_count]) |existing| {
            if (std.mem.eql(u8, existing.name, entry.name)) {
                if (!existing.eql(entry)) {
                    self.setErr("two different controls share the same name");
                }
                return;
            }
        }
        if (self.control_count >= max_controls) {
            self.setErr("too many controls");
            return;
        }
        self.controls[self.control_count] = entry;
        self.control_count += 1;
    }

    pub fn slider(self: *Drawing, ctx: *const Context, name: []const u8, least: f64, most: f64, start: f64) f64 {
        if (!std.math.isFinite(least) or !std.math.isFinite(most) or !std.math.isFinite(start) or !(least <= start and start <= most)) {
            self.setErr("invalid slider range or start value");
            return start;
        }
        var now = start;
        if (ctx.controls) |ctrls| {
            if (ctrls.get(name)) |v| {
                if (v.asF64()) |held| {
                    if (std.math.isFinite(held)) now = held;
                }
            }
        }
        now = std.math.clamp(now, least, most);
        if (least < most) {
            self.registerControl(.{
                .name = name,
                .spec = .{ .slider = .{ .least = least, .most = most, .now = now } },
            });
        }
        return now;
    }

    pub fn toggle(self: *Drawing, ctx: *const Context, name: []const u8, start: bool) bool {
        var now = start;
        if (ctx.controls) |ctrls| {
            if (ctrls.get(name)) |v| {
                if (v.asBool()) |held| now = held;
            }
        }
        self.registerControl(.{
            .name = name,
            .spec = .{ .toggle = now },
        });
        return now;
    }

    pub fn choice(self: *Drawing, ctx: *const Context, name: []const u8, options: []const []const u8) usize {
        if (options.len == 0 or options.len > max_choices) {
            self.setErr("choice control must have 1 to 32 options");
            return 0;
        }
        var now: usize = 0;
        if (ctx.controls) |ctrls| {
            if (ctrls.get(name)) |v| {
                if (v.asStr()) |held| {
                    for (options, 0..) |opt, idx| {
                        if (std.mem.eql(u8, held, opt)) {
                            now = idx;
                            break;
                        }
                    }
                }
            }
        }
        self.registerControl(.{
            .name = name,
            .spec = .{ .choice = .{ .options = options, .now = now } },
        });
        return now;
    }

    pub fn beginDrawing(self: *Drawing, width: f64, height: f64, caption: ?[]const u8) void {
        self.body.clearRetainingCapacity();
        self.depth = 0;
        bufByte(&self.body, 0); // tag = Drawing
        bufF64(&self.body, width);
        bufF64(&self.body, height);
        if (caption) |c| {
            bufByte(&self.body, 1);
            bufStr(&self.body, c);
        } else {
            bufByte(&self.body, 0);
        }
        const count_off = self.body.items.len;
        bufU32(&self.body, 0); // patched in finish()
        self.stack[0] = .{ .count_off = count_off, .count = 0 };
        self.depth = 1;
    }

    fn writeLook(self: *Drawing, look: Look, is_closed_shape: bool) void {
        const seen = look.fill != null or look.stroke != null;
        const is_time = look.meaning == .time;
        const is_invisible_row_hit = !seen and switch (look.meaning) {
            .shows => |p| std.mem.startsWith(u8, p, "rows["),
            else => false,
        };

        // Fill
        if (look.fill) |fill| {
            bufByte(&self.body, 1);
            bufU32(&self.body, fill);
        } else if (is_closed_shape and !is_time and !is_invisible_row_hit) {
            bufByte(&self.body, 1);
            bufU32(&self.body, if (seen) COLOR_NONE else COLOR_TRANSPARENT);
        } else {
            bufByte(&self.body, 0);
        }

        // Stroke
        if (look.stroke) |s| {
            bufByte(&self.body, 1);
            bufU32(&self.body, s.color);
        } else {
            bufByte(&self.body, 0);
        }

        // Stroke width (omit when default 1.0, matching Rust SDK)
        if (look.stroke) |s| {
            if (s.width != 1.0) {
                bufByte(&self.body, 1);
                bufF64(&self.body, s.width);
            } else {
                bufByte(&self.body, 0);
            }
        } else {
            bufByte(&self.body, 0);
        }

        // Opacity
        if (look.opacity) |op| {
            bufByte(&self.body, 1);
            bufF64(&self.body, op);
        } else {
            bufByte(&self.body, 0);
        }

        // Dash array
        if (look.stroke) |s| {
            bufU32(&self.body, @intCast(s.dashes.len));
            for (s.dashes) |d| bufF64(&self.body, d);
        } else {
            bufU32(&self.body, 0);
        }

        // Tooltip
        if (look.tooltip) |tip| {
            bufByte(&self.body, 1);
            bufStr(&self.body, tip);
        } else {
            bufByte(&self.body, 0);
        }

        // Meaning
        switch (look.meaning) {
            .none => bufByte(&self.body, 0),
            .shows => |select_path| {
                if (select_path.len > 0) {
                    bufByte(&self.body, 1);
                    bufStr(&self.body, select_path);
                } else {
                    bufByte(&self.body, 0);
                }
            },
            .time => |range| {
                bufByte(&self.body, 2);
                bufI128(&self.body, range.start);
                bufI128(&self.body, range.end);
            },
        }
    }

    fn bump(self: *Drawing) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.stack[self.depth - 1].count += 1;
    }

    /// Shape 0: Rect
    pub fn rect(self: *Drawing, x: f64, y: f64, width: f64, height: f64, radius: f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, true);
        bufByte(&self.body, 0);
        bufF64(&self.body, x);
        bufF64(&self.body, y);
        bufF64(&self.body, width);
        bufF64(&self.body, height);
        bufF64(&self.body, radius);
        self.bump();
    }

    pub fn rectTime(self: *Drawing, x: f64, y: f64, width: f64, height: f64, start_ns: i128, end_ns: i128) void {
        self.rect(x, y, width, height, 0.0, .{
            .meaning = .{ .time = .{ .start = start_ns, .end = end_ns } },
        });
    }

    /// Shape 1: Circle / Dot
    pub fn circle(self: *Drawing, cx: f64, cy: f64, r: f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, true);
        bufByte(&self.body, 1);
        bufF64(&self.body, cx);
        bufF64(&self.body, cy);
        bufF64(&self.body, r);
        self.bump();
    }

    pub fn dot(self: *Drawing, x: f64, y: f64, size: f64, look: Look) void {
        self.circle(x, y, size * 0.5, look);
    }

    /// Shape 4: Polygon
    pub fn polygon(self: *Drawing, points: []const [2]f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        if (points.len < 3) {
            self.setErr("polygon requires at least 3 points");
            return;
        }
        self.writeLook(look, true);
        bufByte(&self.body, 4);
        bufU32(&self.body, @intCast(points.len * 2));
        for (points) |pt| {
            bufF64(&self.body, pt[0]);
            bufF64(&self.body, pt[1]);
        }
        self.bump();
    }

    fn emitArrowhead(self: *Drawing, from: [2]f64, to: [2]f64, look: Look) void {
        const stroke = look.stroke orelse return;
        const dx = to[0] - from[0];
        const dy = to[1] - from[1];
        const length = @max(std.math.hypot(dx, dy), 1e-9);
        const ux = dx / length;
        const uy = dy / length;
        const size = 4.0 + stroke.width * 2.0;
        const back = [2]f64{ to[0] - ux * size, to[1] - uy * size };
        const half = size * 0.5;
        const tri = [3][2]f64{
            to,
            .{ back[0] - uy * half, back[1] + ux * half },
            .{ back[0] + uy * half, back[1] - ux * half },
        };
        self.polygon(&tri, .{
            .fill = stroke.color,
            .opacity = look.opacity,
        });
    }

    /// Shape 2: Line (2-point)
    pub fn line(self: *Drawing, x1: f64, y1: f64, x2: f64, y2: f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, false);
        bufByte(&self.body, 2);
        bufF64(&self.body, x1);
        bufF64(&self.body, y1);
        bufF64(&self.body, x2);
        bufF64(&self.body, y2);
        self.bump();
    }

    pub fn lineArrow(self: *Drawing, x1: f64, y1: f64, x2: f64, y2: f64, look: Look) void {
        self.emitArrowhead(.{ x1, y1 }, .{ x2, y2 }, look);
        self.line(x1, y1, x2, y2, look);
    }

    /// Shape 3: Polyline (emits Line tag=2 when points.len==2, matching Rust SDK)
    pub fn polyline(self: *Drawing, points: []const [2]f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        if (points.len < 2) {
            self.setErr("polyline requires at least 2 points");
            return;
        }
        if (points.len == 2) {
            self.line(points[0][0], points[0][1], points[1][0], points[1][1], look);
            return;
        }
        self.writeLook(look, false);
        bufByte(&self.body, 3);
        bufU32(&self.body, @intCast(points.len * 2));
        for (points) |pt| {
            bufF64(&self.body, pt[0]);
            bufF64(&self.body, pt[1]);
        }
        self.bump();
    }

    pub fn polylineArrow(self: *Drawing, points: []const [2]f64, look: Look) void {
        if (points.len >= 2) {
            self.emitArrowhead(points[points.len - 2], points[points.len - 1], look);
        }
        self.polyline(points, look);
    }

    /// Shape 5: Path
    pub fn pathRaw(self: *Drawing, svg_d: []const u8, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, true);
        bufByte(&self.body, 5);
        bufStr(&self.body, svg_d);
        self.bump();
    }

    pub fn path(self: *Drawing, pb: *const PathBuilder, look: Look) void {
        self.pathRaw(pb.bytes(), look);
    }

    /// Shape 6: Text
    pub fn text(self: *Drawing, x: f64, y: f64, content: []const u8, opts: TextOpts, look: Look) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, false);
        bufByte(&self.body, 6);
        bufF64(&self.body, x);
        bufF64(&self.body, y);
        bufStr(&self.body, content);
        bufF64(&self.body, opts.size);
        bufU32(&self.body, opts.weight);
        const anchor_code: u8 = switch (opts.anchor) {
            .left, .baseline_left => 0,
            .center, .baseline_center => 1,
            .right, .baseline_right => 2,
        };
        const middle: u8 = switch (opts.anchor) {
            .left, .center, .right => 8,
            .baseline_left, .baseline_center, .baseline_right => 0,
        };
        const mono_bit: u8 = if (opts.mono) 1 else 0;
        bufByte(&self.body, mono_bit | (anchor_code << 1) | middle);
        self.bump();
    }

    /// Shape 7: Group (nested marks with deferred count patching)
    pub fn beginGroup(self: *Drawing, x: f64, y: f64, look: Look) void {
        if (self.depth == 0) {
            self.setErr("group added before beginDrawing");
            return;
        }
        if (self.depth > max_depth) {
            self.setErr("groups nest deeper than 32");
            return;
        }
        self.writeLook(look, false);
        bufByte(&self.body, 7);
        bufF64(&self.body, x);
        bufF64(&self.body, y);
        const count_off = self.body.items.len;
        bufU32(&self.body, 0); // patched in endGroup()
        self.stack[self.depth] = .{ .count_off = count_off, .count = 0 };
        self.depth += 1;
    }

    pub fn endGroup(self: *Drawing) void {
        if (self.depth <= 1) {
            self.setErr("endGroup without matching beginGroup");
            return;
        }
        self.depth -= 1;
        const frame = self.stack[self.depth];
        std.mem.writeInt(u32, self.body.items[frame.count_off..][0..4], frame.count, .little);
        self.stack[self.depth - 1].count += 1;
    }

    /// Shape 8: Image (RGBA pixel buffer + smooth flag)
    pub fn image(
        self: *Drawing,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        columns: u32,
        rows: u32,
        smooth: bool,
        rgba_bytes: []const u8,
        look: Look,
    ) void {
        if (self.depth == 0) {
            self.setErr("shape added before beginDrawing");
            return;
        }
        self.writeLook(look, false);
        bufByte(&self.body, 8);
        bufF64(&self.body, x);
        bufF64(&self.body, y);
        bufF64(&self.body, width);
        bufF64(&self.body, height);
        bufU32(&self.body, columns);
        bufU32(&self.body, rows);
        bufByte(&self.body, if (smooth) 1 else 0);
        bufStr(&self.body, rgba_bytes);
        self.bump();
    }

    fn writeControls(self: *const Drawing, out: *std.ArrayList(u8)) void {
        bufByte(out, 2); // tag = Controls
        bufU32(out, @intCast(self.control_count));
        for (self.controls[0..self.control_count]) |ctrl| {
            bufStr(out, ctrl.name);
            switch (ctrl.spec) {
                .slider => |s| {
                    bufByte(out, 0);
                    bufF64(out, s.least);
                    bufF64(out, s.most);
                    bufF64(out, s.now);
                },
                .toggle => |now| {
                    bufByte(out, 1);
                    bufByte(out, if (now) 1 else 0);
                },
                .choice => |c| {
                    bufByte(out, 2);
                    bufU32(out, @intCast(c.now));
                    bufU32(out, @intCast(c.options.len));
                    for (c.options) |opt| bufStr(out, opt);
                },
            }
        }
    }

    pub fn finishError(self: *const Drawing, msg: []const u8) u64 {
        var out: std.ArrayList(u8) = .empty;
        if (self.control_count > 0) {
            self.writeControls(&out);
        }
        bufByte(&out, 1); // tag = Error
        bufAppend(&out, msg);
        return packSlice(out.items);
    }

    pub fn finish(self: *Drawing) u64 {
        if (self.err_msg) |msg| return self.finishError(msg);
        if (self.depth == 0) return self.finishError("finish called without beginDrawing");
        if (self.depth != 1) return self.finishError("unclosed group before finish");
        const root = self.stack[0];
        std.mem.writeInt(u32, self.body.items[root.count_off..][0..4], root.count, .little);
        if (self.control_count == 0) {
            return packSlice(self.body.items);
        }
        var out: std.ArrayList(u8) = .empty;
        self.writeControls(&out);
        bufAppend(&out, self.body.items);
        return packSlice(out.items);
    }
};
