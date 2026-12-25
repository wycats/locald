import * as vscode from "vscode";
import {
  formatBinaryIdentity,
  projectStatus,
  type ProjectStatusInfo,
} from "./daemon-client.js";
import type { ControllerSnapshot } from "./editor-controller.js";
import { isDaemonUnavailableError } from "./ipc-client.js";
import {
  projectStatusPresentation,
  serviceDestination,
  serviceDisplayName,
  servicesWithStableOrigins,
} from "./service-presentation.js";

const POLL_INTERVAL_MS = 5_000;

export class StatusBar implements vscode.Disposable {
  private readonly dashboardItem: vscode.StatusBarItem;
  private readonly webItem: vscode.StatusBarItem;
  private timer: ReturnType<typeof setInterval> | undefined;
  private readonly getSnapshot: () => ControllerSnapshot;
  private readonly recoverEditorDemand: (paused: boolean) => void;
  private readonly log: vscode.LogOutputChannel;
  private wasUnreachable = false;
  private consecutiveFailures = 0;
  private disposed = false;

  constructor(
    getSnapshot: () => ControllerSnapshot,
    log: vscode.LogOutputChannel,
    recoverEditorDemand: (paused: boolean) => void,
  ) {
    this.getSnapshot = getSnapshot;
    this.log = log;
    this.recoverEditorDemand = recoverEditorDemand;

    this.dashboardItem = vscode.window.createStatusBarItem(
      vscode.StatusBarAlignment.Left,
      51,
    );
    this.dashboardItem.command = "locald.openDashboard";

    this.webItem = vscode.window.createStatusBarItem(
      vscode.StatusBarAlignment.Left,
      50,
    );
    this.webItem.command = "locald.openWebService";
  }

  sync(): void {
    if (this.disposed) {
      return;
    }
    const snapshot = this.getSnapshot();
    if (!snapshot.projectPath) {
      this.stopPolling();
      this.wasUnreachable = false;
      this.consecutiveFailures = 0;
      this.webItem.hide();

      if (snapshot.workspaceProjects.length > 1) {
        this.dashboardItem.command = "locald.selectProject";
        this.dashboardItem.text = `$(server) locald · ${snapshot.workspaceProjects.length} projects`;
        this.dashboardItem.tooltip = [
          "Multiple locald projects in this window.",
          "Click to select a project, or focus a file inside one.",
          "",
          ...snapshot.workspaceProjects,
        ].join("\n");
        this.dashboardItem.show();
      } else {
        this.dashboardItem.hide();
      }
      return;
    }

    this.dashboardItem.command = "locald.openDashboard";
    this.dashboardItem.show();
    this.startPolling();
    void this.refresh();
  }

  private startPolling(): void {
    if (this.timer !== undefined) {
      return;
    }
    this.timer = setInterval(() => {
      void this.refresh();
    }, POLL_INTERVAL_MS);
  }

  private stopPolling(): void {
    if (this.timer !== undefined) {
      clearInterval(this.timer);
      this.timer = undefined;
    }
  }

  private async refresh(): Promise<void> {
    if (this.disposed) {
      return;
    }
    const { projectPath } = this.getSnapshot();
    if (!projectPath) {
      this.stopPolling();
      return;
    }

    try {
      const info = await projectStatus(projectPath);
      if (this.wasUnreachable) {
        this.log.info(
          `locald daemon reachable again after ${this.consecutiveFailures} failed status poll${this.consecutiveFailures === 1 ? "" : "s"}`,
        );
        this.wasUnreachable = false;
        this.recoverEditorDemand(info.availability?.paused === true);
      }
      this.consecutiveFailures = 0;
      this.dashboardItem.command = "locald.openDashboard";
      this.updateDashboard(info);
      this.updateWebItem(info);
    } catch (error) {
      this.consecutiveFailures += 1;
      const message = formatError(error);
      if (!this.wasUnreachable) {
        this.log.warn(
          `locald status poll failed; retrying every ${POLL_INTERVAL_MS / 1000}s using ${formatBinaryIdentity()}: ${message}`,
        );
      } else if (this.consecutiveFailures % 12 === 0) {
        this.log.warn(
          `locald status poll still failing after ${this.consecutiveFailures} attempts: ${message}`,
        );
      }
      this.wasUnreachable = true;
      this.webItem.hide();

      if (isDaemonUnavailableError(error)) {
        this.dashboardItem.command = "locald.ensureProject";
        this.dashboardItem.text = "$(debug-disconnect) locald · daemon stopped";
        this.dashboardItem.tooltip = [
          "locald daemon is not running.",
          "Click to start locald and ensure this project.",
          "",
          `Binary: ${formatBinaryIdentity()}`,
        ].join("\n");
      } else {
        this.dashboardItem.command = "locald.openDashboard";
        this.dashboardItem.text = "$(warning) locald · unreachable";
        this.dashboardItem.tooltip = [
          "locald — unable to reach daemon",
          `Retrying every ${POLL_INTERVAL_MS / 1000}s.`,
          "",
          `Binary: ${formatBinaryIdentity()}`,
          "",
          message,
        ].join("\n");
      }
    }
  }

  private updateDashboard(info: ProjectStatusInfo): void {
    const presentation = projectStatusPresentation(info);
    this.dashboardItem.text = presentation.text;
    this.dashboardItem.tooltip = presentation.tooltip;
  }

  private updateWebItem(info: ProjectStatusInfo): void {
    const webServices = servicesWithStableOrigins(info.service_details ?? []);

    if (webServices.length === 0) {
      this.webItem.hide();
      return;
    }

    if (webServices.length === 1) {
      const svc = webServices[0];
      const label = serviceDisplayName(svc);
      this.webItem.text = `$(globe) ${label}`;
      this.webItem.tooltip = serviceDestination(svc) ?? label;
    } else {
      this.webItem.text = `$(globe) ${webServices.length} sites`;
      this.webItem.tooltip = webServices
        .map((svc) => serviceDisplayName(svc))
        .join(", ");
    }
    this.webItem.show();
  }

  dispose(): void {
    this.disposed = true;
    this.stopPolling();
    this.dashboardItem.dispose();
    this.webItem.dispose();
  }
}

function formatError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
