const { Worker } = require("node:worker_threads");
new Worker(__dirname + "/w.js").on("exit", () => console.log("worker done"));
