import assert from "node:assert/strict";
import test from "node:test";
import { selectWorkspaceTarget } from "../src/project-selection.js";

test("selects the only locald project in a window", () => {
  assert.deepEqual(selectWorkspaceTarget(["/work/project"]), {
    kind: "single",
    projectPath: "/work/project",
    allProjects: ["/work/project"],
  });
});

test("selects the deepest project containing the active file", () => {
  assert.deepEqual(
    selectWorkspaceTarget(
      ["/work", "/work/nested"],
      "/work/nested/src/main.ts",
    ),
    {
      kind: "single",
      projectPath: "/work/nested",
      allProjects: ["/work", "/work/nested"],
    },
  );
});

test("uses the active file to disambiguate a multi-root window", () => {
  assert.deepEqual(
    selectWorkspaceTarget(["/work/one", "/work/two"], "/work/two/src/main.ts"),
    {
      kind: "single",
      projectPath: "/work/two",
      allProjects: ["/work/one", "/work/two"],
    },
  );
});

test("accepts child paths whose names begin with two dots", () => {
  assert.deepEqual(
    selectWorkspaceTarget(
      ["/work/one", "/work/two"],
      "/work/one/..generated/file.ts",
    ),
    {
      kind: "single",
      projectPath: "/work/one",
      allProjects: ["/work/one", "/work/two"],
    },
  );
});

test("retains sticky project across non-project focus in multi-project windows", () => {
  assert.deepEqual(
    selectWorkspaceTarget(
      ["/work/one", "/work/two"],
      "/work/README.md",
      "/work/two",
    ),
    {
      kind: "single",
      projectPath: "/work/two",
      allProjects: ["/work/one", "/work/two"],
    },
  );
});

test("returns a quiet multiple state when several projects are present with no focused or sticky project", () => {
  assert.deepEqual(selectWorkspaceTarget(["/work/two", "/work/one"]), {
    kind: "multiple",
    projectPaths: ["/work/one", "/work/two"],
  });
});

test("drops sticky project if it is no longer in the workspace", () => {
  assert.deepEqual(
    selectWorkspaceTarget(
      ["/work/one", "/work/two"],
      undefined,
      "/work/removed",
    ),
    {
      kind: "multiple",
      projectPaths: ["/work/one", "/work/two"],
    },
  );
});

test("returns none when the window has no locald projects", () => {
  assert.deepEqual(selectWorkspaceTarget([]), { kind: "none" });
});
