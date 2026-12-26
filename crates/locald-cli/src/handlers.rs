mod admin;
mod config;
mod output;
pub mod project;
mod server;
#[cfg(test)]
mod tests;
mod tray;

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use admin::run_admin_setup;

#[cfg(feature = "experimental-cnb")]
use crate::build;
use crate::cli::{Cli, Commands, SurfaceCommands};
#[cfg(feature = "experimental-plugins")]
use crate::cli::{DistributionCommands, PluginCommands};
#[cfg(feature = "experimental-containers")]
use crate::container;
use crate::error::{CliError, CliResult};
#[cfg(feature = "experimental-plugins")]
use crate::{distribution, plugin};
use crate::{doctor, monitor, run, trust, try_cmd, utils};

pub fn run_internal_postgres_setup(
    version: &str,
    port: u16,
    data_dir: &std::path::Path,
    installation_dir: &std::path::Path,
) -> CliResult<()> {
    let request = locald_utils::postgres::PostgresSetup::new(
        version.to_owned(),
        port,
        data_dir.to_path_buf(),
        installation_dir.to_path_buf(),
    )
    .map_err(|error| CliError::expected(format!("Invalid Postgres setup request: {error:#}")))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(locald_utils::postgres::setup_postgres(request))
        .map_err(|error| CliError::expected(format!("Postgres setup failed: {error:#}")))
}

pub fn run_internal_project_verification(
    path: &std::path::Path,
    git_instance: Option<locald_core::ProjectInstanceId>,
) -> CliResult<()> {
    let outcome = locald_core::identity::classify_project_locator(path, git_instance)
        .map_err(|error| CliError::expected(format!("checkout verification failed: {error}")))?;
    let label = match outcome {
        locald_core::LocatorVerification::Verified => "verified",
        locald_core::LocatorVerification::Mismatch => "mismatch",
        locald_core::LocatorVerification::Missing => "missing",
    };
    println!("{label}");
    Ok(())
}

