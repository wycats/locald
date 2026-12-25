import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  IpcProtocolError,
  isDaemonUnavailableError,
  sendIpcNdjsonRequest,
  sendIpcRequest,
  unwrapIpcResponse,
} from "../src/ipc-client.js";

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
    const response = await sendIpcRequest(
      { ProjectStatus: { project_path: "/tmp/app" } },
      { socketPath },
    );
    assert.deepEqual(JSON.parse(received), {
      ProjectStatus: { project_path: "/tmp/app" },
    });
    const status = unwrapIpcResponse(response, "ProjectStatus");
    assert.equal(status.project_name, "app");
    assert.equal(status.is_running, true);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    rmSync(dir, { recursive: true, force: true });
  }
});

test("sendIpcNdjsonRequest parses newline-delimited JSON records", async () => {
  const dir = mkdtempSync(join(tmpdir(), "locald-vscode-ndjson-"));
  const socketPath = join(dir, "locald.sock");
  const server = createServer((socket) => {
    socket.resume();
    socket.on("end", () => {
      socket.end('{"a":1}\n{"a":2}\n');
    });
  });

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  try {
    const lines = await sendIpcNdjsonRequest<{ a: number }>(
      { Logs: { service: null, project_path: "/tmp/app", mode: "snapshot" } },
      { socketPath },
    );
    assert.deepEqual(lines, [{ a: 1 }, { a: 2 }]);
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
    () => sendIpcRequest("Ping", { socketPath: missing }),
    (error) => isDaemonUnavailableError(error),
  );
});

test("unwrapIpcResponse preserves structured error codes and next steps", () => {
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
    (error: unknown) =>
      error instanceof IpcProtocolError &&
      error.code === "service_not_found" &&
      error.nextStep === "Run locald up first" &&
      /Service web not found \(Run locald up first\)/.test(error.message),
  );
  assert.throws(
    () =>
      unwrapIpcResponse(
        { Error: "project not found" } as unknown as Parameters<
          typeof unwrapIpcResponse
        >[0],
        "ProjectStatus",
      ),
    (error: unknown) =>
      error instanceof IpcProtocolError &&
      error.code === "internal" &&
      /project not found/.test(error.message),
  );
});
