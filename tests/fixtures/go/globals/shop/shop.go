// Package shop has names that another package has too.
package shop

// Level is a kind of number.
type Level int

// Limit is a constant.
const Limit Level = 10

// ShopLimit is an untyped constant.
const ShopLimit = 20

// TypedLimit is a constant with a predeclared Go type.
const TypedLimit int = 30

// Stock has the name of a parameter.
var Stock = 5

var packageValue int64 = 6

// Check reads the package's variables.
//
//go:noinline
func Check(Stock int) int64 {
	return int64(Stock) + int64(Limit) + packageValue
}
