import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, join } from "node:path";
import {
  isDaemonUnavailableError,
  sendIpcNdjsonRequest,
  sendIpcRequest,
  unwrapIpcResponse,
  type IpcRequestOptions,
} from "./ipc-client.js";
import type {
  EnsureProjectResult,
  EnsureProjectSuperseded,
  LogEntry,
  ProjectListEntry,
  ProjectStatusInfo,
} from "./generated/wire-types.js";

// Lifecycle requests (ensure, restart, pause, Always On) defer readiness
// deadlines to the daemon, because multi-service cold builds run `prepare()`
// plus per-service readiness waits sequentially. Window teardown uses
// `releaseForShutdown()` with its own short timeout so it never wedges behind
// an in-flight lifecycle request.
export const LIFECYCLE_IPC_TIMEOUT_MS = 0;
const BOOTSTRAP_TIMEOUT_MS = 30_000;
const RELEASE_TIMEOUT_MS = 3_000;

export type {
  DraftInfo,
  EnsureProjectResult,
  EnsureProjectSuperseded,
  EnsuredServiceStatus,
  LogEntry,
  ProjectAvailabilityStatus,
  ProjectLifecycleState,
  ProjectListEntry,
  ProjectStatusInfo,
  PublicationState,
  PublicationStatus,
  ServiceStatus,
} from "./generated/wire-types.js";

export type EnsureEditorOutcome =
  | { kind: "ready"; result: EnsureProjectResult }
  | { kind: "superseded"; superseded: EnsureProjectSuperseded };

export type LocaldBinarySource =
  | "LOCALD_BINARY"
  | "local install"
  | "cargo fallback"
  | "PATH";

export interface LocaldBinaryIdentity {
  path: string;
  source: LocaldBinarySource;
}

let cachedBinaryIdentity: LocaldBinaryIdentity | undefined;
let inflightBootstrap: Promise<void> | undefined;

export function getBinaryIdentity(): LocaldBinaryIdentity {
  cachedBinaryIdentity ??= resolveBinaryIdentity();
  return cachedBinaryIdentity;
}

export function formatBinaryIdentity(identity = getBinaryIdentity()): string {
  return `${identity.path} (${identity.source})`;
}

function resolveBinaryIdentity(): LocaldBinaryIdentity {
  return resolveBinaryIdentityFrom({
    configuredPath: process.env.LOCALD_BINARY,
    homeDirectory: homedir(),
    path: process.env.PATH,
    exists: existsSync,
  });
}

export function resolveBinaryIdentityFrom(options: {
  configuredPath?: string;
  homeDirectory: string;
  path?: string;
  exists(path: string): boolean;
}): LocaldBinaryIdentity {
  const configuredPath = options.configuredPath?.trim();
  if (configuredPath) {
    return { path: configuredPath, source: "LOCALD_BINARY" };
  }

  const localInstallPath = join(
    options.homeDirectory,
    ".local",
    "bin",
    "locald",
  );
  if (options.exists(localInstallPath)) {
    return { path: localInstallPath, source: "local install" };
  }

  for (const directory of options.path?.split(delimiter) ?? []) {
    if (!directory) {
      continue;
    }
    const candidate = join(directory, "locald");
    if (options.exists(candidate)) {
      return { path: candidate, source: "PATH" };
    }
  }

  const cargoPath = join(options.homeDirectory, ".cargo", "bin", "locald");
  if (options.exists(cargoPath)) {
    return { path: cargoPath, source: "cargo fallback" };
  }
  return { path: "locald", source: "PATH" };
}

/**
 * Start the daemon through the CLI's shared supervised launcher (`locald status
 * --all --json`), deduplicating concurrent callers within this extension host.
 *
 * Only explicit lifecycle actions call this on `DaemonUnavailableError`; passive
 * and observational requests (`status`, `list`, `logs`, `renew`, `release`)
 * never bootstrap a stopped daemon.
 */
