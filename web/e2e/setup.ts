import { stat } from "node:fs/promises";
import { connect } from "node:net";
import * as path from "node:path";

import { microscopeBinary, root, servicesBinary, skipServices } from "./support";

const SKIP = "or set MICROSCOPE_E2E_SKIP_SERVICES=1 to skip the tests that run services";

function reachable(host: string, port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const socket = connect({ host, port, timeout: 2_000 });
    const done = (up: boolean) => {
      socket.destroy();
      resolve(up);
    };
    socket.on("connect", () => done(true));
    socket.on("timeout", () => done(false));
    socket.on("error", () => done(false));
  });
}

export default async function setup() {
  if (!(await stat(path.join(root, "build", "web", "index.html")).catch(() => null))) {
    throw new Error("build/web is missing; run `just web-e2e`, which builds it first");
  }
  if (!(await stat(microscopeBinary).catch(() => null))) {
    throw new Error(`microscope is not built at ${microscopeBinary}; run \`just web-e2e\``);
  }
  if (skipServices) {
    return;
  }
  if (!(await stat(servicesBinary).catch(() => null))) {
    throw new Error(
      `services is not built at ${servicesBinary}; run \`just build\` in services, ${SKIP}`,
    );
  }
  const database = new URL(
    process.env.DATABASE_URL ?? "postgresql://postgres:postgres@127.0.0.1:5432/services",
  );
  if (!(await reachable(database.hostname, Number(database.port) || 5432))) {
    throw new Error(
      `services' database is not up at ${database.host}; run \`just up\` in services, ${SKIP}`,
    );
  }
}