pub fn run(cli: Cli) -> CliResult<()> {
    match &cli.command {
        Commands::VerifyProject { path, git_instance } => {
            run_internal_project_verification(path, *git_instance)?;
        }
        Commands::PostgresSetup {
            version,
            port,
            data_dir,
            installation_dir,
        } => run_internal_postgres_setup(version, *port, data_dir, installation_dir)?,
        #[cfg(feature = "experimental-plugins")]
        Commands::Init {
            from_distribution,
            name,
            target,
            no_scaffold,
            offline,
            yes,
            verbose,
        } => {
            server::handle_init(
                from_distribution.as_deref(),
                name.as_deref(),
                target.as_deref(),
                *no_scaffold,
                *offline,
                *yes,
                *verbose,
            )?;
        }
        #[cfg(not(feature = "experimental-plugins"))]
        Commands::Init { name, yes } => {
            server::handle_init(name.as_deref(), *yes)?;
        }
        #[cfg(feature = "experimental-cnb")]
        Commands::Build {
            path,
            builder,
            buildpack,
            verbose,
        } => {
            build::run(path, builder, buildpack, *verbose)?;
        }
        Commands::Try { command, name } => {
            utils::ensure_daemon_running()?;
            try_cmd::run_managed(command, name)?;
        }
        Commands::Save { yes } => {
            try_cmd::save(*yes)?;
        }
        Commands::Discard { yes } => {
            try_cmd::discard(*yes)?;
        }
        Commands::Exec { service, command } => {
            utils::ensure_daemon_running()?;
            run::run_task(service, command)?;
        }
        Commands::Add {
            command,
            name,
            port,
        } => {
            project::handle_add(command, name.as_ref(), *port)?;
        }
        Commands::Service { command } => {
            project::handle_service(command)?;
        }
        Commands::Monitor => {
            utils::ensure_daemon_running()?;
            monitor::run()?;
        }
        Commands::Ping => {
            server::handle_ping()?;
        }
        Commands::Trust => {
            trust::run()?;
        }
        Commands::Server { command } => {
            server::handle_server(command)?;
        }
        Commands::Selfupgrade { check, version } => {
            server::handle_selfupgrade(*check, version.as_deref())?;
        }
        Commands::Up {
            path,
            verbose,
            follow,
            json,
        } => {
            project::handle_up(path.as_deref(), *verbose, *follow, *json)?;
        }
        Commands::Stop { name, json } => {
            project::handle_stop(name.as_deref(), *json)?;
        }
        Commands::Pin { path } => {
            project::handle_set_always_on(path.as_deref(), true)?;
        }
        Commands::Unpin { path } => {
            project::handle_set_always_on(path.as_deref(), false)?;
        }
        Commands::Restart { name, json } => {
            project::handle_restart(name.as_deref(), *json)?;
        }
        Commands::Status {
            path,
            all,
            no_start,
            json,
        } => {
            project::handle_status(path.as_deref(), *all, *no_start, *json)?;
        }
        Commands::Logs {
            service,
            follow,
            lines,
            no_start,
            json,
        } => {
            project::handle_logs(service.as_deref(), *follow, *lines, *no_start, *json)?;
        }
        Commands::Admin { command } => {
            admin::handle_admin(command)?;
        }
        Commands::Tray { command } => {
            tray::handle_tray(command)?;
        }
        Commands::Ai { command } => match command {
            crate::cli::AiCommands::Install {
                hosts,
                mcp,
                dry_run,
            } => {
                crate::ai::handle_install(hosts, *mcp, *dry_run)?;
            }
            crate::cli::AiCommands::Setup { path, dry_run } => {
                crate::ai::handle_setup(path.as_deref(), *dry_run)?;
            }
            crate::cli::AiCommands::Status { json } => {
                crate::ai::handle_status(*json)?;
            }
            crate::cli::AiCommands::Remove { hosts, dry_run } => {
                crate::ai::handle_remove(hosts, *dry_run)?;
            }
        },
        Commands::Mcp => {
            crate::mcp::run_stdio()?;
        }
        Commands::Debug { command } => {
            server::handle_debug(command)?;
        }
        Commands::Config { command } => {
            config::handle_config(command)?;
        }
        Commands::Capabilities { json } => {
            config::handle_capabilities(*json)?;
        }
        Commands::Doctor { json, verbose } => {
            let code = doctor::run(*json, *verbose)?;
            std::process::exit(code);
        }
        Commands::Dashboard => {
            server::handle_dashboard()?;
        }
        Commands::Project { command } => {
            project::handle_project(command)?;
        }
        Commands::Registry { command } => {
            project::handle_registry(command)?;
        }
        #[cfg(feature = "experimental-containers")]
        Commands::Container { command } => match command {
            crate::cli::ContainerCommands::Run {
                image,
                command,
                interactive,
                detached,
            } => {
                utils::ensure_daemon_running()?;
                container::run(image.clone(), command.clone(), *interactive, *detached)?;
            }
        },
        #[cfg(feature = "experimental-plugins")]
        Commands::Plugin { command } => match command {
            PluginCommands::Install {
                source,
                name,
                project,
                user,
                force,
            } => {
                plugin::install(source, name.clone(), *project, *user, *force)?;
            }
            PluginCommands::Inspect {
                plugin: plugin_arg,
                kind,
                name,
                depends_on,
                config,
                grant,
            } => {
                plugin::inspect(
                    plugin_arg,
                    kind,
                    name.as_deref(),
                    depends_on.as_deref(),
                    config,
                    grant,
                )?;
            }
            PluginCommands::Validate {
                plugin: plugin_arg,
                kind,
                name,
                depends_on,
                config,
                grant,
            } => {
                plugin::validate(
                    plugin_arg,
                    kind,
                    name.as_deref(),
                    depends_on.as_deref(),
                    config,
                    grant,
                )?;
            }
            PluginCommands::Create {
                source,
                output,
                manifest,
                dry_run,
                force,
                verbose,
            } => {
                plugin::create(
                    source,
                    output.as_deref(),
                    manifest.as_deref(),
                    *dry_run,
                    *force,
                    *verbose,
                )?;
            }
        },
        #[cfg(feature = "experimental-plugins")]
        Commands::Distribution { command } => match command {
            DistributionCommands::Create {
                source,
                output,
                manifest,
                include_remote,
                dry_run,
                force,
                verbose,
            } => {
                distribution::create(
                    source,
                    output.as_deref(),
                    manifest.as_deref(),
                    *include_remote,
                    *dry_run,
                    *force,
                    *verbose,
                )?;
            }
        },
        Commands::Serve { path, port, bind } => {
            server::handle_serve(path, *port, bind)?;
        }
        Commands::Surface { command } => match command {
            SurfaceCommands::CliManifest => {
                use clap::CommandFactory;

                let manifest = crate::surface_manifest::from_clap_command(Cli::command());
                let json = serde_json::to_string_pretty(&manifest)?;
                println!("{json}");
            }
        },
    }

    Ok(())
}
