import { dirname, isAbsolute, join, relative, sep } from "node:path";

/**
 * Explicit opt-in configuration file for automatic workspace discovery.
 * Bare Procfiles are intentionally excluded from automatic activation/discovery
 * so opening an arbitrary repo with a Heroku/Foreman Procfile never auto-starts
 * services without explicit user action.
 */
export const LOCALD_CONFIG_GLOB = "**/locald.toml";
export const LOCALD_CONFIG_EXCLUDE =
  "**/{.git,node_modules,target,dist,build,out,coverage,.next,.nuxt,.vercel,.output,.svelte-kit,.astro,.turbo,.cache,.venv,venv,__pycache__,vendor}/**";

export interface ProjectConfigUri {
  fsPath: string;
}

export type ProjectConfigFinder = (
  include: string,
  exclude: string,
) => PromiseLike<readonly ProjectConfigUri[]>;

export function isPathWithin(root: string, candidate: string): boolean {
  const rel = relative(root, candidate);
  return (
    rel === "" ||
    (rel !== ".." && !rel.startsWith(`..${sep}`) && !isAbsolute(rel))
  );
}

/**
 * Walk upward from a file or directory to find the nearest enclosing locald
 * project root (matching CLI nearest-config precedence). Prefers `locald.toml`;
 * checks `Procfile` only when explicitly requested (user command / LM tool) and
 * never lets a nested `Procfile` shadow an enclosing `locald.toml`.
 */
export function findNearestProjectRoot(
  startPath: string,
  options: {
    exists(path: string): boolean;
    includeProcfile?: boolean;
    boundaryRoots?: readonly string[];
  },
): string | undefined {
  const boundaries = options.boundaryRoots ?? [];
  const withinBoundary = (dir: string): boolean =>
    boundaries.length === 0 ||
    boundaries.some((root) => isPathWithin(root, dir));

  let current = startPath;
  let nearestProcfileDir: string | undefined;

  while (true) {
    if (!withinBoundary(current)) {
      break;
    }
    if (options.exists(join(current, "locald.toml"))) {
      return current;
    }
    if (
      options.includeProcfile &&
      nearestProcfileDir === undefined &&
      options.exists(join(current, "Procfile"))
    ) {
      nearestProcfileDir = current;
    }
    const parent = dirname(current);
    if (parent === current) {
      break;
    }
    current = parent;
  }

  return nearestProcfileDir;
}

export function findDirectWorkspaceRoots(
  workspaceFolders: readonly string[],
  options: {
    exists(path: string): boolean;
    includeProcfile?: boolean;
  },
): string[] {
  const includeProcfile = options.includeProcfile ?? false;
  return workspaceFolders.filter(
    (folder) =>
      options.exists(join(folder, "locald.toml")) ||
      (includeProcfile && options.exists(join(folder, "Procfile"))),
  );
}

export async function findWorkspaceConfigRoots(
  findFiles: ProjectConfigFinder,
): Promise<string[]> {
  const configs = await findFiles(LOCALD_CONFIG_GLOB, LOCALD_CONFIG_EXCLUDE);
  const roots = new Set<string>();
  for (const config of configs) {
    roots.add(dirname(config.fsPath));
  }
  return [...roots].sort();
}

/**
 * Project daemon-known checkouts (including unsaved `locald try` drafts and
 * explicitly registered Procfile checkouts) into the current VS Code workspace
 * folders.
 */
export function filterRegisteredWorkspaceProjects(
  workspaceFolders: readonly string[],
  registeredPaths: readonly string[],
): string[] {
  if (workspaceFolders.length === 0) {
    return [];
  }
  const matches = new Set<string>();
  for (const projectPath of registeredPaths) {
    if (workspaceFolders.some((folder) => isPathWithin(folder, projectPath))) {
      matches.add(projectPath);
    }
  }
  return [...matches].sort();
}

export function mergeProjectRoots(
  ...groups: readonly (readonly string[])[]
): string[] {
  const roots = new Set<string>();
  for (const group of groups) {
    for (const root of group) {
      if (root.length > 0) {
        roots.add(root);
      }
    }
  }
  return [...roots].sort();
}
