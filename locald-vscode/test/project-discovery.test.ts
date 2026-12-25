import assert from "node:assert/strict";
import test from "node:test";
import {
  LOCALD_CONFIG_EXCLUDE,
  LOCALD_CONFIG_GLOB,
  filterRegisteredWorkspaceProjects,
  findDirectWorkspaceRoots,
  findNearestProjectRoot,
  findWorkspaceConfigRoots,
  mergeProjectRoots,
} from "../src/project-discovery.js";

test("workspace discovery scans locald.toml with build/output directories excluded", async () => {
  const configs = [
    { fsPath: "/work/b/locald.toml" },
    { fsPath: "/work/a/locald.toml" },
  ];
  const calls: unknown[][] = [];

  const roots = await findWorkspaceConfigRoots(async (...args) => {
    calls.push(args);
    return configs;
  });

  assert.deepEqual(calls, [[LOCALD_CONFIG_GLOB, LOCALD_CONFIG_EXCLUDE]]);
  assert.equal(LOCALD_CONFIG_GLOB, "**/locald.toml");
  assert.match(LOCALD_CONFIG_EXCLUDE, /\.vercel/);
  assert.match(LOCALD_CONFIG_EXCLUDE, /\.output/);
  assert.match(LOCALD_CONFIG_EXCLUDE, /\.svelte-kit/);
  assert.deepEqual(roots, ["/work/a", "/work/b"]);
});

test("findNearestProjectRoot walks upward and prefers enclosing locald.toml over nested Procfile", () => {
  const files = new Set([
    "/work/app/locald.toml",
    "/work/app/backend/Procfile",
    "/work/standalone/Procfile",
  ]);
  const exists = (path: string) => files.has(path);

  assert.equal(
    findNearestProjectRoot("/work/app/backend/src", {
      exists,
      includeProcfile: true,
      boundaryRoots: ["/work"],
    }),
    "/work/app",
  );
  assert.equal(
    findNearestProjectRoot("/work/standalone/src", {
      exists,
      includeProcfile: false,
      boundaryRoots: ["/work"],
    }),
    undefined,
  );
  assert.equal(
    findNearestProjectRoot("/work/standalone/src", {
      exists,
      includeProcfile: true,
      boundaryRoots: ["/work"],
    }),
    "/work/standalone",
  );
});

test("filterRegisteredWorkspaceProjects projects daemon drafts into open workspace folders", () => {
  const matched = filterRegisteredWorkspaceProjects(
    ["/work/repo-a", "/work/repo-b"],
    ["/work/repo-a/apps/try-draft", "/work/other/app", "/work/repo-b"],
  );

  assert.deepEqual(matched, ["/work/repo-a/apps/try-draft", "/work/repo-b"]);
});

test("findDirectWorkspaceRoots includes root Procfiles only when explicitly requested", () => {
  const files = new Set([
    "/work/toml-repo/locald.toml",
    "/work/procfile-repo/Procfile",
  ]);
  const exists = (path: string) => files.has(path);

  assert.deepEqual(
    findDirectWorkspaceRoots(["/work/toml-repo", "/work/procfile-repo"], {
      exists,
      includeProcfile: false,
    }),
    ["/work/toml-repo"],
  );
  assert.deepEqual(
    findDirectWorkspaceRoots(["/work/toml-repo", "/work/procfile-repo"], {
      exists,
      includeProcfile: true,
    }),
    ["/work/toml-repo", "/work/procfile-repo"],
  );
});

test("mergeProjectRoots deduplicates and sorts roots across discovery sources", () => {
  assert.deepEqual(
    mergeProjectRoots(["/work/b", "/work/a"], ["/work/a", "/work/c"]),
    ["/work/a", "/work/b", "/work/c"],
  );
});
