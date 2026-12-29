// Calls into the core library, which calls back at each `INTO` line.
package main

import "core:fmt"
import "core:slice"
import "core:strings"

descending :: proc(a, b: int) -> bool {
	return a > b // INTO: comparison
}

is_odd :: proc(x: int) -> bool {
	return x % 2 == 1 // INTO: filter
}

double :: proc(x: int) -> int {
	return x * 2 // INTO: map
}

main :: proc() {
	numbers := []int{3, 1, 2} // STEP: begin
	slice.sort_by(numbers, descending)
	odd := slice.filter(numbers, is_odd)
	doubled := slice.mapper(odd, double)

	names := make(map[string]int)
	names["one"] = len(doubled)

	text := strings.repeat("ab", 3)
	fmt.println(text, names["one"])
	assert(len(text) == 6) // INTO: last
}
