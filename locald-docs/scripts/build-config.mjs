import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

export function resolveDocsChannel(env = process.env) {
  return env.LOCALD_DOCS_CHANNEL === "nightly" ? "nightly" : "stable";
}

export function resolveDocsSite(env = process.env) {
  const explicit = env.LOCALD_DOCS_SITE?.trim();
  if (explicit) {
    return explicit.replace(/\/+$/, "");
  }

  const vercelHost =
    env.VERCEL_PROJECT_PRODUCTION_URL?.trim() || env.VERCEL_URL?.trim();
  if (vercelHost) {
    const withScheme = /^https?:\/\//i.test(vercelHost)
      ? vercelHost
      : `https://${vercelHost}`;
    return withScheme.replace(/\/+$/, "");
  }

  return "https://docs.locald.localhost";
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  const distDir = path.resolve(process.cwd(), "dist");
  fs.mkdirSync(distDir, { recursive: true });
  fs.writeFileSync(
    path.join(distDir, ".locald-docs-channel"),
    resolveDocsChannel(),
  );
  fs.writeFileSync(path.join(distDir, ".locald-docs-site"), resolveDocsSite());
}
