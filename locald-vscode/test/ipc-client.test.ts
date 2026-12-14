import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  isDaemonUnavailableError,
  sendIpcRequest,
  unwrapIpcResponse,
} from "../src/ipc-client.js";
import { stopProject } from "../src/plumbing.js";

test("sendIpcRequest round-trips JSON over a Unix socket", async () => {
  const dir = mkdtempSync(join(tmpdir(), "locald-vscode-ipc-"));
  const socketPath = join(dir, "locald.sock");
  let received = "";
  const server = createServer((socket) => {
    socket.on("data", (chunk) => {
      received += chunk.toString("utf8");
    });
    socket.on("end", () => {
      socket.end(
        JSON.stringify({
          ProjectStatus: {
            project_path: "/tmp/app",
            project_name: "app",
            services: ["web"],
            service_details: [],
            is_running: true,
          },
        }),
      );
    });
  });

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  try {
    const response = await sendIpcRequest<unknown>(
      { ProjectStatus: { project_path: "/tmp/app" } },
      { socketPath },
    );
    assert.deepEqual(JSON.parse(received), {
      ProjectStatus: { project_path: "/tmp/app" },
    });
    const status = unwrapIpcResponse<{ project_name: string; is_running: boolean }>(
      response,
      "ProjectStatus",
    );
    assert.equal(status.project_name, "app");
    assert.equal(status.is_running, true);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    rmSync(dir, { recursive: true, force: true });
  }
});

test("sendIpcRequest classifies missing socket as DaemonUnavailableError", async () => {
  const missing = join(
    tmpdir(),
    `locald-missing-${process.pid}-${Date.now()}.sock`,
  );
  await assert.rejects(
    () => sendIpcRequest({ Ping: null }, { socketPath: missing }),
    (error) => isDaemonUnavailableError(error),
  );
});

test("unwrapIpcResponse throws daemon Error variant message", () => {
  assert.throws(
    () =>
      unwrapIpcResponse(
        {
          Error: {
            code: "service_not_found",
            message: "Service web not found",
            next_step: "Run locald up first",
          },
        },
        "ProjectStatus",
      ),
    /Service web not found \(Run locald up first\)/,
  );
  assert.throws(
    () => unwrapIpcResponse({ Error: "project not found" }, "ProjectStatus"),
    /project not found/,
  );
});

test("stopProject sends the PauseProject IPC variant", async () => {
  const dir = mkdtempSync(join(tmpdir(), "locald-vscode-pause-"));
  const socketPath = join(dir, "locald.sock");
  let received = "";
  const server = createServer((socket) => {
    socket.on("data", (chunk) => {
      received += chunk.toString("utf8");
    });
    socket.on("end", () => {
      socket.end(JSON.stringify("Ok"));
    });
  });

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  try {
    await stopProject("/tmp/app", { socketPath });
    assert.deepEqual(JSON.parse(received), {
      PauseProject: { project_path: "/tmp/app" },
    });
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    rmSync(dir, { recursive: true, force: true });
  }
});
