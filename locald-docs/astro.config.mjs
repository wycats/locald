// @ts-check
import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import { resolveDocsChannel, resolveDocsSite } from "./scripts/build-config.mjs";
import { rehypeInlineCodeNowrap } from "./scripts/rehype-inline-code-nowrap.mjs";

const docsChannel = resolveDocsChannel();
const docsSite = resolveDocsSite();
const isNightlyDocs = docsChannel === "nightly";

const experimentalArchitectureItems = isNightlyDocs
  ? [
      {
        label: "Container Runtime (Nightly)",
        link: "/internals/architecture/container-runtime/",
      },
    ]
  : [];

const experimentalSidebar = isNightlyDocs
  ? [
      {
        label: "Experimental",
        collapsed: true,
        badge: { text: "Nightly", variant: "caution" },
        items: [
          { label: "Overview", link: "/experimental/" },
          {
            label: "Execution Modes",
            link: "/experimental/execution-modes/",
          },
          { label: "Builds", link: "/experimental/builds/" },
          {
            label: "Ephemeral Containers",
            link: "/experimental/ephemeral-containers/",
          },
          { label: "WASM Plugins", link: "/experimental/plugins/" },
        ],
      },
    ]
  : [];

// https://astro.build/config
export default defineConfig({
  site: docsSite,
  markdown: {
    rehypePlugins: [rehypeInlineCodeNowrap],
  },
  integrations: [
    starlight({
      title: isNightlyDocs ? "locald (nightly)" : "locald",
      customCss: ["./src/styles/custom.css"],
      social: [
        {
          label: "GitHub",
          icon: "github",
          href: "https://github.com/wycats/locald",
        },
      ],
      sidebar: [
        {
          label: "Start Here",
          items: [
            { label: "Overview", link: "/" },
            { label: "Your First Project", link: "/getting-started/" },
          ],
        },
        {
          label: "Everyday Guides",
          items: [
            {
              label: "Configuration Basics",
              link: "/guides/configuration-basics/",
            },
            { label: "Managed Services", link: "/guides/managed-services/" },
            { label: "Backend Services", link: "/guides/backend-services/" },
            {
              label: "Frontend Development",
              link: "/guides/frontend-development/",
            },
            { label: "DNS & Domains", link: "/guides/dns-and-domains/" },
            {
              label: "Monorepos, Worktrees & Agents",
              link: "/guides/monorepos-and-worktrees/",
            },
            { label: "Ad-hoc Tasks", link: "/guides/adhoc-tasks/" },
            { label: "Coding Agents", link: "/guides/coding-agents/" },
          ],
        },
        {
          label: "Reference",
          items: [
            { label: "locald.toml", link: "/reference/locald-toml/" },
            { label: "CLI", link: "/reference/cli/" },
            { label: "Service Types", link: "/reference/service-types/" },
            { label: "Health Checks", link: "/reference/health-checks/" },
            { label: "Doctor & Diagnostics", link: "/reference/doctor/" },
            { label: "Execution Modes", link: "/reference/execution-modes/" },
            { label: "Integrations", link: "/reference/integrations/" },
          ],
        },
        ...experimentalSidebar,
        {
          label: "Concepts",
          collapsed: true,
          items: [
            { label: "Philosophy", link: "/concepts/philosophy/" },
            { label: "Vision", link: "/concepts/vision/" },
            { label: "Dashboard Workspace", link: "/concepts/workspace/" },
            { label: "Workflow Axioms", link: "/concepts/workflow-axioms/" },
          ],
        },
        {
          label: "Contributor",
          collapsed: true,
          items: [
            {
              label: "Architecture",
              collapsed: true,
              items: [
                { label: "Overview", link: "/internals/architecture/" },
                { label: "Core", link: "/internals/architecture/core/" },
                {
                  label: "State & Lifecycle",
                  link: "/internals/architecture/state-and-lifecycle/",
                },
                {
                  label: "Configuration",
                  link: "/internals/architecture/configuration/",
                },
                {
                  label: "Networking",
                  link: "/internals/architecture/networking/",
                },
                {
                  label: "Health Checks",
                  link: "/internals/architecture/health/",
                },
                {
                  label: "Security",
                  link: "/internals/architecture/security/",
                },
                {
                  label: "Privilege & Platform Helpers",
                  link: "/internals/architecture/privilege-and-platform-helpers/",
                },
                {
                  label: "Publishers",
                  link: "/internals/architecture/publishers/",
                },
                {
                  label: "Dashboard",
                  link: "/internals/architecture/dashboard/",
                },
                { label: "CLI & Agents", link: "/internals/architecture/cli/" },
                {
                  label: "Editor & Availability",
                  link: "/internals/architecture/editor-and-availability/",
                },
                {
                  label: "Resource Management",
                  link: "/internals/architecture/resource-management/",
                },
                { label: "Testing Strategy", link: "/internals/architecture/testing/" },
                ...experimentalArchitectureItems,
              ],
            },
            { label: "Development Setup", link: "/internals/development/" },
            { label: "Design Axioms", link: "/internals/axioms/" },
            { label: "RFCs", link: "/internals/rfcs/" },
          ],
        },
      ],
    }),
  ],
});
