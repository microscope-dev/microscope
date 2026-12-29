//! Calls into the standard library, which calls back at each `INTO` line.
const std = @import("std");

const Point = struct {
    x: i32,

    pub fn format(self: Point, writer: *std.Io.Writer) std.Io.Writer.Error!void {
        try writer.print("{d}", .{self.x}); // INTO: format
    }
};

const ByValue = struct {
    pub fn hash(_: ByValue, key: i32) u64 {
        return @intCast(key); // INTO: hash
    }

    pub fn eql(_: ByValue, a: i32, b: i32) bool {
        return a == b; // INTO: equality
    }
};

fn descending(_: void, a: i32, b: i32) bool {
    return a > b; // INTO: comparison
}

pub fn main() !void {
    const allocator = std.heap.page_allocator;
    var numbers = [_]i32{ 3, 1, 2 }; // STEP: begin
    std.mem.sort(i32, &numbers, {}, descending);

    var list: std.ArrayList(i32) = .empty;
    try list.appendSlice(allocator, &numbers);

    var names: std.HashMapUnmanaged(i32, i32, ByValue, 80) = .empty;
    try names.putContext(allocator, 1, 2, .{});
    try names.putContext(allocator, 1, 3, .{});

    var buffer: [32]u8 = undefined;
    const text = try std.fmt.bufPrint(&buffer, "{f}", .{Point{ .x = numbers[0] }});
    if (text.len != 1 or list.items.len != 3) return error.Unexpected; // INTO: last
}
