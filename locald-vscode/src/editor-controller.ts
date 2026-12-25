import {
  type EnsureEditorOutcome,
} from "./daemon-client.js";
import { isDaemonUnavailableError } from "./ipc-client.js";
import type { WorkspaceTarget } from "./project-selection.js";

export const EDITOR_RENEWAL_INTERVAL_MS = 30_000;

export interface EditorEnsureOptions {
  respectPause?: boolean;
  bootstrap?: boolean;
}

export interface EditorLifecycleClient {
  ensure(
    projectPath: string,
    windowId: string,
    hostPid: number,
    options?: EditorEnsureOptions,
  ): Promise<EnsureEditorOutcome>;
  renew(
    projectPath: string,
    windowId: string,
    hostPid: number,
  ): Promise<void>;
  release(
    projectPath: string,
    windowId: string,
    hostPid: number,
  ): Promise<void>;
}

export interface ControllerLog {
  info(message: string): void;
  warn(message: string): void;
}

export type WorkspaceTargetResolver = (
  stickyProjectPath?: string,
) => Promise<WorkspaceTarget>;

export type RenewalScheduler = (
  renew: () => void,
  intervalMs: number,
) => () => void;

export interface ControllerSnapshot {
  projectPath: string | undefined;
  workspaceProjects: readonly string[];
  hasLiveDemand: boolean;
}

export class EditorAvailabilityController {
  private readonly windowId: string;
  private readonly hostPid: number;
  private readonly resolveTarget: WorkspaceTargetResolver;
  private readonly client: EditorLifecycleClient;
  private readonly log: ControllerLog;
  private readonly renewalIntervalMs: number;
  private readonly scheduleRenewal: RenewalScheduler;
  private readonly onStateChange: (() => void) | undefined;
  private currentPath: string | undefined;
  private selectedRoot: string | undefined;
  private workspaceProjectsList: string[] = [];
  private liveDemand = false;
  private readonly siblingDemandPaths = new Set<string>();
  private readonly uncertainRenewalPaths = new Set<string>();
  private cancelHeartbeat: (() => void) | undefined;
  private pending: Promise<void> = Promise.resolve();
  private disposed = false;

  constructor(options: {
    windowId: string;
    hostPid: number;
    resolveTarget: WorkspaceTargetResolver;
    client: EditorLifecycleClient;
    log: ControllerLog;
    renewalIntervalMs?: number;
    scheduleRenewal?: RenewalScheduler;
    onStateChange?: () => void;
  }) {
    this.windowId = options.windowId;
    this.hostPid = options.hostPid;
    this.resolveTarget = options.resolveTarget;
    this.client = options.client;
    this.log = options.log;
    this.renewalIntervalMs =
      options.renewalIntervalMs ?? EDITOR_RENEWAL_INTERVAL_MS;
    this.scheduleRenewal =
      options.scheduleRenewal ??
      ((renew, intervalMs) => {
        const timer = setInterval(renew, intervalMs);
        return () => clearInterval(timer);
      });
    this.onStateChange = options.onStateChange;
  }

  get projectPath(): string | undefined {
    return this.currentPath;
  }

  get workspaceProjects(): readonly string[] {
    return this.workspaceProjectsList;
  }

  get hasProjects(): boolean {
    return (
      this.workspaceProjectsList.length > 0 || this.currentPath !== undefined
    );
  }

  snapshot(): ControllerSnapshot {
    return {
      projectPath: this.currentPath,
      workspaceProjects: [...this.workspaceProjectsList],
      hasLiveDemand: this.liveDemand,
    };
  }

  async activate(): Promise<EnsureEditorOutcome | undefined> {
    return this.syncCurrent("activation", {
      respectPause: true,
      bootstrap: true,
    });
  }

  /**
   * Synchronize editor availability for ambient window events (activation,
   * window refocus, active editor change, workspace folder change). Respects
   * explicit project Pause barriers by default.
   */
  async syncCurrent(
    reason: string,
    options: EditorEnsureOptions = { respectPause: true, bootstrap: true },
  ): Promise<EnsureEditorOutcome | undefined> {
    return this.enqueue(() => this.syncCurrentWithinQueue(reason, options));
  }

