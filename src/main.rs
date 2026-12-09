mod api;
mod cli;
mod compat;
mod config;
mod connection;
mod failure;
mod profiles;
mod protocol;
mod proxy;
mod transport;

use std::{io::Write, time::Duration};

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser};

use crate::{
    cli::{Cli, Command, ServerCommand},
    config::Transport,
    connection::Settings,
};

fn main() {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: cannot start async runtime: {error}");
            std::process::exit(1);
        }
    };
    let result = runtime.block_on(run(cli));
    // Tokio's blocking stdin reader may still be waiting on a terminal after the server exits.
    runtime.shutdown_background();
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            let code = error
                .chain()
                .find_map(|source| source.downcast_ref::<failure::Failure>())
                .map_or(1, |failure| failure.code);
            if code != 0 {
                eprintln!("error: {error:#}");
            }
            code
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    if let Some(Command::Completions { shell }) = &cli.command {
        clap_complete::generate(
            *shell,
            &mut Cli::command(),
            "jenkins",
            &mut std::io::stdout(),
        );
        return Ok(0);
    }
    let path = config::config_path(cli.config.clone())?;
    if let Some(Command::Profile { command }) = &cli.command {
        profiles::execute(command, &path, cli.profile.as_deref())?;
        return Ok(0);
    }
    if cli.command.is_none()
        && cli.url.is_none()
        && std::env::var_os("HUDSON_URL").is_none()
        && cli.profile.is_none()
        && !path.exists()
    {
        Cli::command().print_help()?;
        println!();
        return Ok(0);
    }
    let config = config::load(&path)?;
    let settings = Settings::resolve(&cli, &config)?;
    let uses_api = cli.command.as_ref().is_some_and(Command::uses_api);
    if uses_api && settings.transport == Transport::Ssh {
        anyhow::bail!(
            "folder/Pipeline setup and artifact/status API commands require HTTP authentication, not SSH transport"
        );
    }
    if settings.insecure {
        eprintln!("warning: TLS certificate verification is DISABLED");
    }
    let client = settings.http_client()?;
    let strict_probe = settings.transport == Transport::Ssh
        || matches!(
            cli.command,
            Some(Command::Server {
                command: ServerCommand::Info { .. }
            })
        );
    let (base, info) = if settings.transport == Transport::Websocket && !strict_probe {
        // Like the official WebSocket client, do not require access to UI/login routes.
        (
            settings.url.clone(),
            compat::ServerInfo::unknown(&settings.url),
        )
    } else {
        compat::probe(&settings, &client, strict_probe).await?
    };
    if let Some(Command::Server {
        command: ServerCommand::Info { json },
    }) = &cli.command
    {
        if *json {
            println!("{}", serde_json::to_string_pretty(&info)?);
        } else {
            println!(
                "URL: {}\nJenkins: {}\nCompatibility: {}\nWebSocket expected: {}\nSSH: {}",
                info.url,
                info.version.as_deref().unwrap_or("unknown"),
                info.compatibility,
                info.websocket_expected,
                info.ssh_endpoint.as_deref().unwrap_or("not advertised")
            );
        }
        return Ok(0);
    }
    let args = match &cli.command {
        Some(command) if !uses_api => command.remote_args()?,
        Some(_) => Vec::new(),
        None => vec!["help".into()],
    };
    let execute = async {
        if uses_api {
            api::Api::new(&client, &base)
                .execute(cli.command.as_ref().context("missing API command")?)
                .await
        } else if settings.transport == Transport::Ssh {
            transport::ssh(&settings, &info, &args).await
        } else {
            let mut session = transport::Session::connect(&settings, &client, &base, &info).await?;
            transport::execute(&mut session, &args, &cli.locale, &cli.encoding).await
        }
    };
    let timeout = async {
        if let Some(seconds) = cli.timeout {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        result = execute => result,
        result = tokio::signal::ctrl_c() => {
            result.context("cannot install interrupt handler")?;
            eprintln!("interrupted; connection closed (server command may already have taken effect)");
            Ok(130)
        }
        _ = timeout => {
            eprintln!("command timed out; connection closed (server command may already have taken effect)");
            Ok(124)
        }
    }
}
