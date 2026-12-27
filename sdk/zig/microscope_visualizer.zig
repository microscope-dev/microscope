//! SPDX-License-Identifier: MIT OR Apache-2.0
//! Freestanding Zig SDK for Microscope Wasm visualizers (microscope_visual_v1).
//!
//! Compile with:
//!   zig build-exe -target wasm32-freestanding -O ReleaseSmall -fno-entry -rdynamic \
//!     --stack 65536 --dep microscope_visualizer \
//!     -Mroot=my_viz.zig -Mmicroscope_visualizer=sdk/zig/microscope_visualizer.zig \
//!     -femit-bin=my_viz.wasm

const std = @import("std");

pub const input_cap: usize = 256 * 1024;
pub const output_cap: usize = 256 * 1024;

var input_buf: [input_cap]u8 = undefined;
var input_len: usize = 0;
var output_buf: [output_cap]u8 = undefined;

pub fn inputBytes() []const u8 {
    return input_buf[0..input_len];
}

pub fn namesSection(comptime names: []const u8) []const u8 {
    return ".section .custom_section.microscope.visualizers,\"\",@\n.ascii \"" ++ names ++ "\\n\"\n.text\n";
}

pub export fn reserve(bytes: u32) u32 {
    if (bytes > input_cap) @trap();
    input_len = bytes;
    return @intCast(@intFromPtr(&input_buf));
}

pub fn rgb(r: u8, g: u8, b: u8) u32 {
    return (@as(u32, r) << 16) | (@as(u32, g) << 8) | @as(u32, b);
}

pub const Writer = struct {
    len: usize = 0,
    overflow: bool = false,

    pub fn init() Writer {
        return .{};
    }

    pub fn writeSlice(self: *Writer, bytes: []const u8) void {
        if (self.overflow or bytes.len > output_cap - self.len) {
            self.overflow = true;
            return;
        }
        @memcpy(output_buf[self.len..][0..bytes.len], bytes);
        self.len += bytes.len;
    }

    pub fn byte(self: *Writer, b: u8) void {
        self.writeSlice(&.{b});
    }

    pub fn u32le(self: *Writer, v: u32) void {
        var buf: [4]u8 = undefined;
        std.mem.writeInt(u32, &buf, v, .little);
        self.writeSlice(&buf);
    }

    pub fn f64le(self: *Writer, v: f64) void {
        var buf: [8]u8 = undefined;
        std.mem.writeInt(u64, &buf, @bitCast(v), .little);
        self.writeSlice(&buf);
    }

    pub fn str(self: *Writer, s: []const u8) void {
        self.u32le(@intCast(s.len));
        self.writeSlice(s);
    }

    pub fn beginDrawing(self: *Writer, width: f64, height: f64, caption: ?[]const u8, mark_count: u32) void {
        self.len = 0;
        self.overflow = false;
        self.byte(0);
        self.f64le(width);
        self.f64le(height);
        if (caption) |c| {
            self.byte(1);
            self.str(c);
        } else {
            self.byte(0);
        }
        self.u32le(mark_count);
    }

    pub fn rect(
        self: *Writer,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        radius: f64,
        fill_rgb: u32,
        tooltip: ?[]const u8,
        shows: ?[]const u8,
    ) void {
        self.byte(1);
        self.u32le(fill_rgb);
        self.byte(0); // no stroke
        self.byte(0); // no stroke_width
        self.byte(0); // no opacity
        self.u32le(0); // no dash
        if (tooltip) |t| {
            self.byte(1);
            self.str(t);
        } else {
            self.byte(0);
        }
        if (shows) |p| {
            self.byte(1);
            self.str(p);
        } else {
            self.byte(0);
        }
        self.byte(0); // Rect
        self.f64le(x);
        self.f64le(y);
        self.f64le(width);
        self.f64le(height);
        self.f64le(radius);
    }

    pub fn text(self: *Writer, x: f64, y: f64, label: []const u8, size: f64, fill_rgb: u32) void {
        self.byte(1);
        self.u32le(fill_rgb);
        self.byte(0);
        self.byte(0);
        self.byte(0);
        self.u32le(0);
        self.byte(0); // no tooltip
        self.byte(0); // no meaning
        self.byte(6); // Text
        self.f64le(x);
        self.f64le(y);
        self.str(label);
        self.f64le(size);
        self.u32le(0); // default weight
        self.byte(8); // middle baseline, start anchor, sans
    }

    pub fn err(self: *Writer, msg: []const u8) u64 {
        self.len = 0;
        self.overflow = false;
        self.byte(1);
        self.writeSlice(msg);
        return self.finish();
    }

    pub fn finish(self: *const Writer) u64 {
        if (self.overflow) {
            const msg = "\x01output buffer overflow";
            return (@as(u64, @intFromPtr(msg.ptr)) << 32) | @as(u64, msg.len);
        }
        return (@as(u64, @intFromPtr(&output_buf)) << 32) | @as(u64, self.len);
    }
};
