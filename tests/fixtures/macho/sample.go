package main

import "fmt"

type Record struct {
	ID    int64
	Value int64
}

//go:noinline
func leafCompute(r Record, factor int64) int64 {
	return r.ID*factor + r.Value
}

//go:noinline
func middleStep(a, b int64) int64 {
	rec := Record{ID: a, Value: b}
	return leafCompute(rec, 4) + 1
}

func main() {
	fmt.Println(middleStep(11, 22))
}
