import assert from "node:assert/strict";
import test from "node:test";
import type { EnsureEditorOutcome } from "../src/daemon-client.js";
import {
  EDITOR_RENEWAL_INTERVAL_MS,
  EditorAvailabilityController,
  type EditorLifecycleClient,
} from "../src/editor-controller.js";
import { DaemonUnavailableError } from "../src/ipc-client.js";
import type { WorkspaceTarget } from "../src/project-selection.js";

function ready(projectPath: string): EnsureEditorOutcome {
  return {
    kind: "ready",
    result: {
      project_path: projectPath,
      project_name: "project",
      state: "ready",
      services: [],
      urls: [],
    },
  };
}

function paused(projectPath: string): EnsureEditorOutcome {
  return {
    kind: "superseded",
    superseded: {
      project_path: projectPath,
      project_name: "project",
      state: "paused",
      reasons: [{ code: "paused", message: "Project is paused" }],
    },
  };
}

function single(projectPath: string): WorkspaceTarget {
  return {
    kind: "single",
    projectPath,
    allProjects: [projectPath],
  };
}

function setup(initialTarget: WorkspaceTarget = single("/work/project")) {
  let target: WorkspaceTarget = initialTarget;
  let scheduledRenewal: (() => void) | undefined;
  let heartbeatActive = false;
  let cancelledCount = 0;
  const calls: string[] = [];
  const client: EditorLifecycleClient = {
    async ensure(path, windowId, hostPid, options) {
      const mode = options?.respectPause ? "ambient" : "explicit";
      calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
      return ready(path);
    },
    async renew(path, windowId, hostPid) {
      calls.push(`renew:${path}:${windowId}:${hostPid}`);
    },
    async release(path, windowId, hostPid) {
      calls.push(`release:${path}:${windowId}:${hostPid}`);
    },
  };
  const controller = new EditorAvailabilityController({
    windowId: "window-a",
    hostPid: 42,
    resolveTarget: async () => target,
    client,
    log: { info() {}, warn() {} },
    scheduleRenewal(renew, intervalMs) {
      assert.equal(intervalMs, EDITOR_RENEWAL_INTERVAL_MS);
      scheduledRenewal = renew;
      heartbeatActive = true;
      return () => {
        heartbeatActive = false;
        cancelledCount += 1;
      };
    },
  });
  return {
    calls,
    client,
    controller,
    get scheduledRenewal() {
      return scheduledRenewal;
    },
    get heartbeatActive() {
      return heartbeatActive;
    },
    get cancelledCount() {
      return cancelledCount;
    },
    set target(next: WorkspaceTarget) {
      target = next;
    },
  };
}

test("activation ensures readiness with respectPause and starts heartbeat", async () => {
  const fixture = setup();

  const outcome = await fixture.controller.activate();

  assert.equal(outcome?.kind, "ready");
  assert.equal(fixture.controller.projectPath, "/work/project");
  assert.equal(fixture.heartbeatActive, true);
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project:window-a:42",
  ]);
});

test("activation stays completely inert on non-locald workspaces", async () => {
  const fixture = setup({ kind: "none" });

  const outcome = await fixture.controller.activate();

  assert.equal(outcome, undefined);
  assert.equal(fixture.controller.hasProjects, false);
  assert.equal(fixture.heartbeatActive, false);
  assert.deepEqual(fixture.calls, []);
});

test("activation stays quiet and inert on unfocused multi-project windows", async () => {
  const fixture = setup({
    kind: "multiple",
    projectPaths: ["/work/one", "/work/two"],
  });

  const outcome = await fixture.controller.activate();

  assert.equal(outcome, undefined);
  assert.equal(fixture.controller.hasProjects, true);
  assert.deepEqual(fixture.controller.workspaceProjects, [
    "/work/one",
    "/work/two",
  ]);
  assert.equal(fixture.controller.projectPath, undefined);
  assert.equal(fixture.heartbeatActive, false);
  assert.deepEqual(fixture.calls, []);
});

