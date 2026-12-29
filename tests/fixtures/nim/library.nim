## Calls into the standard library, which calls back at each `INTO` line.
import std/[algorithm, hashes, sequtils, strutils, tables]

type Point = object
  x: int

proc hash(point: Point): Hash =
  result = hash(point.x) # INTO: hash

proc `$`(point: Point): string =
  result = "<" & $point.x & ">" # INTO: string

proc descending(a, b: int): int =
  result = b - a # INTO: comparison

proc odd(x: int): bool =
  result = x mod 2 == 1 # INTO: filter

proc main() =
  var numbers = @[3, 1, 2] # STEP: begin
  numbers.sort(descending)
  let odds = numbers.filter(odd)

  var names = initTable[Point, int]()
  names[Point(x: 1)] = odds.len
  echo Point(x: 2), "ab".repeat(3)
  doAssert names.len == 1 # INTO: last

main()