export function bootstrapDaemon(): Promise<void> {
  if (inflightBootstrap) {
    return inflightBootstrap;
  }
  const binary = getBinaryIdentity();
  const args = ["status", "--all", "--json"];
  inflightBootstrap = new Promise<void>((resolve, reject) => {
    execFile(
      binary.path,
      args,
      { timeout: BOOTSTRAP_TIMEOUT_MS },
      (error, _stdout, stderr) => {
        if (error) {
          const detail =
            stderr.trim() || error.message || "failed to start locald daemon";
          reject(
            new Error(
              `${formatBinaryIdentity(binary)} ${args.join(" ")} failed: ${detail}`,
            ),
          );
          return;
        }
        resolve();
      },
    );
  }).finally(() => {
    inflightBootstrap = undefined;
  });
  return inflightBootstrap;
}

async function withDaemonBootstrap<T>(
  operation: () => Promise<T>,
  allowBootstrap: boolean,
): Promise<T> {
  try {
    return await operation();
  } catch (error) {
    if (!allowBootstrap || !isDaemonUnavailableError(error)) {
      throw error;
    }
    await bootstrapDaemon();
    return operation();
  }
}

export function decodeEnsureProjectResponse(
  response: unknown,
): EnsureEditorOutcome {
  if (response && typeof response === "object") {
    const record = response as Record<string, unknown>;
    if ("ProjectEnsureSuperseded" in record) {
      return {
        kind: "superseded",
        superseded: record.ProjectEnsureSuperseded as EnsureProjectSuperseded,
      };
    }
  }
  return {
    kind: "ready",
    result: unwrapIpcResponse<EnsureProjectResult>(response, "ProjectEnsured"),
  };
}

export interface EnsureEditorOptions extends IpcRequestOptions {
  respectPause?: boolean;
  bootstrap?: boolean;
}

export async function ensureEditorProject(
  projectPath: string,
  windowId: string,
  hostPid: number,
  options: EnsureEditorOptions = {},
): Promise<EnsureEditorOutcome> {
  const respectPause = options.respectPause ?? false;
  const allowBootstrap = options.bootstrap ?? true;
  const timeoutMs = options.timeoutMs ?? LIFECYCLE_IPC_TIMEOUT_MS;

  const response = await withDaemonBootstrap(
    () =>
      sendIpcRequest<unknown>(
        {
          EditorEnsureProject: {
            project_path: projectPath,
            editor: { window_id: windowId, host_pid: hostPid },
            respect_pause: respectPause,
          },
        },
        { socketPath: options.socketPath, timeoutMs },
      ),
    allowBootstrap,
  );
  return decodeEnsureProjectResponse(response);
}

/**
 * Passively renew one live VS Code window demand. Never starts a stopped daemon.
 */
export async function renewEditorProject(
  projectPath: string,
  windowId: string,
  hostPid: number,
  options: IpcRequestOptions = {},
): Promise<void> {
  const response = await sendIpcRequest<unknown>(
    {
      EditorRenewProject: {
        project_path: projectPath,
        editor: { window_id: windowId, host_pid: hostPid },
      },
    },
    options,
  );
  unwrapIpcResponse<void>(response, "Ok");
}

/**
 * Release one VS Code window demand best-effort. Never starts a stopped daemon.
 */
export async function releaseEditorProject(
  projectPath: string,
  windowId: string,
  hostPid: number,
  options: IpcRequestOptions = {},
): Promise<void> {
  try {
    const response = await sendIpcRequest<unknown>(
      {
        EditorReleaseProject: {
          project_path: projectPath,
          editor: { window_id: windowId, host_pid: hostPid },
        },
      },
      { timeoutMs: RELEASE_TIMEOUT_MS, ...options },
    );
    unwrapIpcResponse<void>(response, "Ok");
  } catch (error) {
    if (isDaemonUnavailableError(error)) {
      return;
    }
    throw error;
  }
}

/**
 * Observe project status passively without starting a stopped daemon unless
 * `bootstrap: true` is passed by an explicit lifecycle action.
 */
