// Writes scripts with source maps to the directory it is given and loads each one another way.
import fs from 'node:fs';
import { createRequire, register } from 'node:module';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import vm from 'node:vm';
import { Worker } from 'node:worker_threads';

const directory = process.argv[2];
const require = createRequire(import.meta.url);
const AsyncFunction = (async () => {}).constructor;

// Each line of `name`.ts is the same line of the script, `below` lines down.
function text(name, below = 0, first = 'function helper(n) { return n + 1; }', second = 'globalThis.ran = helper(1);') {
  const map = { version: 3, sources: [`${name}.ts`], names: [], mappings: ';'.repeat(below) + 'AAAA;AACA' };
  const url = Buffer.from(JSON.stringify(map)).toString('base64');
  return `${first}\n${second}\n//# sourceMappingURL=data:application/json;base64,${url}\n`;
}

function file(name, extension, first, second) {
  const script = path.join(directory, name + extension);
  fs.writeFileSync(script, text(name, 0, first, second));
  return script;
}

// Scripts that load one another, each on its first line.
const NESTED = 4;
for (let index = 0; index < NESTED; index += 1) {
  const first = index + 1 < NESTED ? `require('./nested${index + 1}.js');` : `globalThis.innermost = ${index};`;
  file(`nested${index}`, '.js', first, `globalThis.ran = ${index};`);
}

const waysToLoad = {
  required: (name) => require(file(name, '.js')),
  imported: (name) => import(pathToFileURL(file(name, '.mjs'))),
  required_module: (name) => require(file(name, '.mjs')),
  compiled: (name) => vm.compileFunction(text(name), [], { filename: path.join(directory, `${name}.js`) })(),
  // A loader's hook gives Node the text of a CommonJS module.
  hooked: (name) => {
    const source = JSON.stringify(text(name));
    const hook = `export const load = (url, context, next) => url.endsWith('/${name}.js')
      ? { format: 'commonjs', shortCircuit: true, source: ${source} } : next(url, context);`;
    register(`data:text/javascript,${encodeURIComponent(hook)}`);
    return import(pathToFileURL(file(name, '.js')));
  },
  // `new Function` puts two lines above the text. A script may name itself by a path or a URL.
  named: (name) => new Function(`${text(name, 2)}//# sourceURL=${directory}/${name}.js\n`)(),
  generated: (name) => new AsyncFunction(`${text(name, 2)}//# sourceURL=file://${directory}/${name}.js\n`)(),
  source_module: async (name) => {
    const module = new vm.SourceTextModule(text(name), { identifier: `file://${directory}/${name}.mjs` });
    await module.link(() => {});
    await module.evaluate();
  },
  script: (name) => new vm.Script(text(name), { filename: path.join(directory, `${name}.js`) }).runInThisContext(),
  context: (name) => vm.runInNewContext(text(name), {}, { filename: path.join(directory, `${name}.js`) }),
  worker: (name) => new Promise((done) => new Worker(file(name, '.js')).on('exit', done)),
};

const names = process.argv.slice(3);
debugger; // BEGIN
for (const name of names) {
  if (name === 'nested') {
    Object.keys(require.cache).forEach((loaded) => delete require.cache[loaded]);
    require(path.join(directory, 'nested0.js')); // REQUIRE
    await import(pathToFileURL(path.join(directory, 'nested0.js'))); // IMPORT
    globalThis.loaded = true; // LOADED
    continue;
  }
  await waysToLoad[name](name);
}