  /**
   * Explicitly ensure readiness for the active project (or an explicitly named
   * project path), crossing any Pause barrier.
   */
  async ensureExplicit(
    reason: string,
    explicitProjectPath?: string,
  ): Promise<EnsureEditorOutcome | undefined> {
    if (explicitProjectPath) {
      return this.enqueue(() =>
        this.ensureExplicitTargetWithinQueue(explicitProjectPath, reason),
      );
    }
    return this.enqueue(() =>
      this.syncCurrentWithinQueue(reason, {
        respectPause: false,
        bootstrap: true,
      }),
    );
  }

  /**
   * Adopt a specific project in a multi-project window and ensure it is ready.
   */
  async selectProject(
    projectPath: string,
    reason = "project selection",
  ): Promise<EnsureEditorOutcome> {
    return this.enqueue(() =>
      this.adoptProjectWithinQueue(projectPath, reason, {
        respectPause: false,
        bootstrap: true,
      }),
    );
  }

  /**
   * Record an explicit Pause so the controller stops renewing a paused lease
   * immediately without dropping the tracked project.
   */
  markPaused(projectPath?: string): void {
    if (projectPath) {
      this.siblingDemandPaths.delete(projectPath);
    }
    if (!projectPath || projectPath === this.currentPath) {
      this.liveDemand = false;
      this.notifyStateChange();
    }
    this.syncHeartbeat();
  }

  async recoverAfterDaemonReconnect(
    paused: boolean,
  ): Promise<EnsureEditorOutcome | undefined> {
    if (paused) {
      this.liveDemand = false;
      this.syncHeartbeat();
      this.log.info(
        "locald daemon recovered while the current project is paused; preserving the pause",
      );
      this.notifyStateChange();
      return undefined;
    }
    return this.syncCurrent("daemon recovery", {
      respectPause: true,
      bootstrap: false,
    });
  }

  async renewCurrent(): Promise<void> {
    const directPaths = this.directRenewalPaths();
    if (!this.disposed && directPaths.length > 0) {
      await Promise.all(
        directPaths.map((projectPath) => this.renewProject(projectPath)),
      );
      return;
    }

    await this.enqueue(async () => {
      if (this.disposed) {
        return;
      }
      const paths = this.steadyRenewalPaths();
      if (paths.length === 0) {
        return;
      }
      await Promise.all(
        paths.map((projectPath) => this.renewProject(projectPath)),
      );
    });
  }

  async releaseCurrent(): Promise<void> {
    await this.enqueue(async () => {
      await this.releaseCurrentWithinQueue();
    });
  }

  /**
   * Best-effort shutdown release that does not queue behind a slow in-flight
   * ensure operation when the VS Code window is closing.
   */
  async releaseForShutdown(): Promise<void> {
    this.disposed = true;
    this.stopHeartbeat();
    const projectPaths = new Set([
      ...this.uncertainRenewalPaths,
      ...this.siblingDemandPaths,
    ]);
    if (this.currentPath && this.liveDemand) {
      projectPaths.add(this.currentPath);
    }
    this.currentPath = undefined;
    this.selectedRoot = undefined;
    this.liveDemand = false;
    this.siblingDemandPaths.clear();
    this.uncertainRenewalPaths.clear();
    await Promise.all(
      [...projectPaths].map(async (projectPath) => {
        try {
          await this.client.release(projectPath, this.windowId, this.hostPid);
        } catch {
          // Best effort. The daemon expires and reaps stale window demands.
        }
      }),
    );
  }

  dispose(): void {
    this.disposed = true;
    this.stopHeartbeat();
  }

  private syncHeartbeat(): void {
    if (this.disposed) {
      this.stopHeartbeat();
      return;
    }
    const needsHeartbeat =
      (this.currentPath !== undefined && this.liveDemand) ||
      this.siblingDemandPaths.size > 0 ||
      this.uncertainRenewalPaths.size > 0;
    if (needsHeartbeat) {
      this.startHeartbeat();
    } else {
      this.stopHeartbeat();
    }
  }

  private startHeartbeat(): void {
    if (this.cancelHeartbeat !== undefined) {
      return;
    }
    this.cancelHeartbeat = this.scheduleRenewal(() => {
      void this.renewCurrent();
    }, this.renewalIntervalMs);
  }