export async function projectStatus(
  projectPath: string,
  options: IpcRequestOptions & { bootstrap?: boolean } = {},
): Promise<ProjectStatusInfo> {
  const response = await withDaemonBootstrap(
    () =>
      sendIpcRequest<unknown>(
        { ProjectStatus: { project_path: projectPath } },
        options,
      ),
    options.bootstrap ?? false,
  );
  return unwrapIpcResponse<ProjectStatusInfo>(response, "ProjectStatus");
}

/**
 * List daemon-known projects (including `locald try` drafts) passively without
 * starting a stopped daemon.
 */
export async function listProjects(
  options: IpcRequestOptions = {},
): Promise<ProjectListEntry[]> {
  const response = await sendIpcRequest<unknown>(
    { ProjectList: { filter: null } },
    options,
  );
  return unwrapIpcResponse<ProjectListEntry[]>(response, "ProjectList");
}

export async function pauseProject(
  projectPath: string,
  options: IpcRequestOptions = {},
): Promise<void> {
  const response = await sendIpcRequest<unknown>(
    { PauseProject: { project_path: projectPath } },
    { timeoutMs: LIFECYCLE_IPC_TIMEOUT_MS, ...options },
  );
  unwrapIpcResponse<void>(response, "Ok");
}

export async function setAlwaysOn(
  projectPath: string,
  enabled: boolean,
  options: IpcRequestOptions & { bootstrap?: boolean } = {},
): Promise<void> {
  const response = await withDaemonBootstrap(
    () =>
      sendIpcRequest<unknown>(
        { SetAlwaysOn: { project_path: projectPath, enabled } },
        { timeoutMs: LIFECYCLE_IPC_TIMEOUT_MS, ...options },
      ),
    options.bootstrap ?? enabled,
  );
  unwrapIpcResponse<void>(response, "Ok");
}

export async function restartProject(
  projectPath: string,
  options: IpcRequestOptions & { bootstrap?: boolean } = {},
): Promise<void> {
  const response = await withDaemonBootstrap(
    () =>
      sendIpcRequest<unknown>(
        { ProjectRestart: { project_path: projectPath } },
        { timeoutMs: LIFECYCLE_IPC_TIMEOUT_MS, ...options },
      ),
    options.bootstrap ?? true,
  );
  unwrapIpcResponse<void>(response, "Ok");
}

export async function restartService(
  projectPath: string,
  serviceName: string,
  options: IpcRequestOptions & { bootstrap?: boolean } = {},
): Promise<void> {
  const response = await withDaemonBootstrap(
    () =>
      sendIpcRequest<unknown>(
        { Restart: { name: serviceName, project_path: projectPath } },
        { timeoutMs: LIFECYCLE_IPC_TIMEOUT_MS, ...options },
      ),
    options.bootstrap ?? true,
  );
  unwrapIpcResponse<void>(response, "Ok");
}

/**
 * Fetch a bounded snapshot of recent logs passively over UDS IPC without
 * starting a stopped daemon or waking a paused project.
 */
export async function getProjectLogs(
  projectPath: string,
  options: IpcRequestOptions & { lines?: number; service?: string } = {},
): Promise<string> {
  const limit =
    typeof options.lines === "number" && Number.isFinite(options.lines)
      ? Math.max(1, Math.floor(options.lines))
      : 200;
  const entries = await sendIpcNdjsonRequest<LogEntry>(
    {
      Logs: {
        service: options.service ?? null,
        project_path: projectPath,
        mode: "Snapshot",
      },
    },
    options,
  );
  return formatLogEntries(entries, limit);
}

export function formatLogEntries(entries: readonly LogEntry[], limit: number): string {
  const maxLines = Number.isFinite(limit) ? Math.max(1, Math.floor(limit)) : 200;
  const slice = entries.slice(-maxLines);
  if (slice.length === 0) {
    return "";
  }
  return (
    slice
      .map((entry) => {
        const label = entry.service_name ?? entry.service;
        const stream = entry.stream === "stderr" ? " [stderr]" : "";
        return `[${label}${stream}] ${entry.message}`;
      })
      .join("\n") + "\n"
  );
}
