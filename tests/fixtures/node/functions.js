'use strict';
// Calls each function that is marked with its name once, in the order that they are in.
const library = require('./functions_lib.mjs');
const quoted = `function declared() { ${String(1)} }`; // declared() { return 1; }

function declared() { return 1; } // declared
async function awaited() { return 1; } // awaited
function* generated() { yield 1; } // generated
const expression = function () { return 1; }; // expression
const other = function named() { return 1; }; // named
const arrow = () => { return 1; }; // arrow
const short = (n) => n.toString(); // short
let late;
late = () => { return 1; }; // late
const either = quoted.missing || function () { return 1; }; // either
const { fallback = () => { return 1; } } = {}; // fallback
exports.exported = function () { return 1; }; // exported

class Shape {
  constructor() { this.made = 1; } // Shape
  area() { return 1; } // area
  get width() { return 1; } // width
  static unit() { return 1; } // unit
  #secret() { return 1; } // #secret
  reveal() { return this.#secret(); }
  field = () => { return 1; }; // field
}
Shape.prototype.shared = function () { return 1; }; // shared

const object = {
  method() { return 1; }, // method
  value: function () { return 1; }, // value
  'key': () => { return 1; }, // key
};

function outer() {
  const middle = () => {
    function nested() { return 1; } // nested
    return nested();
  };
  return middle();
}

const bundle = {
  './a.js': (module) => {
    const bundled = () => { return 1; }; // bundled
    module.exports = bundled;
  },
};

library.library();
library.constant();
new library.Exported().own();
library.default();
declared();
awaited();
generated().next();
expression();
other();
arrow();
short(1);
late();
either();
fallback();
exports.exported();
const shape = new Shape();
shape.area();
shape.width;
Shape.unit();
shape.reveal();
shape.field();
shape.shared();
object.method();
object.value();
object.key();
outer();
const loaded = {};
bundle['./a.js'](loaded);
loaded.exports();
(function () {
  function called() { return 1; } // called
  called();
})();
eval('function evaluated() { return 1; } evaluated();');
new Function('function constructed() { return 1; } constructed();')();

function added() { return 1; } // is called once there is input
console.log('READY');
process.stdin.once('data', () => {
  process.stdin.destroy();
  added();
});
