import * as vscode from "vscode";
import {
  getProjectLogs,
  projectStatus,
  restartProject,
  restartService,
} from "./daemon-client.js";
import type { EditorAvailabilityController } from "./editor-controller.js";
import { log, openInBrowser } from "./extension.js";
import type { WorkspaceTarget } from "./project-selection.js";
import {
  defaultServiceWithOrigin,
  isPublishedService,
  managedLifecycleServices,
  matchProjectService,
  openedServiceMessage,
  restartedServicesMessage,
  serviceOpenUrl,
} from "./service-presentation.js";

type ToolWorkspaceResolver = () => Promise<WorkspaceTarget>;

interface ProjectScopedInput {
  project_path?: string;
}

export function registerTools(
  context: vscode.ExtensionContext,
  controller: EditorAvailabilityController,
  resolveWorkspace: ToolWorkspaceResolver,
): void {
  if (!vscode.lm || typeof vscode.lm.registerTool !== "function") {
    log.warn("vscode.lm.registerTool not available — tools disabled");
    return;
  }
  log.info("Registering 5 locald language-model tools");

  context.subscriptions.push(
    vscode.lm.registerTool("locald_ensure", {
      async invoke(
        options: vscode.LanguageModelToolInvocationOptions<ProjectScopedInput>,
        _token: vscode.CancellationToken,
      ): Promise<vscode.LanguageModelToolResult> {
        const projectPath = await resolveToolProjectPath(
          resolveWorkspace,
          options.input?.project_path,
        );
        const outcome = await controller.ensureExplicit(
          "language-model readiness request",
          projectPath,
        );
        if (!outcome) {
          throw new Error("no locald project is selected");
        }
        if (outcome.kind === "superseded") {
          return textResult(
            JSON.stringify(
              {
                outcome: "superseded",
                project_path: outcome.superseded.project_path,
                project_name: outcome.superseded.project_name,
                state: outcome.superseded.state,
                reasons: outcome.superseded.reasons,
              },
              null,
              2,
            ),
          );
        }
        return textResult(
          JSON.stringify(
            {
              outcome: "ready",
              project_path: outcome.result.project_path,
              project_name: outcome.result.project_name,
              state: outcome.result.state,
              services: outcome.result.services,
              urls: outcome.result.urls,
            },
            null,
            2,
          ),
        );
      },
    } satisfies vscode.LanguageModelTool<ProjectScopedInput>),
    vscode.lm.registerTool("locald_services", {
      async invoke(
        options: vscode.LanguageModelToolInvocationOptions<ProjectScopedInput>,
        _token: vscode.CancellationToken,
      ): Promise<vscode.LanguageModelToolResult> {
        const projectPath = await resolveToolProjectPath(
          resolveWorkspace,
          options.input?.project_path,
        );
        const info = await projectStatus(projectPath);
        const services = info.service_details.map((service) => ({
          name: service.name,
          service_name: service.service_name,
          status: service.status,
          health_status: service.health_status,
          url: service.url,
          open_url: service.open_url,
          domain: service.domain,
          service_type: service.service_type,
          publication: service.publication,
        }));
        return textResult(
          JSON.stringify(
            {
              project_path: info.project_path,
              project_name: info.project_name,
              is_running: info.is_running,
              availability: info.availability ?? null,
              draft: info.draft ?? null,
              services,
            },
            null,
            2,
          ),
        );
      },
    } satisfies vscode.LanguageModelTool<ProjectScopedInput>),
    vscode.lm.registerTool("locald_restart", {
      async invoke(
        options: vscode.LanguageModelToolInvocationOptions<
          ProjectScopedInput & { service?: string }
        >,
        _token: vscode.CancellationToken,
      ): Promise<vscode.LanguageModelToolResult> {
        const projectPath = await resolveToolProjectPath(
          resolveWorkspace,
          options.input?.project_path,
        );
        const initial = await projectStatus(projectPath, { bootstrap: true });
        if (options.input?.service) {
          const service = matchProjectService(
            initial.service_details,
            options.input.service,
          );
          if (!service) {
            throw new Error(`service ${options.input.service} was not found`);
          }
          if (isPublishedService(service)) {
            throw new Error(
              `service ${options.input.service} is externally managed; use its owning workflow to restart it`,
            );
          }
          await restartService(
            projectPath,
            service.service_name ?? service.name,
          );
        } else {
          const managed = managedLifecycleServices(initial.service_details);
          if (managed.length === 0) {
            throw new Error(
              "this project has no locald-managed services to restart; use each published service's owning workflow",
            );
          }
          await restartProject(projectPath);
        }
        const final = await projectStatus(projectPath);
        const urls = final.service_details.flatMap((service) => {
          const origin = serviceOpenUrl(service);
          return origin ? [origin] : [];
        });
        return textResult(
          restartedServicesMessage(final.service_details, urls),
        );
      },
    } satisfies vscode.LanguageModelTool<
      ProjectScopedInput & { service?: string }
    >),
    vscode.lm.registerTool("locald_logs", {
      async invoke(
        options: vscode.LanguageModelToolInvocationOptions<
          ProjectScopedInput & { service?: string; lines?: number }
        >,
        _token: vscode.CancellationToken,
      ): Promise<vscode.LanguageModelToolResult> {
        const projectPath = await resolveToolProjectPath(
          resolveWorkspace,
          options.input?.project_path,
        );
        let selector = options.input?.service;
        if (selector) {
          const info = await projectStatus(projectPath);
          const service = matchProjectService(info.service_details, selector);
          if (!service) {
            throw new Error(`service ${selector} was not found`);
          }
          if (isPublishedService(service)) {
            throw new Error(
              `service ${selector} is externally managed; locald does not own its logs`,
            );
          }
          selector = service.service_name ?? service.name;
        }
        const output = await getProjectLogs(projectPath, {
          lines: options.input?.lines ?? 200,
          service: selector,
        });
        return textResult(output || "No recent logs available.");
      },
    } satisfies vscode.LanguageModelTool<
      ProjectScopedInput & { service?: string; lines?: number }
    >),
    vscode.lm.registerTool("locald_open", {
      async invoke(
        options: vscode.LanguageModelToolInvocationOptions<
          ProjectScopedInput & { service?: string }
        >,
        _token: vscode.CancellationToken,
      ): Promise<vscode.LanguageModelToolResult> {
        const projectPath = await resolveToolProjectPath(
          resolveWorkspace,
          options.input?.project_path,
        );
        const outcome = await controller.ensureExplicit(
          "language-model browser request",
          projectPath,
        );
        if (!outcome) {
          throw new Error("no locald project is selected");
        }
        if (outcome.kind === "superseded") {
          return textResult(
            `Project is currently ${outcome.superseded.state}; not opening browser.`,
          );
        }
        const service = options.input?.service
          ? matchProjectService(outcome.result.services, options.input.service)
          : defaultServiceWithOrigin(outcome.result.services);
        if (!service?.url) {
          return textResult("No service URL available.");
        }
        const info = await projectStatus(outcome.result.project_path).catch(
          () => undefined,
        );
        const detailed = info
          ? matchProjectService(info.service_details, service.name)
          : undefined;
        const targetUrl =
          (detailed ? serviceOpenUrl(detailed) : undefined) ?? service.url;
        await openInBrowser(targetUrl, `${service.url}/**`);
        return textResult(
          openedServiceMessage({
            url: service.url,
            open_url: detailed?.open_url,
            publication: service.publication,
          }),
        );
      },
    } satisfies vscode.LanguageModelTool<
      ProjectScopedInput & { service?: string }
    >),
  );
}

async function resolveToolProjectPath(
  resolveWorkspace: ToolWorkspaceResolver,
  explicitProjectPath?: string,
): Promise<string> {
  const trimmed = explicitProjectPath?.trim();
  if (trimmed) {
    return trimmed;
  }
  const target = await resolveWorkspace();
  if (target.kind === "single") {
    return target.projectPath;
  }
  if (target.kind === "multiple") {
    throw new Error(
      `multiple locald projects match this VS Code window; pass \`project_path\` explicitly (${target.projectPaths.join(", ")})`,
    );
  }
  throw new Error(
    "no locald project (locald.toml, Procfile, or active draft) found in the current workspace",
  );
}

function textResult(text: string): vscode.LanguageModelToolResult {
  return new vscode.LanguageModelToolResult([
    new vscode.LanguageModelTextPart(text),
  ]);
}
