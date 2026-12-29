package main

import (
	"errors"
	"fmt"
	"math"
	"runtime"
	"strings"
)

type inner struct {
	s  int16
	ll int64
}

type Base struct {
	W      int
	shared int
}

type Side struct {
	shared int
	Q      int
}

type deep struct {
	Z int
	W int
}

type Middle struct {
	deep
	M int
}

type node struct {
	Base
	*Middle
	Side
	own int
}

type refused string

func (r refused) Error() string { return string(r) }

type code int

func (c code) Error() string { return "code" }

type ratio struct{ value float64 }

type failures struct {
	none    error
	full    error
	same    error
	other   error
	typed   error
	code    error
	code2   error
	code3   error
	word    error
	word2   error
	word3   error
	empty   any
	plain   any
	ratio   any
	ratio2  any
	wrapped any
}

type fixture struct {
	fails   failures
	small   int8
	byte_   uint8
	count   int
	inner   inner
	arr     [4]int32
	slice   []int32
	room    []int32
	text    string
	essay   string
	who     string
	ptr     *int32
	nothing *int32
	flag    bool
	real    float64
	node    node
	ages    map[string]int
	squares map[int]int
	spots   map[inner]int
	queue   chan int
}

//go:noinline
func barrier(f *fixture) {
	runtime.KeepAlive(f)
}

func expect(expression, kind string, value any) {
	fmt.Printf("EXPECT\t%s\t%s\t%v\n", expression, kind, value)
}

