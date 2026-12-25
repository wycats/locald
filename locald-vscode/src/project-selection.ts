import { isPathWithin } from "./project-discovery.js";

export type WorkspaceTarget =
  | { kind: "none" }
  | { kind: "single"; projectPath: string; allProjects: string[] }
  | { kind: "multiple"; projectPaths: string[] };

/**
 * Select the active project for a VS Code window without treating multi-project
 * workspaces as an error.
 *
 * Precedence:
 * 1. Deepest known project containing the currently focused file.
 * 2. The sole project when the workspace contains exactly one.
 * 3. The window's previously active (sticky) project while focus rests on a
 *    non-project surface (Chat, terminal, root README, etc.), provided that
 *    project still belongs to the workspace.
 * 4. Quiet `multiple` state listing every project in the workspace.
 */
export function selectWorkspaceTarget(
  projectRoots: readonly string[],
  activeFilePath?: string,
  stickyProjectPath?: string,
): WorkspaceTarget {
  const uniqueRoots = [...new Set(projectRoots)].sort();
  if (uniqueRoots.length === 0) {
    return { kind: "none" };
  }

  if (activeFilePath) {
    const matching = uniqueRoots
      .filter((root) => isPathWithin(root, activeFilePath))
      .sort((left, right) => right.length - left.length);
    if (matching.length > 0) {
      return {
        kind: "single",
        projectPath: matching[0],
        allProjects: uniqueRoots,
      };
    }
  }

  if (uniqueRoots.length === 1) {
    return {
      kind: "single",
      projectPath: uniqueRoots[0],
      allProjects: uniqueRoots,
    };
  }

  if (stickyProjectPath && uniqueRoots.includes(stickyProjectPath)) {
    return {
      kind: "single",
      projectPath: stickyProjectPath,
      allProjects: uniqueRoots,
    };
  }

  return { kind: "multiple", projectPaths: uniqueRoots };
}
