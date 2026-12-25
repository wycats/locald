import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  decodeEnsureProjectResponse,
  ensureEditorProject,
  formatLogEntries,
  getProjectLogs,
  listProjects,
  pauseProject,
  releaseEditorProject,
  renewEditorProject,
  resolveBinaryIdentityFrom,
  restartProject,
  restartService,
  setAlwaysOn,
  type LogEntry,
} from "../src/daemon-client.js";
import {
  IpcProtocolError,
  isDaemonUnavailableError,
} from "../src/ipc-client.js";

async function withMockSocket(
  handler: (request: Record<string, unknown>) => string,
  run: (socketPath: string) => Promise<void>,
): Promise<void> {
  const dir = mkdtempSync(join(tmpdir(), "locald-vscode-daemon-"));
  const socketPath = join(dir, "locald.sock");
  const server = createServer((socket) => {
    let raw = "";
    socket.on("data", (chunk) => {
      raw += chunk.toString("utf8");
    });
    socket.on("end", () => {
      const request = JSON.parse(raw) as Record<string, unknown>;
      socket.end(handler(request));
    });
  });

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  try {
    await run(socketPath);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    rmSync(dir, { recursive: true, force: true });
  }
}

test("binary selection prefers explicit and installed product paths", () => {
  const existing = new Set([
    "/home/user/.local/bin/locald",
    "/home/user/.cargo/bin/locald",
    "/usr/local/bin/locald",
  ]);
  const resolve = (configuredPath?: string) =>
    resolveBinaryIdentityFrom({
      configuredPath,
      homeDirectory: "/home/user",
      path: "/usr/local/bin",
      exists: (path) => existing.has(path),
    });

  assert.deepEqual(resolve("/custom/locald"), {
    path: "/custom/locald",
    source: "LOCALD_BINARY",
  });
  assert.deepEqual(resolve(), {
    path: "/home/user/.local/bin/locald",
    source: "local install",
  });

  existing.delete("/home/user/.local/bin/locald");
  assert.deepEqual(resolve(), {
    path: "/usr/local/bin/locald",
    source: "PATH",
  });

  existing.delete("/usr/local/bin/locald");
  assert.deepEqual(resolve(), {
    path: "/home/user/.cargo/bin/locald",
    source: "cargo fallback",
  });
});

test("decodeEnsureProjectResponse distinguishes ready and superseded outcomes", () => {
  const ready = decodeEnsureProjectResponse({
    ProjectEnsured: {
      project_path: "/work/app",
      project_name: "app",
      state: "ready",
      services: [],
      urls: ["https://app.localhost"],
    },
  });
  assert.equal(ready.kind, "ready");
  assert.equal(ready.result.project_path, "/work/app");

  const superseded = decodeEnsureProjectResponse({
    ProjectEnsureSuperseded: {
      project_path: "/work/app",
      project_name: "app",
      state: "paused",
      reasons: [{ code: "paused", message: "Project is paused" }],
    },
  });
  assert.equal(superseded.kind, "superseded");
  assert.equal(superseded.superseded.state, "paused");
});

test("ensureEditorProject forwards respect_pause and decodes superseded pause cleanly", async () => {
  let received: Record<string, unknown> | undefined;
  await withMockSocket(
    (request) => {
      received = request;
      return JSON.stringify({
        ProjectEnsureSuperseded: {
          project_path: "/canonical/app",
          project_name: "app",
          state: "paused",
          reasons: [{ code: "paused", message: "Project is paused" }],
        },
      });
    },
    async (socketPath) => {
      const outcome = await ensureEditorProject("/work/app", "win-1", 42, {
        socketPath,
        respectPause: true,
        bootstrap: false,
      });
      assert.deepEqual(received, {
        EditorEnsureProject: {
          project_path: "/work/app",
          editor: { window_id: "win-1", host_pid: 42 },
          respect_pause: true,
        },
      });
      assert.equal(outcome.kind, "superseded");
      assert.equal(outcome.superseded.project_path, "/canonical/app");
    },
  );
});

test("lifecycle IPC helpers send direct PauseProject, SetAlwaysOn, ProjectRestart, and Restart requests", async () => {
  const seen: Record<string, unknown>[] = [];
  await withMockSocket(
    (request) => {
      seen.push(request);
      return JSON.stringify("Ok");
    },
    async (socketPath) => {
      await pauseProject("/work/app", { socketPath });
      await setAlwaysOn("/work/app", true, { socketPath, bootstrap: false });
      await restartProject("/work/app", { socketPath, bootstrap: false });
      await restartService("/work/app", "web", {
        socketPath,
        bootstrap: false,
      });
    },
  );

  assert.deepEqual(seen, [
    { PauseProject: { project_path: "/work/app" } },
    { SetAlwaysOn: { project_path: "/work/app", enabled: true } },
    { ProjectRestart: { project_path: "/work/app" } },
    { Restart: { name: "web", project_path: "/work/app" } },
  ]);
});

test("getProjectLogs reads NDJSON snapshot records directly over UDS IPC", async () => {
  let received: Record<string, unknown> | undefined;
  const entries: LogEntry[] = [
    {
      timestamp: 1,
      service: "app:web",
      service_name: "web",
      stream: "stdout",
      message: "first",
    },
    {
      timestamp: 2,
      service: "app:web",
      service_name: "web",
      stream: "stderr",
      message: "second",
    },
    {
      timestamp: 3,
      service: "app:web",
      service_name: "web",
      stream: "stdout",
      message: "third",
    },
  ];

  await withMockSocket(
    (request) => {
      received = request;
      return entries.map((entry) => JSON.stringify(entry)).join("\n") + "\n";
    },
    async (socketPath) => {
      const output = await getProjectLogs("/work/app", {
        socketPath,
        service: "web",
        lines: 2,
      });
      assert.deepEqual(received, {
        Logs: {
          service: "web",
          project_path: "/work/app",
          mode: "snapshot",
        },
      });
      assert.equal(output, "[web [stderr]] second\n[web] third\n");
    },
  );
});

test("getProjectLogs surfaces structured IPC errors from the snapshot stream", async () => {
  await withMockSocket(
    () =>
      JSON.stringify({
        Error: {
          code: "externally_managed",
          message: "Service workbench is externally managed",
          next_step: "Inspect logs in its owning workflow",
        },
      }) + "\n",
    async (socketPath) => {
      await assert.rejects(
        () => getProjectLogs("/work/app", { socketPath, service: "workbench" }),
        (error: unknown) =>
          error instanceof IpcProtocolError &&
          error.code === "externally_managed" &&
          /owning workflow/.test(error.message),
      );
    },
  );
});

test("passive and observational verbs never bootstrap a stopped daemon", async () => {
  const missing = join(
    tmpdir(),
    `locald-stopped-${process.pid}-${Date.now()}.sock`,
  );

  await assert.rejects(
    () => renewEditorProject("/work/app", "win-1", 42, { socketPath: missing }),
    (error) => isDaemonUnavailableError(error),
  );
  await assert.rejects(
    () => listProjects({ socketPath: missing }),
    (error) => isDaemonUnavailableError(error),
  );
  await assert.rejects(
    () => getProjectLogs("/work/app", { socketPath: missing }),
    (error) => isDaemonUnavailableError(error),
  );
  // Best-effort release succeeds quietly when the daemon is already stopped.
  await releaseEditorProject("/work/app", "win-1", 42, {
    socketPath: missing,
  });
});

test("formatLogEntries returns empty string for empty snapshots", () => {
  assert.equal(formatLogEntries([], 100), "");
});
