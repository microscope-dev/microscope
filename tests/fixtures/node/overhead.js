'use strict';

const fs = require('node:fs');

function leaf(n) {
  let total = 0;
  for (let i = 0; i < n; i++) total = (total + i * i) % 1000003;
  return total;
}

function middle(n, depth) {
  return depth === 0 ? leaf(n) : middle(n, depth - 1) + 1;
}

function unit() {
  let total = 0;
  for (let i = 0; i < 200; i++) total += middle(1000, 8);
  return total;
}

for (;;) {
  unit();
  fs.writeSync(1, 'done\n');
}
