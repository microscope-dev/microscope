




package main

/*
#include <stdint.h>
#include <unistd.h>

extern int64_t callback(int64_t);

// counts is C's own thread-local storage, beside the runtime's.
static __thread int64_t counts[4];

// leaf doubles a value.
static __attribute__((noinline)) int64_t leaf(int64_t value) {
	int64_t doubled = value * 2; // CGO: leaf
	counts[value & 3] += doubled;
	return doubled;
}

// calls calls back into Go.
static __attribute__((noinline)) int64_t calls(int64_t value) {
	int64_t result = callback(value + 1); // CGO: calls
	return result + 1;
}

// fault writes through a null pointer.
static __attribute__((noinline)) void fault(void) {
	volatile int *volatile pointer = 0;
	*pointer = 1; // CGO: fault
}

// spin_leaf burns CPU and issues a syscall with a frame-pointer-free C frame
// (when built with -O2 -fomit-frame-pointer) so profiling must cross C ->
// runtime.asmcgocall -> Go via DWARF + the BPF Go walker.
static __attribute__((noinline)) int64_t spin_leaf(int64_t rounds) {
	volatile int64_t acc = 0;
	for (int64_t i = 0; i < rounds; i++) {
		uint64_t x = (uint64_t)i * 6364136223846793005ULL + 1442695040888963407ULL;
		for (int j = 0; j < 2000; j++) {
			x ^= x << 13;
			x ^= x >> 7;
			x ^= x << 17;
		}
		acc += (int64_t)(x & 0xff);
		if ((i & 63) == 0) {
			acc += (int64_t)getppid();
		}
	}
	return acc;
}

static __attribute__((noinline)) int64_t spin_work(int64_t rounds) {
	return spin_leaf(rounds) + 1;
}
*/
import "C"

import (
	"fmt"
	"os"
	"strconv"
)


var sink int64

//go:noinline
func runCgoWork(rounds int64) int64 {
	return int64(C.spin_work(C.int64_t(rounds)))
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "spin" {
		rounds := int64(20000)
		if len(os.Args) > 2 {
			if n, err := strconv.ParseInt(os.Args[2], 10, 64); err == nil && n > 0 {
				rounds = n
			}
		}
		sink += runCgoWork(rounds)
		fmt.Println(sink)
		return
	}
	sink += int64(C.leaf(20)) // GO: leaf
	sink += int64(C.calls(4)) // GO: calls
	if len(os.Args) > 1 && os.Args[1] == "fault" {
		C.fault() // GO: fault
	}
	fmt.Println(sink)
}
