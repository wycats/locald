import assert from "node:assert/strict";
import test from "node:test";
import {
  formatCommandFailure,
  logCommandArgs,
  parseJsonOutput,
  ProjectEnsureSupersededError,
  resolveBinaryIdentityFrom,
  restartCommandArgs,
  restartProjectCommandArgs,
  StreamingLineTail,
  tailLines,
  unwrapEnsureProjectResponse,
  type ProjectStatusInfo,
} from "../src/plumbing.js";

test("log service names are separated from CLI options", () => {
  assert.deepEqual(logCommandArgs(), ["logs"]);
  assert.deepEqual(logCommandArgs("web"), ["logs", "--", "web"]);
  assert.deepEqual(logCommandArgs("--follow"), [
    "logs",
    "--",
    "--follow",
  ]);
});

test("restart service names are separated from CLI options", () => {
  assert.deepEqual(restartCommandArgs("web"), [
    "restart",
    "--json",
    "--",
    "web",
  ]);
  assert.deepEqual(restartCommandArgs("--help"), [
    "restart",
    "--json",
    "--",
    "--help",
  ]);
});

test("project restart targets the exact editor project", () => {
  assert.deepEqual(restartProjectCommandArgs("/work/project"), [
    "project",
    "restart",
    "/work/project",
    "--json",
  ]);
});

test("tailLines keeps the requested final complete lines", () => {
  assert.equal(tailLines("one\ntwo\nthree\n", 2), "two\nthree\n");
  assert.equal(tailLines("one\ntwo\nthree", 2), "two\nthree");
  assert.equal(tailLines("one  \ntwo  \n", 2), "one  \ntwo  \n");
});

test("tailLines normalizes invalid limits to a safe snapshot", () => {
  assert.equal(tailLines("one\ntwo\n", 0), "two\n");
  assert.equal(tailLines("one\ntwo\n", Number.NaN), "one\ntwo\n");
});

test("parseJsonOutput accepts machine-clean JSON and legacy startup prefixes", () => {
  assert.deepEqual(parseJsonOutput<{ ready: boolean }>('{"ready":true}\n'), {
    ready: true,
  });
  assert.deepEqual(
    parseJsonOutput<{ ready: boolean }>(
      'Starting locald server...\n{\n  "ready": true\n}\n',
    ),
    { ready: true },
  );
});

test("parseJsonOutput preserves published service state for editor consumers", () => {
  const info = parseJsonOutput<ProjectStatusInfo>(
    JSON.stringify({
      project_path: "/work/project",
      project_name: "example",
      services: ["example:workbench"],
      service_details: [
        {
          name: "example:workbench",
          url: "https://workbench.example.localhost",
          port: null,
          status: "externally_managed",
          health_status: "Unknown",
          domain: "workbench.example.localhost",
          service_type: "published",
          publication: {
            state: "waiting_for_publisher",
            origin: "https://workbench.example.localhost",
            explanation: "Waiting for an external owner.",
            next_step: "Start it through the owning workflow.",
          },
        },
      ],
      is_running: false,
    }),
  );

  assert.equal(
    info.service_details[0]?.publication?.state,
    "waiting_for_publisher",
  );
});

test("old locald editor protocols receive actionable upgrade guidance", () => {
  const message = formatCommandFailure(
    { path: "/Users/test/.local/bin/locald", source: "local install" },
    ["project", "editor", "ensure", "/work/project", "--json"],
    "error: unrecognized subcommand 'editor'",
  );

  assert.match(message, /unrecognized subcommand 'editor'/);
  assert.match(message, /Install the current locald CLI/);
  assert.match(message, /sudo locald admin setup/);
  assert.match(message, /reload this VS Code window/);
});

test("old configured locald binaries explain how to repair the override", () => {
  const message = formatCommandFailure(
    { path: "/custom/old-locald", source: "LOCALD_BINARY" },
    ["project", "editor", "ensure", "/work/project", "--json"],
    "error: unrecognized subcommand 'editor'",
  );

  assert.match(message, /Update or remove the `LOCALD_BINARY` override/);
  assert.match(message, /\/custom\/old-locald/);
  assert.match(message, /replace that binary with the current locald CLI/);
  assert.match(message, /sudo locald admin setup/);
});

test("StreamingLineTail bounds chunked output before returning recent lines", () => {
  const tail = new StreamingLineTail(2, 100);
  tail.push("one\ntwo");
  tail.push("\nthree\n");

  assert.equal(tail.value(), "two\nthree\n");
});

test("StreamingLineTail bounds a single oversized line while streaming", () => {
  const tail = new StreamingLineTail(2, 8);
  tail.push("0123456789");

  assert.equal(tail.value(), "23456789");
});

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
});

test("binary selection uses PATH before the Cargo development fallback", () => {
  const existing = new Set([
    "/home/user/.cargo/bin/locald",
    "/opt/homebrew/bin/locald",
  ]);

  assert.deepEqual(
    resolveBinaryIdentityFrom({
      homeDirectory: "/home/user",
      path: "/usr/bin:/opt/homebrew/bin",
      exists: (path) => existing.has(path),
    }),
    {
      path: "/opt/homebrew/bin/locald",
      source: "PATH",
    },
  );
});

test("unwrapEnsureProjectResponse handles ProjectEnsureSuperseded with a typed error", () => {
  assert.throws(
    () =>
      unwrapEnsureProjectResponse({
        ProjectEnsureSuperseded: {
          project_name: "demo",
          project_path: "/work/demo",
          state: "paused",
          reasons: [{ code: "paused", message: "Paused by user" }],
        },
      }),
    (err: unknown) =>
      err instanceof ProjectEnsureSupersededError &&
      err.superseded.state === "paused" &&
      err.message.includes("demo did not become Ready") &&
      err.message.includes("Paused by user"),
  );
});