  private stopHeartbeat(): void {
    this.cancelHeartbeat?.();
    this.cancelHeartbeat = undefined;
  }

  private notifyStateChange(): void {
    this.onStateChange?.();
  }

  private async releaseCurrentWithinQueue(): Promise<void> {
    const projectPaths = new Set([
      ...this.uncertainRenewalPaths,
      ...this.siblingDemandPaths,
    ]);
    if (this.currentPath && this.liveDemand) {
      projectPaths.add(this.currentPath);
    }
    this.currentPath = undefined;
    this.selectedRoot = undefined;
    this.liveDemand = false;
    this.siblingDemandPaths.clear();
    this.uncertainRenewalPaths.clear();
    this.syncHeartbeat();

    let firstError: unknown;
    for (const projectPath of projectPaths) {
      try {
        await this.client.release(projectPath, this.windowId, this.hostPid);
        this.log.info(`Released editor availability for ${projectPath}`);
      } catch (error) {
        firstError ??= error;
        this.log.warn(
          `Failed to release editor demand for ${projectPath}; it will expire automatically: ${formatError(error)}`,
        );
      }
    }
    this.notifyStateChange();
    if (firstError) {
      throw firstError;
    }
  }

  private async syncCurrentWithinQueue(
    reason: string,
    options: EditorEnsureOptions,
  ): Promise<EnsureEditorOutcome | undefined> {
    this.ensureNotDisposed();
    const target = await this.resolveTarget(this.selectedRoot);

    if (target.kind === "none") {
      this.workspaceProjectsList = [];
      await this.releaseCurrentWithinQueue();
      return undefined;
    }

    if (target.kind === "multiple") {
      this.workspaceProjectsList = [...target.projectPaths];
      if (
        this.currentPath ||
        this.siblingDemandPaths.size > 0 ||
        this.uncertainRenewalPaths.size > 0
      ) {
        await this.releaseCurrentWithinQueue();
      } else {
        this.notifyStateChange();
      }
      return undefined;
    }

    this.workspaceProjectsList = [...target.allProjects];
    return this.adoptProjectWithinQueue(target.projectPath, reason, options);
  }

  private async ensureExplicitTargetWithinQueue(
    projectPath: string,
    reason: string,
  ): Promise<EnsureEditorOutcome> {
    this.ensureNotDisposed();
    // If the window already tracks a different project, ensure the requested
    // sibling project directly without stealing or releasing the user's focused
    // editor project, while tracking its demand for heartbeat renewal and
    // teardown release.
    if (
      this.currentPath &&
      this.currentPath !== projectPath &&
      this.selectedRoot !== projectPath
    ) {
      this.uncertainRenewalPaths.add(projectPath);
      this.syncHeartbeat();
      let outcome: EnsureEditorOutcome;
      try {
        outcome = await this.client.ensure(
          projectPath,
          this.windowId,
          this.hostPid,
          { respectPause: false, bootstrap: true },
        );
      } catch (error) {
        if (isDaemonUnavailableError(error)) {
          this.uncertainRenewalPaths.delete(projectPath);
        }
        this.syncHeartbeat();
        throw error;
      }
      this.logEnsureOutcome(projectPath, reason, outcome);
      const confirmedPath =
        outcome.kind === "ready"
          ? outcome.result.project_path
          : outcome.superseded.project_path;
      this.uncertainRenewalPaths.delete(projectPath);
      this.uncertainRenewalPaths.delete(confirmedPath);
      if (outcome.kind === "ready" && confirmedPath !== this.currentPath) {
        this.siblingDemandPaths.add(confirmedPath);
      } else {
        this.siblingDemandPaths.delete(confirmedPath);
      }
      this.syncHeartbeat();
      return outcome;
    }
    return this.adoptProjectWithinQueue(projectPath, reason, {
      respectPause: false,
      bootstrap: true,
    });
  }

