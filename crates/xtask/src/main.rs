#![allow(clippy::disallowed_methods)]
#![allow(clippy::collapsible_if)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use xshell::Shell;

mod agent_bundle;
mod assets;
mod check;
mod ci;
mod coverage;
mod deps;
mod dev;
mod docs;
mod e2e;
mod fast;
mod fix;
mod package_macos;
mod rfcs;
mod sandbox;
mod util;
mod verify;
mod wire_types;

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "Development tasks for locald", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run CI-equivalent checks (fmt, clippy, test)
    Check {
        /// Run in full mode (includes sudo + e2e)
        #[arg(long)]
        full: bool,
        /// Run the Rust check lane (fmt, build/manifest, clippy, IPC ping, tests)
        #[arg(long)]
        rust: bool,
        /// Run the dashboard check lane (lint, check, build)
        #[arg(long)]
        dashboard: bool,
        /// Run the docs check lane (verify docs + docs build)
        #[arg(long)]
        docs: bool,
        /// Run the VS Code extension check lane (npm test + clean generated out/)
        #[arg(long)]
        vscode: bool,
        /// Run the untested-change tripwire before Rust checks
        #[arg(long)]
        tripwire: bool,
        /// Run the fast pre-push tier on PR branches (tripwire, fmt, clippy, unit tests)
        #[arg(long)]
        pre_push: bool,
    },
    /// Asset management tasks
    Assets {
        #[command(subcommand)]
        command: AssetsCommands,
    },
    /// E2E test tasks
    E2e {
        #[command(subcommand)]
        command: E2eCommands,
    },
    /// Dependency management tasks
    Deps {
        #[command(subcommand)]
        command: DepsCommands,
    },
    /// Verification tasks
    Verify {
        #[command(subcommand)]
        command: VerifyCommands,
    },
    /// Fix code style and lint issues
    Fix,
    /// Run fast build (wraps cargo build with sccache/mold)
    Build {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Run fast clippy (wraps cargo clippy with sccache/mold)
    Clippy {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// CI helper tasks
    Ci {
        #[command(subcommand)]
        command: CiCommands,
    },
    /// Sandbox helper tasks
    Sandbox {
        #[command(subcommand)]
        command: SandboxCommands,
    },
    /// Development helper tasks
    Dev {
        #[command(subcommand)]
        command: DevCommands,
    },
    /// Run coverage
    Coverage,
    /// Generate or verify TypeScript wire types from `locald-core` schemas
    WireTypes {
        /// Verify committed TypeScript wire types match `locald-core` without rewriting
        #[arg(long)]
        check: bool,
    },
    /// Assemble and pack locald-agent.app for signed macOS releases
    AgentBundle {
        #[command(subcommand)]
        command: AgentBundleCommands,
    },
    /// Generate and verify the docs/rfcs/ corpus
    Rfcs {
        #[command(subcommand)]
        command: RfcsCommands,
    },
}

#[derive(Subcommand)]
enum RfcsCommands {
    /// Regenerate docs/rfcs/INDEX.md from RFC frontmatter
    Index,
    /// Validate RFC frontmatter, cross-references, layout, and INDEX.md freshness
    Check {
        /// Fail if Stage 0 ideas exceed the 8-10 WIP cap
        #[arg(long)]
        strict_wip: bool,
    },
}

#[derive(Subcommand)]
enum AgentBundleCommands {
    /// Assemble an unsigned locald-agent.app bundle directory
    Assemble {
        #[arg(long)]
        binary: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        build_version: Option<String>,
    },
    /// Pack a signed/stapled locald-agent.app directory into a deterministic tar archive
    Pack {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum CiCommands {
    /// Watch CI status
    Watch {
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long, default_value = "CI")]
        workflow: String,
        #[arg(long, default_value = "10")]
        interval: u64,
    },
    /// Check CI logs
    Logs {
        #[arg(long)]
        watch: bool,
    },
    /// Check for untested changes
    Tripwire {
        #[arg(default_value = "origin/main")]
        base: String,
    },
    /// Stage and package verified macOS release artifacts
    PackageMacos {
        #[command(subcommand)]
        command: PackageMacosCommands,
    },
}

#[derive(Subcommand)]
enum PackageMacosCommands {
    /// Stage and record provenance of the smoke-tested macOS binary
    Stage {
        #[arg(long)]
        binary: PathBuf,
        #[arg(long)]
        stage: PathBuf,
    },
    /// Package a staged macOS binary into a tarball with SHA256SUMS
    Package {
        #[arg(long)]
        stage: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum SandboxCommands {
    /// Run command in sandbox
    Run {
        sandbox: String,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum DevCommands {
    /// Run dev server
    Server,
    /// Build and install locald + agent + helper (macOS). Runs admin setup.
    Install,
}

#[derive(Subcommand)]
enum AssetsCommands {
    /// Build and sync assets
    Build,
}

#[derive(Subcommand)]
enum E2eCommands {
    /// Run dashboard E2E tests
    Dashboard,
}

#[derive(Subcommand)]
enum DepsCommands {
    /// Update dependencies
    Update,
}

#[derive(Subcommand)]
enum VerifyCommands {
    /// Verify install assets
    InstallAssets,
    /// Verify update
    Update,
    /// Verify autostart
    Autostart,
    /// Verify OCI example
    Oci,
    /// Verify documentation
    Docs,
    /// Verify documentation samples (doctests + TOML blocks)
    DocsSamples,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let sh = Shell::new()?;

    match cli.command {
        Commands::Check {
            full,
            rust,
            dashboard,
            docs,
            vscode,
            tripwire,
            pre_push,
        } => check::run(
            &sh,
            check::CheckOptions {
                full,
                rust,
                dashboard,
                docs,
                vscode,
                tripwire,
                pre_push,
            },
        )?,
        Commands::Assets { command } => match command {
            AssetsCommands::Build => assets::build(&sh)?,
        },
        Commands::E2e { command } => match command {
            E2eCommands::Dashboard => e2e::dashboard(&sh)?,
        },
        Commands::Deps { command } => match command {
            DepsCommands::Update => deps::update(&sh)?,
        },
        Commands::Verify { command } => match command {
            VerifyCommands::InstallAssets => verify::install_assets(&sh)?,
            VerifyCommands::Update => verify::update(&sh)?,
            VerifyCommands::Autostart => verify::autostart(&sh)?,
            VerifyCommands::Oci => verify::oci(&sh)?,
            VerifyCommands::Docs => verify::docs(&sh)?,
            VerifyCommands::DocsSamples => verify::docs_samples(&sh)?,
        },
        Commands::Fix => fix::run(&sh)?,
        Commands::Build { args } => fast::build(&sh, args)?,
        Commands::Clippy { args } => fast::clippy(&sh, args)?,
        Commands::Ci { command } => match command {
            CiCommands::Watch {
                run_id,
                branch,
                workflow,
                interval,
            } => ci::watch(&sh, run_id, branch, workflow, interval)?,
            CiCommands::Logs { watch } => ci::logs(&sh, watch)?,
            CiCommands::Tripwire { base } => ci::tripwire(&sh, base)?,
            CiCommands::PackageMacos { command } => match command {
                PackageMacosCommands::Stage { binary, stage } => {
                    package_macos::stage_binary(&binary, &stage)?
                }
                PackageMacosCommands::Package { stage, output } => {
                    package_macos::package_binary(&stage, &output)?
                }
            },
        },
        Commands::Sandbox { command } => match command {
            SandboxCommands::Run { sandbox, args } => sandbox::run(&sh, sandbox, args)?,
        },
        Commands::Dev { command } => match command {
            DevCommands::Server => dev::server(&sh)?,
            DevCommands::Install => dev::install(&sh)?,
        },
        Commands::Coverage => coverage::run(&sh)?,
        Commands::WireTypes { check } => wire_types::run(&sh, check)?,
        Commands::AgentBundle { command } => match command {
            AgentBundleCommands::Assemble {
                binary,
                output,
                version,
                build_version,
            } => agent_bundle::assemble(&binary, &output, &version, build_version.as_deref())?,
            AgentBundleCommands::Pack { bundle, output } => agent_bundle::pack(&bundle, &output)?,
        },
        Commands::Rfcs { command } => match command {
            RfcsCommands::Index => rfcs::generate_index(&sh)?,
            RfcsCommands::Check { strict_wip } => rfcs::check(&sh, strict_wip)?,
        },
    }

    Ok(())
}
