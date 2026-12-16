// @ts-check
import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

const docsChannel =
  process.env.LOCALD_DOCS_CHANNEL === "nightly" ? "nightly" : "stable";
const isNightlyDocs = docsChannel === "nightly";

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
        ],
      },
    ]
  : [];

// https://astro.build/config
export default defineConfig({
  site: "https://docs.locald.localhost",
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
              label: "Architecture Overview",
              link: "/internals/architecture/",
            },
            { label: "Development Setup", link: "/internals/development/" },
            { label: "Security", link: "/internals/security/" },
            { label: "Design Axioms", link: "/internals/axioms/" },
            { label: "RFCs", link: "/internals/rfcs/" },
          ],
        },
      ],
    }),
  ],
});
