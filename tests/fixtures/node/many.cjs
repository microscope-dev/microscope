// Writes COUNT scripts to DIRECTORY, then loads them all and prints how many milliseconds that took.
// KIND is `plain`, `mapped` for scripts with source maps, `functions` for scripts that begin with
// a function that is called often, or `modules` for ES modules that one other module imports.
const fs = require('node:fs');
const path = require('node:path');

const [directory, count, kind] = process.argv.slice(2);
const extension = kind === 'modules' ? 'mjs' : 'js';
const files = Array.from({ length: Number(count) }, (_, index) =>
  path.join(directory, `${kind}${index}.${extension}`),
);
for (const [index, file] of files.entries()) {
  let text = `const k = ${index};\nmodule.exports = (n) => n + k;\n`;
  if (kind === 'functions') {
    text = `function add(n) { return n + ${index}; }\nmodule.exports = add;\n`;
  }
  if (kind === 'modules') {
    text = `const k = ${index};\nexport default (n) => n + k;\n`;
  }
  if (kind === 'mapped') {
    const map = { version: 3, sources: [`${kind}${index}.ts`], names: [], mappings: 'AAAA;AACA' };
    fs.writeFileSync(`${file}.map`, JSON.stringify(map));
    text += `//# sourceMappingURL=${path.basename(file)}.map\n`;
  }
  fs.writeFileSync(file, text);
}
const importer = path.join(directory, 'importer.mjs');
fs.writeFileSync(
  importer,
  files.map((file, index) => `export { default as add${index} } from '${file}';\n`).join(''),
);

async function load() {
  return kind === 'modules'
    ? Object.values(await import(importer))
    : files.map((file) => require(file));
}

const started = performance.now();
load().then((loaded) => {
  let sum = 0;
  for (let turn = 0; turn < 20; turn += 1) {
    for (const add of loaded) {
      sum = add(sum);
    }
  }
  console.log(`loaded in ${performance.now() - started} ms`);
});
