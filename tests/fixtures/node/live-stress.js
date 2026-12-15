




































'use strict';

const fs = require('node:fs');
const threads = require('node:worker_threads');
const truth = require('./truth.js');

const [addonPath, fastPath, workers, seconds, stopPath] = threads.isMainThread
  ? process.argv.slice(2)
  : threads.workerData.paths;
const stop = threads.isMainThread
  ? new Int32Array(new SharedArrayBuffer(4))
  : threads.workerData.stop;
const addon = require(addonPath);
const fast = require(fastPath);


const BLOCK_MS = 10;


const PHASE_MS = 400;
const PHASES = 4;

const tid = Number(fs.readlinkSync('/proc/thread-self').split('/').pop());
const cell = new Int32Array(new SharedArrayBuffer(4));
const seen = new Set();
const churned = new Set();
let garbage = [];
let phase = 0;





function first(site) {
  const name = `${site} ${phase} ${tid}`;
  if (seen.has(name)) {
    return null;
  }
  seen.add(name);
  return name;
}



function churn(i, site) {
  const name = `churn-${site} ${phase} ${tid}`;
  if (!churned.has(name)) {
    churned.add(name);
    truth.blocking(name);
  }
  const object = i % 3 === 0 ? {a: i, b: [i, i + 1]} : i % 3 === 1 ? {s: `x${i}`} : [i, 'y', {z: i}];
  garbage.push(object);
  if (garbage.length > 2000) {
    garbage = [];
  }
  return object;
}

function siteWait(i) {
  const name = first('wait'); if (name) truth.blocking(name), Atomics.wait(cell, 0, 0, BLOCK_MS); else Atomics.wait(cell, 0, 0, BLOCK_MS); // sleep-ok: workload
  return churn(i, 'wait');
}

function nestedInner(i) {
  const name = first('nested'); if (name) truth.blocking(name), Atomics.wait(cell, 0, 0, BLOCK_MS); else Atomics.wait(cell, 0, 0, BLOCK_MS); // sleep-ok: workload
  return churn(i, 'nested-inner');
}

function siteNested(i) {
  addon.inspect({}, 'text', function nestedCallback() {
    nestedInner(i);
  });
  return churn(i, 'nested');
}

function reviverInner(i) {
  const name = first('reviver'); if (name) truth.blocking(name), Atomics.wait(cell, 0, 0, BLOCK_MS); else Atomics.wait(cell, 0, 0, BLOCK_MS); // sleep-ok: workload
  return churn(i, 'reviver-inner');
}

function siteReviver(i) {
  JSON.parse('{"a": 1}', function revive(key, value) {
    if (key === 'a') {
      reviverInner(i);
    }
    return value;
  });
  return churn(i, 'reviver');
}

function sortInner(i) {
  const name = first('sort'); if (name) truth.blocking(name), Atomics.wait(cell, 0, 0, BLOCK_MS); else Atomics.wait(cell, 0, 0, BLOCK_MS); // sleep-ok: workload
  return churn(i, 'sort-inner');
}

function siteSort(i) {
  [2, 1].sort(function compare(a, b) {
    sortInner(i);
    return a - b;
  });
  return churn(i, 'sort');
}

function siteFast(i) {
  const name = first('fast'); if (name) truth.blocking(name), fast.nap(BLOCK_MS * 1000); else fast.nap(BLOCK_MS * 1000);
  return churn(i, 'fast');
}

function siteMixed(i) {
  const value = i % 97 === 0 ? `s${i}` : i;
  const name = first('mixed'); if (name) truth.blocking(name), Atomics.wait(cell, 0, 0, BLOCK_MS + 0 * `${value}`.length); else Atomics.wait(cell, 0, 0, BLOCK_MS + 0 * `${value}`.length); // sleep-ok: workload
  return churn(i, 'mixed');
}

const sites = [siteWait, siteNested, siteReviver, siteSort, siteFast, siteMixed];

function phase0(i) {
  return sites[i % sites.length](i);
}

function phase1(i) {
  return sites[i % sites.length](i);
}

function phase2(i) {
  return sites[i % sites.length](i);
}

function phase3(i) {
  return sites[i % sites.length](i);
}

const phases = [phase0, phase1, phase2, phase3];

const HARD_DEADLINE_MS = 90000;

function keepLooping(nowMs, deadline, hardDeadline, ready, i) {
  if (!stopPath) {
    return nowMs < deadline;
  }
  if (Atomics.load(stop, 0) !== 0) {
    return false;
  }
  if (nowMs >= hardDeadline) {
    Atomics.store(stop, 0, 1);
    return false;
  }
  if (
    threads.isMainThread &&
    ready !== undefined &&
    nowMs >= deadline &&
    i % sites.length === 0 &&
    fs.existsSync(stopPath)
  ) {
    Atomics.store(stop, 0, 1);
    return false;
  }
  return true;
}

function loop(deadline, hardDeadline) {
  let steadyStart = Date.now();
  let ready;
  const times = [[phase, process.hrtime.bigint()]];
  for (let i = 0; keepLooping(Date.now(), deadline, hardDeadline, ready, i); i++) {
    const now = ready === undefined
      ? Math.floor(i / sites.length) % PHASES
      : Math.floor((Date.now() - steadyStart) / PHASE_MS) % PHASES;
    if (now !== phase) {
      phase = now;
      times.push([phase, process.hrtime.bigint()]);
    }
    phases[phase](i);
    if (ready === undefined && seen.size === sites.length * PHASES) {
      ready = process.hrtime.bigint();
      steadyStart = Date.now();
      truth.report('ready', tid, ready);
    }
  }
  const done = process.hrtime.bigint();
  for (const [phase, time] of times) truth.report('phase', tid, phase, time);
  truth.report('done', tid, done);
}

if (threads.isMainThread) {
  truth.report('waiting');
  fs.readSync(0, Buffer.alloc(1));
  for (let worker = 0; worker < Number(workers); worker++) {
    new threads.Worker(__filename, {
      workerData: {paths: [addonPath, fastPath, '0', seconds, stopPath ?? ''], stop},
    });
  }
}
const loopStart = Date.now();
loop(loopStart + Number(seconds) * 1000, loopStart + HARD_DEADLINE_MS);
