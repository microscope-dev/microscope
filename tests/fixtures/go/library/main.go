package main

import (
	"errors"
	"fmt"
	"io"
	"slices"
	"sort"
	"strings"
	"sync"
)

var sink int

type point struct{ x, y int }

func (p point) String() string {
	return "(" + strings.Repeat("x", p.x) + ")" // INTO: stringer
}

type source struct{ left int }

func (s *source) Read(into []byte) (int, error) {
	if s.left == 0 { // INTO: reader
		return 0, io.EOF
	}
	s.left--
	into[0] = 'a'
	return 1, nil
}

func main() {
	numbers := []int{3, 1, 2} // STEP: begin
	sort.Slice(numbers, func(i, j int) bool {
		return numbers[i] < numbers[j] // INTO: sort.Slice
	})
	slices.SortFunc(numbers, func(a, b int) int {
		return b - a // INTO: slices.SortFunc
	})

	fmt.Fprintln(io.Discard, point{1, 2}, len(numbers))
	text, err := io.ReadAll(&source{left: 2})
	sink += len(text) // INTO: after io.ReadAll

	var once sync.Once
	once.Do(func() {
		sink++ // INTO: once.Do
	})

	upper := strings.Map(func(r rune) rune {
		return r - 32 // INTO: strings.Map
	}, "ab")
	if errors.Is(err, io.EOF) || strings.Contains(upper, "C") {
		sink++
	}

	for word := range strings.SplitSeq("a b", " ") {
		sink += len(word) // INTO: iterator
	}
	defer strings.ToUpper("late") // INTO: last
}
