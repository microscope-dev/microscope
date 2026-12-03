import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer, type IncomingHttpHeaders } from "node:http";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { preview } from "vite";
import { expect, test } from "vitest";

/** Sends a raw WebSocket upgrade through `port` and resolves with the status line it gets. */
function upgrade(port: number, cookie: string): Promise<string> {
  return new Promise((done, failed) => {
    const socket = connect(port, "127.0.0.1", () => {
      socket.write(
        [
          "GET /api/debug/sessions/1/ws HTTP/1.1",
          `Host: 127.0.0.1:${port}`,
          "Connection: Upgrade",
          "Upgrade: websocket",
          "Sec-WebSocket-Version: 13",
          "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
          `Cookie: ${cookie}`,
          "",
          "",
        ].join("\r\n"),
      );
    });
    socket.once("data", (data) => {
      done(data.toString().split("\r\n")[0] ?? "");
      socket.destroy();
    });
    socket.once("error", failed);
  });
}

test("the dev proxy hands services its session cookie on WebSocket upgrades too", async () => {
  // Stands in for services: records what each upgrade carried and refuses it.
  const seen: IncomingHttpHeaders[] = [];
  const services = createServer();
  services.on("upgrade", (request, socket) => {
    seen.push(request.headers);
    socket.end("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
  });
  await new Promise<void>((ready) => {
    services.listen(0, "127.0.0.1", ready);
  });
  const address = services.address();
  if (address === null || typeof address === "string") {
    throw new Error("services has no port");
  }

  const out = await mkdtemp(join(tmpdir(), "dev-proxy-"));
  await writeFile(join(out, "index.html"), "<!doctype html>");
  process.env.MICROSCOPE_SERVICES_URL = `http://127.0.0.1:${address.port}`;
  const server = await preview({
    configFile: new URL("../vite.config.ts", import.meta.url).pathname,
    build: { outDir: out },
    preview: { port: 0, strictPort: false },
    logLevel: "silent",
  });
  try {
    const port = Number(new URL(server.resolvedUrls?.local[0] ?? "").port);
    expect(await upgrade(port, "dev-session=abc; theme=dark")).toContain("401");
    expect(seen).toHaveLength(1);
    expect(seen[0]?.cookie).toBe("__Host-session=abc; theme=dark");
  } finally {
    delete process.env.MICROSCOPE_SERVICES_URL;
    await server.close();
    services.close();
    await rm(out, { recursive: true });
  }
});