  private async adoptProjectWithinQueue(
    nextPath: string,
    reason: string,
    options: EditorEnsureOptions,
  ): Promise<EnsureEditorOutcome> {
    this.ensureNotDisposed();
    const previousPath = this.currentPath;
    const previousHadDemand = this.liveDemand;
    this.selectedRoot = nextPath;
    this.uncertainRenewalPaths.add(nextPath);
    // Start heartbeats before awaiting ensure so long cold builds (>2m) keep
    // their daemon-published VsCodeWindow lease alive until readiness checks.
    this.syncHeartbeat();

    let outcome: EnsureEditorOutcome;
    try {
      outcome = await this.client.ensure(
        nextPath,
        this.windowId,
        this.hostPid,
        options,
      );
    } catch (error) {
      if (isDaemonUnavailableError(error)) {
        // The daemon was not running, so no demand could have been published.
        this.uncertainRenewalPaths.delete(nextPath);
        this.currentPath = nextPath;
        this.liveDemand = false;
      }
      this.syncHeartbeat();
      this.notifyStateChange();
      throw error;
    }

    this.logEnsureOutcome(nextPath, reason, outcome);
    const confirmedPath =
      outcome.kind === "ready"
        ? outcome.result.project_path
        : outcome.superseded.project_path;

    this.uncertainRenewalPaths.delete(nextPath);
    this.uncertainRenewalPaths.delete(confirmedPath);
    this.siblingDemandPaths.delete(confirmedPath);
    this.currentPath = confirmedPath;
    this.liveDemand = outcome.kind === "ready";

    for (const uncertainPath of [...this.uncertainRenewalPaths]) {
      if (uncertainPath === previousPath) {
        continue;
      }
      try {
        await this.client.release(uncertainPath, this.windowId, this.hostPid);
        this.uncertainRenewalPaths.delete(uncertainPath);
        this.log.info(
          `Released uncertain editor availability for ${uncertainPath}`,
        );
      } catch (error) {
        this.log.warn(
          `Failed to release uncertain editor demand for ${uncertainPath}; renewal will preserve it for cleanup retry: ${formatError(error)}`,
        );
      }
    }

    if (previousPath && previousPath !== confirmedPath) {
      this.uncertainRenewalPaths.delete(previousPath);
      if (previousHadDemand && !this.siblingDemandPaths.has(previousPath)) {
        try {
          await this.client.release(previousPath, this.windowId, this.hostPid);
        } catch (error) {
          this.log.warn(
            `Failed to release previous editor demand for ${previousPath}; it will expire automatically: ${formatError(error)}`,
          );
        }
      }
    }

    this.syncHeartbeat();
    this.notifyStateChange();
    return outcome;
  }

  private logEnsureOutcome(
    projectPath: string,
    reason: string,
    outcome: EnsureEditorOutcome,
  ): void {
    if (outcome.kind === "ready") {
      this.log.info(
        `Editor availability ready for ${outcome.result.project_path} after ${reason}`,
      );
      return;
    }
    this.log.info(
      `Editor availability for ${outcome.superseded.project_path || projectPath} stayed ${outcome.superseded.state} after ${reason}`,
    );
  }

  private steadyRenewalPaths(): string[] {
    const projectPaths = new Set(this.siblingDemandPaths);
    if (this.currentPath && this.liveDemand) {
      projectPaths.add(this.currentPath);
    }
    return [...projectPaths];
  }

  private directRenewalPaths(): string[] {
    const projectPaths = new Set(this.uncertainRenewalPaths);
    if (projectPaths.size > 0) {
      for (const path of this.steadyRenewalPaths()) {
        projectPaths.add(path);
      }
    }
    return [...projectPaths];
  }

  private async renewProject(projectPath: string): Promise<void> {
    try {
      await this.client.renew(projectPath, this.windowId, this.hostPid);
    } catch (error) {
      this.log.warn(
        `Failed to renew editor demand for ${projectPath}; the next semantic activity will ensure it again: ${formatError(error)}`,
      );
    }
  }

  private ensureNotDisposed(): void {
    if (this.disposed) {
      throw new Error("editor availability controller is disposed");
    }
  }

  private enqueue<T>(operation: () => Promise<T>): Promise<T> {
    const result = this.pending.then(operation, operation);
    this.pending = result.then(
      () => undefined,
      () => undefined,
    );
    return result;
  }
}

function formatError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
