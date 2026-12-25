import { existsSync } from "node:fs";
import { dirname } from "node:path";
import * as vscode from "vscode";
import { listProjects } from "./daemon-client.js";
import {
  filterRegisteredWorkspaceProjects,
  findDirectWorkspaceRoots,
  findNearestProjectRoot,
  findWorkspaceConfigRoots,
  mergeProjectRoots,
} from "./project-discovery.js";
import {
  selectWorkspaceTarget,
  type WorkspaceTarget,
} from "./project-selection.js";

export type { WorkspaceTarget };
export { selectWorkspaceTarget };

export interface DiscoverWorkspaceOptions {
  stickyProjectPath?: string;
  includeActiveProcfile?: boolean;
}

export async function discoverWorkspaceTarget(
  options: DiscoverWorkspaceOptions = {},
): Promise<WorkspaceTarget> {
  const workspaceFolders = (vscode.workspace.workspaceFolders ?? [])
    .filter((folder) => folder.uri.scheme === "file")
    .map((folder) => folder.uri.fsPath);

  const activeDocument = vscode.window.activeTextEditor?.document;
  const activeFilePath =
    activeDocument?.uri.scheme === "file"
      ? activeDocument.uri.fsPath
      : undefined;

  // Fast O(depth) upward walk from the active file catches arbitrarily nested
  // projects immediately even if a workspace scan is slow.
  const activeRoot = activeFilePath
    ? findNearestProjectRoot(dirname(activeFilePath), {
        exists: existsSync,
        includeProcfile: options.includeActiveProcfile ?? false,
        boundaryRoots: workspaceFolders,
      })
    : undefined;

  // Check workspace roots directly first, then query the already-running daemon
  // passively for registered checkouts and `locald try` drafts, plus a filtered
  // `locald.toml`-only scan for unopened nested projects. Bare root Procfiles
  // are included only when explicitly opted into (commands / LM tools).
  const directRoots = findDirectWorkspaceRoots(workspaceFolders, {
    exists: existsSync,
    includeProcfile: options.includeActiveProcfile ?? false,
  });

  const [scannedRoots, registeredRoots] = await Promise.all([
    findWorkspaceConfigRoots((include, exclude) =>
      vscode.workspace.findFiles(include, exclude),
    ),
    discoverRegisteredWorkspaceProjects(workspaceFolders),
  ]);

  const allRoots = mergeProjectRoots(
    activeRoot ? [activeRoot] : [],
    directRoots,
    scannedRoots,
    registeredRoots,
  );

  return selectWorkspaceTarget(
    allRoots,
    activeFilePath,
    options.stickyProjectPath,
  );
}

async function discoverRegisteredWorkspaceProjects(
  workspaceFolders: readonly string[],
): Promise<string[]> {
  if (workspaceFolders.length === 0) {
    return [];
  }
  try {
    const entries = await listProjects({ timeoutMs: 2_000 });
    return filterRegisteredWorkspaceProjects(
      workspaceFolders,
      entries.map((entry) => entry.project_path),
    );
  } catch {
    // Observational discovery never starts a stopped daemon or interrupts
    // activation when the daemon is unreachable.
    return [];
  }
}
