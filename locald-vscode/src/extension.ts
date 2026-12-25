import { basename } from "node:path";
import * as vscode from "vscode";
import {
  ensureEditorProject,
  formatBinaryIdentity,
  pauseProject,
  projectStatus,
  releaseEditorProject,
  renewEditorProject,
  restartProject,
  setAlwaysOn,
} from "./daemon-client.js";
import { EditorAvailabilityController } from "./editor-controller.js";
import { isDaemonUnavailableError } from "./ipc-client.js";
import {
  dashboardProjectUrl,
  isPublishedService,
  managedLifecycleServices,
  matchProjectService,
  serviceDisplayName,
  serviceOpenUrl,
} from "./service-presentation.js";
import { StatusBar } from "./status-bar.js";
import { registerTools } from "./tools.js";
import { discoverWorkspaceTarget } from "./workspace-project.js";

let statusBar: StatusBar | undefined;
let editorController: EditorAvailabilityController | undefined;

export const log = vscode.window.createOutputChannel("locald", { log: true });

export async function openInBrowser(
  url: string,
  reuseFilter?: string,
): Promise<void> {
  try {
    await vscode.commands.executeCommand("workbench.action.browser.open", {
      url,
      ...(reuseFilter ? { reuseUrlFilter: reuseFilter } : {}),
    });
  } catch {
    await vscode.commands.executeCommand(
      "simpleBrowser.show",
      vscode.Uri.parse(url),
    );
  }
}

export async function activate(
  context: vscode.ExtensionContext,
): Promise<void> {
  context.subscriptions.push(log);
  log.info("Extension activating...");
  log.info(`Using locald binary ${formatBinaryIdentity()}`);

  const syncContextAndStatusBar = (): void => {
    const controller = editorController;
    if (!controller) {
      return;
    }
    void vscode.commands.executeCommand(
      "setContext",
      "locald:projectDetected",
      controller.hasProjects,
    );
    statusBar?.sync();
  };

  editorController = new EditorAvailabilityController({
    windowId: vscode.env.sessionId,
    hostPid: process.pid,
    resolveTarget: (stickyProjectPath) =>
      discoverWorkspaceTarget({ stickyProjectPath }),
    client: {
      ensure: ensureEditorProject,
      renew: renewEditorProject,
      release: releaseEditorProject,
    },
    log,
    onStateChange: syncContextAndStatusBar,
  });

  statusBar = new StatusBar(
    () =>
      editorController?.snapshot() ?? {
        projectPath: undefined,
        workspaceProjects: [],
        hasLiveDemand: false,
      },
    log,
    (paused) => {
      void editorController
        ?.recoverAfterDaemonReconnect(paused)
        .catch((error: unknown) => {
          log.warn(
            `Editor demand recovery after daemon reconnect failed: ${formatError(error)}`,
          );
        });
    },
  );
  context.subscriptions.push(statusBar);

  const resolveToolWorkspace = () =>
    discoverWorkspaceTarget({
      stickyProjectPath: editorController?.projectPath,
      includeActiveProcfile: true,
    });

  registerTools(context, editorController, resolveToolWorkspace);
  registerCommands(context, editorController, syncContextAndStatusBar);
  registerSemanticActivity(context, editorController);

  try {
    const outcome = await editorController.activate();
    if (!outcome && !editorController.hasProjects) {
      log.info("No locald project detected in the current workspace");
    }
  } catch (error) {
    if (isDaemonUnavailableError(error)) {
      log.warn(
        `locald daemon unavailable during activation: ${formatError(error)}`,
      );
    } else {
      log.warn(`locald project activation failed: ${formatError(error)}`);
      vscode.window.showWarningMessage(
        `locald: project activation failed — ${formatError(error)}`,
      );
    }
  } finally {
    syncContextAndStatusBar();
  }
}

export async function deactivate(): Promise<void> {
  const controller = editorController;
  editorController = undefined;
  statusBar = undefined;
  if (!controller) {
    return;
  }

  try {
    await controller.releaseForShutdown();
  } catch {
    // Best effort. The daemon also expires and reaps stale window ownership.
  } finally {
    controller.dispose();
  }
}

function registerSemanticActivity(
  context: vscode.ExtensionContext,
  controller: EditorAvailabilityController,
): void {
  const syncAfterActivity = (reason: string): void => {
    void controller
      .syncCurrent(reason, { respectPause: true, bootstrap: true })
      .catch((error: unknown) => {
        log.warn(
          `Editor activity could not sync locald: ${formatError(error)}`,
        );
      });
  };

  context.subscriptions.push(
    vscode.window.onDidChangeWindowState((state) => {
      if (state.focused) {
        syncAfterActivity("window refocus");
      }
    }),
    vscode.window.onDidChangeActiveTextEditor(() => {
      if (vscode.window.state.focused) {
        syncAfterActivity("active editor change");
      }
    }),
    vscode.workspace.onDidChangeWorkspaceFolders(() => {
      if (vscode.window.state.focused) {
        syncAfterActivity("workspace folder change");
      }
    }),
  );
}

