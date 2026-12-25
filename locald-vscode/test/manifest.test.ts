import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

interface ExtensionManifest {
  activationEvents?: string[];
  contributes?: {
    commands?: Array<{ command: string; title: string }>;
    languageModelTools?: Array<{
      name: string;
      inputSchema?: { properties?: Record<string, unknown> };
    }>;
  };
}

function readManifest(): ExtensionManifest {
  return JSON.parse(
    readFileSync("package.json", "utf8"),
  ) as ExtensionManifest;
}

test("activates without slow recursive workspaceContains globs or unsolicited Procfile activation", () => {
  const manifest = readManifest();

  assert.deepEqual(manifest.activationEvents, [
    "workspaceContains:locald.toml",
    "onStartupFinished",
  ]);
});

test("declares the full command palette surface", () => {
  const manifest = readManifest();
  const commands = new Set(
    manifest.contributes?.commands?.map((entry) => entry.command),
  );

  for (const expected of [
    "locald.openDashboard",
    "locald.openWebService",
    "locald.ensureProject",
    "locald.restartServices",
    "locald.stopServices",
    "locald.toggleAlwaysOn",
    "locald.selectProject",
  ]) {
    assert.ok(commands.has(expected), `missing command ${expected}`);
  }
});

test("all language-model tools accept optional project_path and align with instructions", () => {
  const manifest = readManifest();
  const tools = manifest.contributes?.languageModelTools ?? [];
  const toolNames = new Set(tools.map((tool) => tool.name));
  const instructions = readFileSync("locald-instructions.md", "utf8");

  assert.equal(tools.length, 5);
  for (const tool of tools) {
    assert.ok(
      tool.inputSchema?.properties && "project_path" in tool.inputSchema.properties,
      `tool ${tool.name} should accept optional project_path`,
    );
  }
  assert.ok(toolNames.has("locald_ensure"));
  assert.ok(toolNames.has("locald_open"));
  assert.match(instructions, /`locald_ensure`/);
  assert.match(instructions, /`locald_open`/);
  assert.match(instructions, /`project_path`/);
  assert.match(instructions, /Externally published services/);
  assert.match(instructions, /publication state and next-step guidance/);
});
