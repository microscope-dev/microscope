// Calls into Phobos, which calls back at each `INTO` line.
import std.algorithm : filter, map, sort, sum;
import std.array : array, replicate;
import std.conv : to;
import std.stdio : writeln;

struct Point {
    int x;

    string toString() const {
        return x.to!string; // INTO: toString
    }
}

bool descending(int a, int b) {
    return a > b; // INTO: comparison
}

int main() {
    int[] numbers = [3, 1, 2]; // STEP: begin
    sort!descending(numbers);
    auto odd = numbers.filter!((x) {
        return x % 2 == 1; // INTO: filter
    }).array;
    auto doubled = odd.map!((x) {
        return x * 2; // INTO: map
    }).sum;

    int[string] names;
    names["one"] = doubled;
    writeln(Point(names["one"]), replicate("ab", 3));
    return doubled == 8 ? 0 : 1; // INTO: last
}
