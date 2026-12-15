import assert from "node:assert/strict";
import test from "node:test";
import {
  LOCALD_CONFIG_EXCLUDE,
  LOCALD_CONFIG_GLOB,
  findProjectConfigPaths,
} from "../src/project-discovery.js";

test("project discovery enumerates every matching configuration", async () => {
  const configs = Array.from({ length: 150 }, (_, index) => ({
    fsPath: `/work/project-${index}/locald.toml`,
  }));
  const calls: unknown[][] = [];

  const paths = await findProjectConfigPaths(async (...args) => {
    calls.push(args);
    return configs;
  });

  assert.deepEqual(calls, [[LOCALD_CONFIG_GLOB, LOCALD_CONFIG_EXCLUDE]]);
  assert.equal(paths.length, 150);
  assert.equal(paths.at(-1), "/work/project-149/locald.toml");
});

test("project discovery recognizes Procfile-only projects and prefers locald.toml when both exist", async () => {
  const paths = await findProjectConfigPaths(async () => [
    { fsPath: "/work/procfile-only/Procfile" },
    { fsPath: "/work/both/Procfile" },
    { fsPath: "/work/both/locald.toml" },
  ]);

  assert.deepEqual(paths, [
    "/work/procfile-only/Procfile",
    "/work/both/locald.toml",
  ]);
});

test("project discovery ignores nested Procfiles inside an enclosing locald.toml project", async () => {
  const paths = await findProjectConfigPaths(async () => [
    { fsPath: "/work/app/locald.toml" },
    { fsPath: "/work/app/backend/Procfile" },
    { fsPath: "/work/standalone/Procfile" },
  ]);

  assert.deepEqual(paths, [
    "/work/app/locald.toml",
    "/work/standalone/Procfile",
  ]);
});