function registerCommands(
  context: vscode.ExtensionContext,
  controller: EditorAvailabilityController,
  syncUi: () => void,
): void {
  const pickCommandProject = async (
    placeHolder: string,
  ): Promise<string | undefined> => {
    const target = await discoverWorkspaceTarget({
      stickyProjectPath: controller.projectPath,
      includeActiveProcfile: true,
    });
    if (target.kind === "single") {
      return target.projectPath;
    }
    if (target.kind === "multiple") {
      const picked = await vscode.window.showQuickPick(
        target.projectPaths.map((projectPath) => ({
          label: basename(projectPath),
          description: projectPath,
        })),
        { placeHolder },
      );
      return picked?.description;
    }
    throw new Error(
      "no locald project (locald.toml, Procfile, or active draft) found in the current workspace",
    );
  };

  context.subscriptions.push(
    vscode.commands.registerCommand("locald.openDashboard", async () => {
      try {
        const projectPath = controller.projectPath;
        const url = dashboardProjectUrl(projectPath);
        await openInBrowser(url, "https://locald.localhost/**");
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: dashboard unavailable — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.selectProject", async () => {
      try {
        const target = await discoverWorkspaceTarget({
          stickyProjectPath: controller.projectPath,
          includeActiveProcfile: true,
        });
        if (target.kind === "none") {
          await openInBrowser(
            dashboardProjectUrl(),
            "https://locald.localhost/**",
          );
          return;
        }
        const projects =
          target.kind === "single" ? target.allProjects : target.projectPaths;
        const picked = await vscode.window.showQuickPick(
          [
            ...projects.map((projectPath) => ({
              label: basename(projectPath),
              description: projectPath,
              action: "project" as const,
            })),
            {
              label: "$(globe) Open locald Dashboard",
              description: "https://locald.localhost",
              action: "dashboard" as const,
            },
          ],
          { placeHolder: "Select a locald project for this window" },
        );
        if (!picked) {
          return;
        }
        if (picked.action === "dashboard") {
          await openInBrowser(
            dashboardProjectUrl(),
            "https://locald.localhost/**",
          );
          return;
        }
        await controller.selectProject(picked.description);
        syncUi();
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: project selection failed — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.ensureProject", async () => {
      try {
        const projectPath = await pickCommandProject(
          "Select a locald project to ensure / resume",
        );
        if (!projectPath) {
          return;
        }
        const outcome = await controller.selectProject(
          projectPath,
          "explicit resume",
        );
        syncUi();
        if (outcome.kind === "superseded") {
          vscode.window.showInformationMessage(
            `locald: ${outcome.superseded.project_name ?? basename(projectPath)} is ${outcome.superseded.state}`,
          );
        }
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: ensure failed — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.openWebService", async () => {
      try {
        const projectPath = await pickCommandProject(
          "Select a locald project to open",
        );
        if (!projectPath) {
          return;
        }
        const outcome = await controller.selectProject(
          projectPath,
          "open web service",
        );
        syncUi();
        if (outcome.kind === "superseded") {
          vscode.window.showInformationMessage(
            `locald: project is ${outcome.superseded.state}`,
          );
          return;
        }
        const webServices = outcome.result.services.filter(
          (service) => service.url,
        );

        if (webServices.length === 0) {
          vscode.window.showInformationMessage(
            "locald: this project has no web service URL",
          );
          return;
        }

        const info = await projectStatus(outcome.result.project_path).catch(
          () => undefined,
        );
        const resolveUrl = (serviceName: string, fallbackUrl: string) => {
          const detailed = info
            ? matchProjectService(info.service_details, serviceName)
            : undefined;
          return (detailed ? serviceOpenUrl(detailed) : undefined) ?? fallbackUrl;
        };

        if (webServices.length === 1) {
          const service = webServices[0];
          if (service.url) {
            const url = resolveUrl(service.name, service.url);
            await openInBrowser(url, `${service.url}/**`);
          }
          return;
        }

        const picked = await vscode.window.showQuickPick(
          webServices.map((service) => ({
            label: serviceDisplayName(service),
            description: service.url
              ? resolveUrl(service.name, service.url)
              : undefined,
            reuseOrigin: service.url ?? undefined,
            detail: service.publication?.explanation,
          })),
          { placeHolder: "Open web service" },
        );
        if (picked?.description) {
          await openInBrowser(
            picked.description,
            picked.reuseOrigin ? `${picked.reuseOrigin}/**` : undefined,
          );
        }
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: web service unavailable — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.restartServices", async () => {
      try {
        const projectPath = await pickCommandProject(
          "Select a locald project to restart",
        );
        if (!projectPath) {
          return;
        }
        const initial = await projectStatus(projectPath, { bootstrap: true });
        const managed = managedLifecycleServices(initial.service_details);
        if (managed.length === 0) {
          throw new Error(
            "this project has no locald-managed services to restart; use each published service's owning workflow",
          );
        }
        await restartProject(projectPath);
        const final = await projectStatus(projectPath);
        const published = final.service_details.filter((service) =>
          isPublishedService(service),
        ).length;
        syncUi();
        vscode.window.showInformationMessage(
          published > 0
            ? `locald: managed services restarted; ${published} published service${published === 1 ? " remains" : "s remain"} externally managed`
            : "locald: managed services restarted",
        );
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: restart failed — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.stopServices", async () => {
      try {
        const projectPath = await pickCommandProject(
          "Select a locald project to pause",
        );
        if (!projectPath) {
          return;
        }
        await pauseProject(projectPath);
        controller.markPaused(projectPath);
        syncUi();
        vscode.window.showInformationMessage("locald: project paused");
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: pause failed — ${formatError(error)}`,
        );
      }
    }),
    vscode.commands.registerCommand("locald.toggleAlwaysOn", async () => {
      try {
        const projectPath = await pickCommandProject(
          "Select a locald project to toggle Always On",
        );
        if (!projectPath) {
          return;
        }
        const info = await projectStatus(projectPath, { bootstrap: true });
        const nextEnabled = !(info.availability?.always_on === true);
        await setAlwaysOn(projectPath, nextEnabled);
        syncUi();
        vscode.window.showInformationMessage(
          nextEnabled
            ? "locald: Always On enabled"
            : "locald: Always On disabled",
        );
      } catch (error) {
        vscode.window.showErrorMessage(
          `locald: Always On toggle failed — ${formatError(error)}`,
        );
      }
    }),
  );
}

function formatError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