test("paused project stays tracked without starting heartbeat until explicitly resumed", async () => {
  const fixture = setup();
  fixture.client.ensure = async (path, windowId, hostPid, options) => {
    const mode = options?.respectPause ? "ambient" : "explicit";
    fixture.calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
    return options?.respectPause ? paused(path) : ready(path);
  };

  const ambient = await fixture.controller.activate();
  assert.equal(ambient?.kind, "superseded");
  assert.equal(fixture.controller.projectPath, "/work/project");
  assert.equal(fixture.heartbeatActive, false);

  const resumed = await fixture.controller.ensureExplicit("explicit resume");
  assert.equal(resumed?.kind, "ready");
  assert.equal(fixture.heartbeatActive, true);
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project:window-a:42",
    "ensure:explicit:/work/project:window-a:42",
  ]);
});

test("heartbeat passively renews without performing an ensure", async () => {
  const fixture = setup();
  await fixture.controller.activate();

  fixture.scheduledRenewal?.();
  await fixture.controller.releaseCurrent();

  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project:window-a:42",
    "renew:/work/project:window-a:42",
    "release:/work/project:window-a:42",
  ]);
});

test("changing projects ensures the new project before releasing the old one", async () => {
  const fixture = setup(single("/work/one"));
  await fixture.controller.activate();
  fixture.target = single("/work/two");

  await fixture.controller.syncCurrent("active editor change");

  assert.equal(fixture.controller.projectPath, "/work/two");
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/one:window-a:42",
    "ensure:ambient:/work/two:window-a:42",
    "release:/work/one:window-a:42",
  ]);
});

test("canonical project paths prevent alias switches from releasing the live demand", async () => {
  const fixture = setup(single("/work/project-alias"));
  fixture.client.ensure = async (path, windowId, hostPid, options) => {
    const mode = options?.respectPause ? "ambient" : "explicit";
    fixture.calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
    return ready("/work/project");
  };

  await fixture.controller.activate();
  fixture.target = single("/work/other-project-alias");
  await fixture.controller.syncCurrent("workspace folder change");

  assert.equal(fixture.controller.projectPath, "/work/project");
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project-alias:window-a:42",
    "ensure:ambient:/work/other-project-alias:window-a:42",
  ]);
});

test("explicit ensure for a sibling project renews and releases its demand without stealing focus", async () => {
  const fixture = setup(single("/work/focused"));
  await fixture.controller.activate();

  const outcome = await fixture.controller.ensureExplicit(
    "language-model readiness request",
    "/work/sibling",
  );

  assert.equal(outcome?.kind, "ready");
  assert.equal(fixture.controller.projectPath, "/work/focused");

  await fixture.controller.renewCurrent();
  await fixture.controller.releaseForShutdown();

  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/focused:window-a:42",
    "ensure:explicit:/work/sibling:window-a:42",
    "renew:/work/sibling:window-a:42",
    "renew:/work/focused:window-a:42",
    "release:/work/sibling:window-a:42",
    "release:/work/focused:window-a:42",
  ]);
});

test("initial ensure starts heartbeats before readiness resolves so long cold builds keep their lease alive", async () => {
  const fixture = setup(single("/work/cold-build"));
  let finishColdBuild: (() => void) | undefined;
  let ensureStarted: (() => void) | undefined;
  const started = new Promise<void>((resolve) => {
    ensureStarted = resolve;
  });

  fixture.client.ensure = async (path, windowId, hostPid, options) => {
    const mode = options?.respectPause ? "ambient" : "explicit";
    fixture.calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
    ensureStarted?.();
    await new Promise<void>((resolve) => {
      finishColdBuild = resolve;
    });
    return ready(path);
  };

  const activating = fixture.controller.activate();
  await started;

  assert.equal(fixture.heartbeatActive, true);
  await fixture.controller.renewCurrent();
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/cold-build:window-a:42",
    "renew:/work/cold-build:window-a:42",
  ]);

  finishColdBuild?.();
  const outcome = await activating;
  assert.equal(outcome?.kind, "ready");
});

