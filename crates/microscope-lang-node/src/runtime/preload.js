'use strict';



(() => {
  const env = process.env;
  const tracer = env.MICROSCOPE_TRACER;
  const ownership = env.MICROSCOPE_NODE_OWNERSHIP;
  if (!require('worker_threads').isMainThread || !tracer) return;
  let traced = false;
  if (process.platform === 'linux') {
    let status;
    try {
      status = require('fs').readFileSync('/proc/self/status', 'latin1');
    } catch {
      status = '';
    }
    traced = /^TracerPid:\s*(\d+)$/m.exec(status)?.[1] === tracer;
  } else {
    traced = String(process.ppid) === tracer || env.MICROSCOPE_NODE_FOLLOW === '1';
  }
  if (!traced || env.MICROSCOPE_NODE_FOLLOW !== '1') {
    const original = env.MICROSCOPE_NODE_OPTIONS ?? '0';
    if (original.startsWith('1')) env.NODE_OPTIONS = original.slice(1);
    else delete env.NODE_OPTIONS;
    delete env.MICROSCOPE_NODE_OPTIONS;
    delete env.MICROSCOPE_TRACER;
    delete env.MICROSCOPE_NODE_FOLLOW;
    delete env.MICROSCOPE_NODE_OWNERSHIP;
  }
  if (!traced) return;
  const inspector = require('inspector');
  try {
    const borrowed = Boolean(inspector.url());
    if (!borrowed) inspector.open(0, '127.0.0.1', false);
    const target = inspector.url()?.split('/').pop();
    inspector.waitForDebugger();
    if (ownership && target) {
      inspector.console.debug('microscope ownership', ownership, target, borrowed ? 'borrowed' : 'created');
    }
  } catch {

  }
})();
