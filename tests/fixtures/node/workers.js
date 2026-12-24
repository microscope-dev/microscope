'use strict';
const { Worker, isMainThread, parentPort, workerData } = require('worker_threads');

function crunch(n) {
  const squared = n * n; // CRUNCH
  return squared + 1; // AFTER
}

function risky() {
  try {
    throw new RangeError('in the worker');
  } catch {
    return 0;
  }
}

if (isMainThread) {
  const both = process.argv[2] === 'both';

  const flags = new Int32Array(new SharedArrayBuffer(8));
  const workers = both ? 4 : 1;
  for (let n = 6; n < 6 + workers; n += 1) {
    const worker = new Worker(__filename, { workerData: { n, flags, both } });
    worker.on('message', (value) => console.log('RESULT', value));
    worker.on('exit', (code) => console.log('EXIT', code));
  }
  if (both) {
    while (Atomics.load(flags, 0) < workers) {}
    Atomics.store(flags, 1, 1);
    console.log('MAIN', crunch(2));
  }
} else {
  const { n, flags, both } = workerData;
  risky();
  if (both) {
    Atomics.add(flags, 0, 1);
    while (Atomics.load(flags, 1) === 0) {}
  }
  parentPort.postMessage(crunch(n));
}