test("daemon recovery restores demand unless the project is paused", async () => {
  const fixture = setup();
  await fixture.controller.activate();

  const pausedResult = await fixture.controller.recoverAfterDaemonReconnect(true);
  assert.equal(pausedResult, undefined);
  assert.equal(fixture.heartbeatActive, false);

  const recovered = await fixture.controller.recoverAfterDaemonReconnect(false);
  assert.equal(recovered?.kind, "ready");
  assert.equal(fixture.heartbeatActive, true);
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project:window-a:42",
    "ensure:ambient:/work/project:window-a:42",
  ]);
});

test("failed project switch renews both confirmed and possibly-published demands, then cleans up on success", async () => {
  const fixture = setup(single("/work/one"));
  await fixture.controller.activate();
  fixture.target = single("/work/two");
  fixture.client.ensure = async (path, windowId, hostPid, options) => {
    const mode = options?.respectPause ? "ambient" : "explicit";
    fixture.calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
    if (path === "/work/two") {
      throw new Error("readiness failed");
    }
    return ready(path);
  };

  await assert.rejects(
    fixture.controller.syncCurrent("active editor change"),
    /readiness failed/,
  );
  await fixture.controller.renewCurrent();

  fixture.target = single("/work/three");
  await fixture.controller.syncCurrent("active editor change");
  await fixture.controller.renewCurrent();

  assert.equal(fixture.controller.projectPath, "/work/three");
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/one:window-a:42",
    "ensure:ambient:/work/two:window-a:42",
    "renew:/work/two:window-a:42",
    "renew:/work/one:window-a:42",
    "ensure:ambient:/work/three:window-a:42",
    "release:/work/two:window-a:42",
    "release:/work/one:window-a:42",
    "renew:/work/three:window-a:42",
  ]);
});

test("daemon-unavailable error does not schedule futile renewal heartbeats", async () => {
  const fixture = setup();
  fixture.client.ensure = async () => {
    const cause = Object.assign(new Error("connect ENOENT"), {
      code: "ENOENT",
    });
    throw new DaemonUnavailableError("/tmp/locald.sock", cause);
  };

  await assert.rejects(fixture.controller.activate(), DaemonUnavailableError);
  assert.equal(fixture.controller.projectPath, "/work/project");
  assert.equal(fixture.heartbeatActive, false);
});

test("markPaused stops heartbeat immediately while keeping tracked project", async () => {
  const fixture = setup();
  await fixture.controller.activate();
  assert.equal(fixture.heartbeatActive, true);

  fixture.controller.markPaused("/work/project");
  assert.equal(fixture.heartbeatActive, false);
  assert.equal(fixture.controller.projectPath, "/work/project");
});

test("releaseForShutdown releases immediately without wedging behind a stalled ensure", async () => {
  const fixture = setup(single("/work/one"));
  await fixture.controller.activate();

  let resolveStalled: (() => void) | undefined;
  fixture.target = single("/work/two");
  fixture.client.ensure = async (path, windowId, hostPid, options) => {
    const mode = options?.respectPause ? "ambient" : "explicit";
    fixture.calls.push(`ensure:${mode}:${path}:${windowId}:${hostPid}`);
    await new Promise<void>((resolve) => {
      resolveStalled = resolve;
    });
    return ready(path);
  };

  const stalledEnsure = fixture.controller.syncCurrent("active editor change");
  await new Promise((resolve) => setTimeout(resolve, 10));

  await fixture.controller.releaseForShutdown();
  assert.equal(fixture.heartbeatActive, false);
  assert.ok(fixture.calls.includes("release:/work/one:window-a:42"));
  assert.ok(fixture.calls.includes("release:/work/two:window-a:42"));

  resolveStalled?.();
  await stalledEnsure.catch(() => undefined);
});

test("leaving the last locald workspace releases demand and stops heartbeat", async () => {
  const fixture = setup();
  await fixture.controller.activate();
  fixture.target = { kind: "none" };

  const outcome = await fixture.controller.syncCurrent(
    "workspace folder change",
  );

  assert.equal(outcome, undefined);
  assert.equal(fixture.controller.projectPath, undefined);
  assert.equal(fixture.heartbeatActive, false);
  assert.deepEqual(fixture.calls, [
    "ensure:ambient:/work/project:window-a:42",
    "release:/work/project:window-a:42",
  ]);
});