func main() {
	f := &fixture{
		small: -100,
		byte_: 250,
		count: -70000,
		inner: inner{s: -12, ll: 123456789012},
		arr:   [4]int32{10, 20, 30, 40},
		slice: []int32{7, 8, 9},
		room:  make([]int32, 3, 10),
		text:  "hello",
		essay: strings.Repeat("abcdefghij", 100),
		who:   "ann",
		flag:  true,
		real:  2.75,
		node: node{
			Base:   Base{W: 5, shared: 1},
			Middle: &Middle{deep: deep{Z: 7, W: 9}, M: 8},
			Side:   Side{shared: 2, Q: 3},
			own:    4,
		},
		ages:    map[string]int{"ann": 30, "bob": 41},
		squares: map[int]int{},
		spots:   map[inner]int{{1, 2}: 7},
		queue:   make(chan int, 4),
	}

	for index := 1; index <= 40; index++ {
		f.squares[index] = index * index
	}
	f.queue <- 1
	f.ptr = &f.arr[2]
	expect("f.small", "int", f.small)
	expect("f.byte_ + 10", "int", int(f.byte_)+10)
	expect("f.count * 2", "int", f.count*2)
	expect("f.inner.ll", "int", f.inner.ll)
	expect("f.arr[3]", "int", f.arr[3])
	expect("f.slice[1]", "int", f.slice[1])
	expect("len(f.slice)", "int", len(f.slice))
	expect(`f.text == "hello"`, "bool", f.text == "hello")
	expect("len(f.text)", "int", len(f.text))
	expect("*f.ptr", "int", *f.ptr)
	expect("f.flag", "bool", f.flag)
	expect("f.real * 2", "f64", fmt.Sprintf("%#x", math.Float64bits(f.real*2)))

	expect("f.ptr != nil", "bool", f.ptr != nil)
	expect("f.nothing == nil", "bool", f.nothing == nil)

	expect("cap(f.arr)", "int", cap(f.arr))
	expect("cap(f.slice)", "int", cap(f.slice))
	expect("cap(f.room)", "int", cap(f.room))
	expect("len(f.room)", "int", len(f.room))
	expect("cap(f.queue)", "int", cap(f.queue))
	expect("len(f.queue)", "int", len(f.queue))

	expect("f.node.W", "int", f.node.W)
	expect("f.node.Q", "int", f.node.Q)
	expect("f.node.M", "int", f.node.M)
	expect("f.node.Z", "int", f.node.Z)
	expect("f.node.Middle.W", "int", f.node.Middle.W)
	expect("f.node.own + f.node.Base.shared", "int", f.node.own+f.node.Base.shared)
	expect("f.node.shared", "error", "ambiguous-name")

	expect("f.arr[1:3]", "range", rangeText(f.arr[1:3]))
	expect("f.slice[1:]", "range", rangeText(f.slice[1:]))
	expect("f.slice[:2]", "range", rangeText(f.slice[:2]))
	expect("f.text[1:3]", "text", f.text[1:3])
	expect(`f.text[1:] == "ello"`, "bool", f.text[1:] == "ello")
	expect("len(f.text[2:])", "int", len(f.text[2:]))
	expect("f.essay[995:]", "text", f.essay[995:])
	expect("f.essay[500:503]", "text", f.essay[500:503])
	if 9 > len(f.text) {
		expect("f.text[2:9]", "error", "bounds")
	}
	if 4 > len(f.slice) {
		expect("f.slice[1:4]", "error", "bounds")
	}

	expect(`f.ages["bob"]`, "int", f.ages["bob"])
	expect("f.ages[f.who]", "int", f.ages[f.who])
	expect(`f.ages[f.essay[1:2]]`, "error", missing(f.ages, f.essay[1:2]))
	if _, held := f.ages["zed"]; !held {
		expect(`f.ages["zed"]`, "error", "missing-key")
	}
	expect("f.squares[3]", "int", f.squares[3])
	expect("f.squares[40] + f.squares[1]", "int", f.squares[40]+f.squares[1])
	expect("f.squares[2.0]", "int", f.squares[int(2.0)])
	expect(`f.squares["3"]`, "error", "type")

	expect("f.spots[1, 2]", "error", "type")
	if _, held := f.squares[0]; !held {
		expect("f.squares[0]", "error", "missing-key")
	}

	f.fails = interfaces()
	for name, value := range map[string]any{
		"none": f.fails.none, "full": f.fails.full, "typed": f.fails.typed,
		"empty": f.fails.empty, "plain": f.fails.plain,
	} {
		expect("f.fails."+name+" == nil", "bool", value == nil)
		expect("nil != f.fails."+name, "bool", value != nil)
	}
	expect("f.fails.full == f.fails.same", "bool", f.fails.full == f.fails.same)
	expect("f.fails.full != f.fails.other", "bool", f.fails.full != f.fails.other)
	expect("f.fails.full == f.fails.none", "bool", f.fails.full == f.fails.none)
	expect("f.fails.none == f.fails.empty", "bool", f.fails.none == f.fails.empty)
	expect("f.fails.full == f.fails.typed", "bool", f.fails.full == f.fails.typed)
	expect("f.fails.code == f.fails.code2", "bool", f.fails.code == f.fails.code2)
	expect("f.fails.code == f.fails.code3", "bool", f.fails.code == f.fails.code3)
	expect("f.fails.word == f.fails.word2", "bool", f.fails.word == f.fails.word2)
	expect("f.fails.word == f.fails.word3", "bool", f.fails.word == f.fails.word3)
	expect("f.fails.full == f.fails.wrapped", "bool", f.fails.full == f.fails.wrapped)
	if f.fails.ratio == f.fails.ratio2 {
		// Go calls a function of the type for this, and we do not guess.
		expect("f.fails.ratio == f.fails.ratio2", "error", "unsupported")
	}
	expect("f.fails.full < f.fails.same", "error", "type")
	barrier(f)
	runtime.KeepAlive(f)
}

//go:noinline
func interfaces() failures {
	full := errors.New("full")
	word := "a longer word"
	return failures{
		full: full, same: full, other: errors.New("full"), typed: (*missingError)(nil),
		code: code(3000), code2: code(3000 + len(word) - 13), code3: code(3001),
		word: refused(word), word2: refused(strings.Clone(word)), word3: refused("a longer wire"),
		plain: 7, wrapped: full, ratio: ratio{0.5}, ratio2: ratio{float64(len(word)) / 26},
	}
}

type missingError struct{}

func (*missingError) Error() string { return "missing" }

func rangeText(elements []int32) string {
	parts := make([]string, len(elements))
	for index, element := range elements {
		parts[index] = fmt.Sprint(element)
	}
	return strings.Join(parts, ",")
}

func missing(m map[string]int, key string) string {
	if _, held := m[key]; held {
		return "none"
	}
	return "missing-key"
}
