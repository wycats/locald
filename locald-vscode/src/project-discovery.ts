export const LOCALD_CONFIG_GLOB = "**/{locald.toml,Procfile}";
export const LOCALD_CONFIG_EXCLUDE =
  "**/{.git,node_modules,target,dist,build,.next}/**";

export interface ProjectConfigUri {
  fsPath: string;
}

export type ProjectConfigFinder = (
  include: string,
  exclude: string,
) => PromiseLike<readonly ProjectConfigUri[]>;

export async function findProjectConfigPaths(
  findFiles: ProjectConfigFinder,
): Promise<string[]> {
  const configs = await findFiles(
    LOCALD_CONFIG_GLOB,
    LOCALD_CONFIG_EXCLUDE,
  );
  // If a directory has both `locald.toml` and `Procfile`, prefer `locald.toml`
  // so the same project root is never listed twice.
  const byDir = new Map<string, string>();
  for (const config of configs) {
    const fsPath = config.fsPath;
    const sep = Math.max(fsPath.lastIndexOf("/"), fsPath.lastIndexOf("\\"));
    const dir = sep >= 0 ? fsPath.slice(0, sep) : "";
    const existing = byDir.get(dir);
    if (!existing || fsPath.endsWith("locald.toml")) {
      byDir.set(dir, fsPath);
    }
  }
  // Ignore a nested `Procfile` when an ancestor directory already declares
  // `locald.toml`, so sub-package Procfiles don't shadow or create ambiguity
  // against the enclosing locald project.
  const tomlDirs = [...byDir.entries()]
    .filter(([, filePath]) => filePath.endsWith("locald.toml"))
    .map(([dir]) => dir);
  return [...byDir.entries()]
    .filter(([dir, filePath]) => {
      if (filePath.endsWith("locald.toml")) {
        return true;
      }
      return !tomlDirs.some(
        (parent) =>
          parent.length > 0 &&
          dir !== parent &&
          (dir.startsWith(`${parent}/`) || dir.startsWith(`${parent}\\`)),
      );
    })
    .map(([, filePath]) => filePath);
}
