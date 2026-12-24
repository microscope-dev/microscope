// Writes COUNT scripts to DIRECTORY, then loads them all and prints how many milliseconds that took.
// KIND is `plain`, `mapped` for scripts with source maps, or `functions` for scripts that begin
// with a function that is called often.
const fs = require('node:fs');
const path = require('node:path');

const [directory, count, kind] = process.argv.slice(2);
const files = Array.from({ length: Number(count) }, (_, index) => path.join(directory, `${kind}${index}.js`));
for (const [index, file] of files.entries()) {
  let text = `const k = ${index};\nmodule.exports = (n) => n + k;\n`;
  if (kind === 'functions') {
    text = `function add(n) { return n + ${index}; }\nmodule.exports = add;\n`;
  }
  if (kind === 'mapped') {
    const map = { version: 3, sources: [`${kind}${index}.ts`], names: [], mappings: 'AAAA;AACA' };
    fs.writeFileSync(`${file}.map`, JSON.stringify(map));
    text += `//# sourceMappingURL=${path.basename(file)}.map\n`;
  }
  fs.writeFileSync(file, text);
}

const started = performance.now();
const loaded = files.map((file) => require(file));
let sum = 0;
for (let turn = 0; turn < 20; turn += 1) {
  for (const add of loaded) {
    sum = add(sum);
  }
}
console.log(`loaded in ${performance.now() - started} ms`);
