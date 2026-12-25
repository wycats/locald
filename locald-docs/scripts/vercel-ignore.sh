#!/bin/sh
# Vercel Ignored Build Step for locald-docs.
# Exit 0 to skip the build; exit 1 to proceed with the build.
set -eu

# Fail open when there is no previous deployed SHA (first deploy or shallow
# clone without the previous commit) so real docs deployments are never skipped.
if [ -z "${VERCEL_GIT_PREVIOUS_SHA:-}" ]; then
  exit 1
fi

if ! git cat-file -e "${VERCEL_GIT_PREVIOUS_SHA}^{commit}" 2>/dev/null; then
  exit 1
fi

git diff --quiet "${VERCEL_GIT_PREVIOUS_SHA}" HEAD -- \
  locald-docs \
  docs/design \
  features.toml \
  vercel.json \
  pnpm-lock.yaml \
  pnpm-workspace.yaml \
  package.json
