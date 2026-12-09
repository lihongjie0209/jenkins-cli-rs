use std::{ffi::OsString, path::PathBuf};

use clap::{Args, Parser, Subcommand};

use crate::config::{Profile, Transport};

#[derive(Parser)]
#[command(
    name = "jenkins",
    version,
    about = "Java-free Jenkins CLI with profiles",
    disable_help_subcommand = true,
    after_help = "Connection flags go BEFORE the command. Native Jenkins/plugin commands are accepted directly.\nExamples:\n  jenkins --profile dev job list\n  jenkins --profile prod build run my-job --wait --console\n  jenkins --profile dev run -- build my-job -s -v\n  jenkins --profile dev help build"
)]
pub struct Cli {
    #[arg(long, global = true, env = "JENKINS_CLI_CONFIG", value_name = "PATH")]
    pub config: Option<PathBuf>,
    #[arg(long, short = 'P', global = true, env = "JENKINS_PROFILE")]
    pub profile: Option<String>,
    #[arg(long, short = 's', env = "JENKINS_URL")]
    pub url: Option<String>,
    #[arg(long, value_enum)]
    pub transport: Option<Transport>,
    /// USER:TOKEN or @PATH (prefer a file to avoid process-list exposure)
    #[arg(long, conflicts_with_all = ["bearer", "user", "token"])]
    pub auth: Option<String>,
    /// Bearer token or @PATH
    #[arg(long, conflicts_with_all = ["auth", "user", "token"])]
    pub bearer: Option<String>,
    #[arg(long)]
    pub user: Option<String>,
    #[arg(long, hide_env_values = true)]
    pub token: Option<String>,
    #[arg(long)]
    pub ca_cert: Option<PathBuf>,
    /// PEM client certificate chain for mutual TLS
    #[arg(long, requires = "client_key")]
    pub client_cert: Option<PathBuf>,
    /// Unencrypted PKCS#8 PEM key for mutual TLS
    #[arg(long, requires = "client_cert")]
    pub client_key: Option<PathBuf>,
    /// HTTP(S) proxy URL (overrides profile and proxy environment variables)
    #[arg(long, conflicts_with = "no_proxy")]
    pub proxy: Option<String>,
    /// Bypass every HTTP(S) proxy for this invocation
    #[arg(long)]
    pub no_proxy: bool,
    /// Disable TLS certificate verification (unsafe; never persisted)
    #[arg(long)]
    pub insecure: bool,
    /// Connection/handshake timeout in seconds, not command runtime
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u64).range(1..))]
    pub connect_timeout: u64,
    /// Optional total command timeout in seconds
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,
    #[arg(long, default_value = "en_US")]
    pub locale: String,
    /// Charset for server-side text streams; binary stdin/stdout are never transcoded
    #[arg(long, default_value = "UTF-8")]
    pub encoding: String,
    #[arg(long)]
    pub ssh_user: Option<String>,
    #[arg(long, short = 'i')]
    pub identity: Vec<PathBuf>,
    /// Isolate or pin SSH host-key trust to this file
    #[arg(long)]
    pub known_hosts: Option<PathBuf>,
    /// Optional OpenSSH configuration file
    #[arg(long)]
    pub ssh_config: Option<PathBuf>,
    /// Require an existing trusted SSH host key (default accepts new keys, never changed keys)
    #[arg(long)]
    pub strict_host_key: bool,
    /// Disable automatic SSH key/agent authentication (allows interactive password authentication)
    #[arg(long, conflicts_with = "identity")]
    pub no_key_auth: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Manage local connection profiles (never connects to Jenkins)
    Profile {
        #[command(subcommand)]
        command: Box<ProfileCommand>,
    },
    /// Execute any native Jenkins/plugin command without interpreting its arguments
    Run {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Discover server version or available commands
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
    /// Job operations with Rust-style parameters
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
    /// Build operations with Rust-style parameters
    Build {
        #[command(subcommand)]
        command: BuildCommand,
    },
    /// Node operations with Rust-style parameters
    Node {
        #[command(subcommand)]
        command: NodeCommand,
    },
    /// Plugin operations with Rust-style parameters
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// View XML and membership operations
    View {
        #[command(subcommand)]
        command: ViewCommand,
    },
    /// Jenkins folder lifecycle (requires the Folders plugin)
    Folder {
        #[command(subcommand)]
        command: FolderCommand,
    },
    /// Create or maintain Pipeline jobs from a local Jenkinsfile
    Pipeline {
        #[command(subcommand)]
        command: PipelineCommand,
    },
    /// List or safely download archived build artifacts
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// Generate shell completion for local, typed commands
    Completions { shell: clap_complete::Shell },
    /// Any command provided by Jenkins core or an installed plugin
    #[command(external_subcommand)]
    Native(Vec<OsString>),
}

#[derive(Subcommand)]
pub enum ProfileCommand {
    /// Create a profile; credentials are references, never copied into config
    Add(ProfileAdd),
    /// Replace an existing profile definition
    Set(ProfileAdd),
    /// List profiles, marking current (*) and default (+)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show profile settings, not resolved credential values
    Show { name: Option<String> },
    /// Activate a profile for subsequent invocations; '-' switches to the previous profile
    Use { name: String },
    /// Print the effective profile (respects --profile and JENKINS_PROFILE)
    Current,
    /// Clear the active override so the default is used
    UnsetCurrent,
    /// Set the fallback profile
    SetDefault { name: String },
    /// Clear the fallback profile
    UnsetDefault,
    /// Rename a profile and its current/default references
    Rename { name: String, new_name: String },
    /// Remove a profile; active/default profiles require --force
    #[command(alias = "delete")]
    Remove {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Print the config file path
    Path,
}

#[derive(Args)]
pub struct ProfileAdd {
    pub name: String,
    #[arg(long)]
    pub url: String,
    #[arg(long)]
    pub user: Option<String>,
    #[arg(long, conflicts_with_all = ["token_file", "auth_file", "bearer_env", "bearer_file"])]
    pub token_env: Option<String>,
    #[arg(long, conflicts_with_all = ["token_env", "auth_file", "bearer_env", "bearer_file"])]
    pub token_file: Option<PathBuf>,
    #[arg(long, conflicts_with_all = ["token_env", "token_file", "bearer_env", "bearer_file"])]
    pub auth_file: Option<PathBuf>,
    #[arg(long, conflicts_with_all = ["token_env", "token_file", "auth_file", "bearer_file"])]
    pub bearer_env: Option<String>,
    #[arg(long, conflicts_with_all = ["token_env", "token_file", "auth_file", "bearer_env"])]
    pub bearer_file: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "auto")]
    pub transport: Transport,
    #[arg(long)]
    pub ca_cert: Option<PathBuf>,
    #[arg(long, requires = "client_key")]
    pub client_cert: Option<PathBuf>,
    #[arg(long, requires = "client_cert")]
    pub client_key: Option<PathBuf>,
    #[arg(long, conflicts_with = "no_proxy")]
    pub proxy: Option<String>,
    #[arg(long)]
    pub no_proxy: bool,
    #[arg(long)]
    pub ssh_user: Option<String>,
    #[arg(long, short = 'i')]
    pub identity: Vec<PathBuf>,
    #[arg(long)]
    pub known_hosts: Option<PathBuf>,
    #[arg(long)]
    pub ssh_config: Option<PathBuf>,
    #[arg(long)]
    pub activate: bool,
    #[arg(long)]
    pub default: bool,
}

impl ProfileAdd {
    pub fn profile(&self) -> anyhow::Result<Profile> {
        // Persist absolute file references so profile behavior is independent of the caller's CWD.
        let absolute = |p: &PathBuf| std::path::absolute(p).map_err(anyhow::Error::from);
        let profile = Profile {
            url: crate::config::normalize_url(&self.url)?.to_string(),
            user: self.user.clone(),
            token_env: self.token_env.clone(),
            token_file: self.token_file.as_ref().map(absolute).transpose()?,
            auth_file: self.auth_file.as_ref().map(absolute).transpose()?,
            bearer_env: self.bearer_env.clone(),
            bearer_file: self.bearer_file.as_ref().map(absolute).transpose()?,
            transport: self.transport,
            ca_cert: self.ca_cert.as_ref().map(absolute).transpose()?,
            client_cert: self.client_cert.as_ref().map(absolute).transpose()?,
            client_key: self.client_key.as_ref().map(absolute).transpose()?,
            proxy: self.proxy.clone(),
            no_proxy: self.no_proxy,
            ssh_user: self.ssh_user.clone(),
            identity: self
                .identity
                .iter()
                .map(absolute)
                .collect::<anyhow::Result<_>>()?,
            known_hosts: self.known_hosts.as_ref().map(absolute).transpose()?,
            ssh_config: self.ssh_config.as_ref().map(absolute).transpose()?,
        };
        profile.validate()?;
        Ok(profile)
    }
}

#[derive(Subcommand)]
pub enum ServerCommand {
    /// Detect Jenkins version and explain compatibility policy
    Info {
        #[arg(long)]
        json: bool,
    },
    /// Ask the server for the authoritative command list (including plugins)
    Commands,
}

#[derive(Subcommand)]
pub enum JobCommand {
    List {
        folder: Option<String>,
    },
    Get {
        name: String,
    },
    /// Read job XML from stdin
    Create {
        name: String,
    },
    /// Read job XML from stdin
    Update {
        name: String,
    },
    Copy {
        source: String,
        destination: String,
    },
    Delete {
        #[arg(required = true)]
        names: Vec<String>,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Reload {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum BuildCommand {
    Run {
        job: String,
        /// Wait for completion; Ctrl-C cancels the build (Jenkins -s)
        #[arg(long, conflicts_with = "follow")]
        wait: bool,
        /// Wait for completion but do not cancel the build on Ctrl-C (Jenkins -f)
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        wait_started: bool,
        #[arg(long)]
        check_scm: bool,
        #[arg(long)]
        console: bool,
        #[arg(long = "param", short = 'p', value_parser = parse_parameter)]
        parameters: Vec<String>,
    },
    Log {
        job: String,
        #[arg(default_value = "lastBuild")]
        build: String,
        #[arg(long, short)]
        follow: bool,
        #[arg(long, short = 'n', value_parser = clap::value_parser!(u32).range(..=i32::MAX as i64))]
        tail: Option<u32>,
    },
    /// Build range, e.g. 1-10 or 1,3,5
    Delete { job: String, range: String },
    /// Stop all running builds of these jobs (requires server stop-builds command)
    Stop {
        #[arg(required = true)]
        jobs: Vec<String>,
    },
    /// Query a concrete build number or permalink through the Jenkins API
    Status {
        job: String,
        #[arg(default_value = "lastBuild")]
        build: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum FolderCommand {
    Create {
        name: String,
        #[arg(long)]
        parents: bool,
    },
    List {
        name: Option<String>,
    },
    Get {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum PipelineCommand {
    Create {
        name: String,
        /// Jenkinsfile path; '-' reads UTF-8 text from stdin
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "")]
        description: String,
        /// Disable Pipeline sandbox (requires server-side script approval/admin privileges)
        #[arg(long)]
        no_sandbox: bool,
    },
    /// Change only the inline Pipeline definition, preserving other job configuration
    Update {
        name: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        no_sandbox: bool,
    },
    Get {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ArtifactCommand {
    List {
        job: String,
        #[arg(default_value = "lastSuccessfulBuild")]
        build: String,
        #[arg(long)]
        json: bool,
    },
    Download {
        job: String,
        #[arg(default_value = "lastSuccessfulBuild")]
        build: String,
        /// Exact artifact relative path (repeatable); defaults to all artifacts
        #[arg(long, conflicts_with = "include")]
        path: Vec<String>,
        /// Relative-path glob (repeatable), e.g. '**/*.zip'
        #[arg(long, conflicts_with = "path")]
        include: Vec<String>,
        #[arg(long, short = 'o', default_value = "artifacts")]
        output: PathBuf,
        #[arg(long)]
        overwrite: bool,
        /// Print resolved build, file sizes and SHA256 hashes as JSON
        #[arg(long)]
        json: bool,
    },
}

fn parse_parameter(value: &str) -> Result<String, String> {
    match value.split_once('=') {
        Some((key, _)) if !key.is_empty() => Ok(value.into()),
        _ => Err("expected KEY=VALUE (empty values are allowed)".into()),
    }
}

#[derive(Subcommand)]
pub enum NodeCommand {
    Get {
        name: String,
    },
    Create {
        name: Option<String>,
    },
    Update {
        name: String,
    },
    Delete {
        #[arg(required = true)]
        names: Vec<String>,
    },
    Connect {
        #[arg(required = true)]
        names: Vec<String>,
        /// Cancel any pending connection attempt before reconnecting
        #[arg(long, short)]
        force: bool,
    },
    Disconnect {
        #[arg(required = true)]
        names: Vec<String>,
        #[arg(long, short)]
        message: Option<String>,
    },
    Online {
        #[arg(required = true)]
        names: Vec<String>,
    },
    Offline {
        #[arg(required = true)]
        names: Vec<String>,
        #[arg(long, short)]
        message: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ViewCommand {
    Get {
        name: String,
    },
    /// Read view XML from stdin
    Create {
        name: Option<String>,
    },
    /// Read view XML from stdin
    Update {
        name: String,
    },
    Delete {
        #[arg(required = true)]
        names: Vec<String>,
    },
    AddJobs {
        view: String,
        #[arg(required = true)]
        jobs: Vec<String>,
    },
    RemoveJobs {
        view: String,
        #[arg(required = true)]
        jobs: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum PluginCommand {
    List {
        name: Option<String>,
    },
    /// Sources: plugin ID, URL, or '=' to read a plugin archive from stdin
    Install {
        #[arg(required = true)]
        sources: Vec<String>,
        #[arg(long)]
        restart: bool,
        #[arg(long)]
        deploy: bool,
    },
}

impl Command {
    pub fn remote_args(&self) -> anyhow::Result<Vec<String>> {
        let args: Vec<String> = match self {
            Self::Run { args } => args.clone(),
            Self::Native(args) => args
                .iter()
                .map(|s| {
                    s.clone()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("Jenkins arguments must be valid Unicode"))
                })
                .collect::<anyhow::Result<_>>()?,
            Self::Server {
                command: ServerCommand::Commands,
            } => vec!["help".into()],
            Self::Job { command } => match command {
                JobCommand::List { folder } => command_optional("list-jobs", folder),
                JobCommand::Get { name } => vec!["get-job".into(), name.clone()],
                JobCommand::Create { name } => vec!["create-job".into(), name.clone()],
                JobCommand::Update { name } => vec!["update-job".into(), name.clone()],
                JobCommand::Copy {
                    source,
                    destination,
                } => vec!["copy-job".into(), source.clone(), destination.clone()],
                JobCommand::Delete { names } => command_many("delete-job", names),
                JobCommand::Enable { name } => vec!["enable-job".into(), name.clone()],
                JobCommand::Disable { name } => vec!["disable-job".into(), name.clone()],
                JobCommand::Reload { names } => command_many("reload-job", names),
            },
            Self::Build { command } => match command {
                BuildCommand::Run {
                    job,
                    wait,
                    follow,
                    wait_started,
                    check_scm,
                    console,
                    parameters,
                } => {
                    let mut args = vec!["build".into(), job.clone()];
                    for (enabled, flag) in [
                        (*wait, "-s"),
                        (*follow, "-f"),
                        (*wait_started, "-w"),
                        (*check_scm, "-c"),
                        (*console, "-v"),
                    ] {
                        if enabled {
                            args.push(flag.into());
                        }
                    }
                    for parameter in parameters {
                        args.extend(["-p".into(), parameter.clone()]);
                    }
                    args
                }
                BuildCommand::Log {
                    job,
                    build,
                    follow,
                    tail,
                } => {
                    let mut args = vec!["console".into(), job.clone(), build.clone()];
                    if *follow {
                        args.push("-f".into());
                    }
                    if let Some(n) = tail {
                        args.extend(["-n".into(), n.to_string()]);
                    }
                    args
                }
                BuildCommand::Delete { job, range } => {
                    vec!["delete-builds".into(), job.clone(), range.clone()]
                }
                BuildCommand::Stop { jobs } => command_many("stop-builds", jobs),
                BuildCommand::Status { .. } => anyhow::bail!("not a native remote command"),
            },
            Self::Node { command } => match command {
                NodeCommand::Get { name } => vec!["get-node".into(), name.clone()],
                NodeCommand::Create { name } => command_optional("create-node", name),
                NodeCommand::Update { name } => vec!["update-node".into(), name.clone()],
                NodeCommand::Delete { names } => command_many("delete-node", names),
                NodeCommand::Connect { names, force } => {
                    let mut args = command_many("connect-node", names);
                    if *force {
                        args.push("-f".into());
                    }
                    args
                }
                NodeCommand::Online { names } => command_many("online-node", names),
                NodeCommand::Disconnect { names, message } => {
                    with_message("disconnect-node", names, message)
                }
                NodeCommand::Offline { names, message } => {
                    with_message("offline-node", names, message)
                }
            },
            Self::Plugin { command } => match command {
                PluginCommand::List { name } => command_optional("list-plugins", name),
                PluginCommand::Install {
                    sources,
                    restart,
                    deploy,
                } => {
                    let mut args = command_many("install-plugin", sources);
                    if *restart {
                        args.push("-restart".into());
                    }
                    if *deploy {
                        args.push("-deploy".into());
                    }
                    args
                }
            },
            Self::View { command } => match command {
                ViewCommand::Get { name } => vec!["get-view".into(), name.clone()],
                ViewCommand::Create { name } => command_optional("create-view", name),
                ViewCommand::Update { name } => vec!["update-view".into(), name.clone()],
                ViewCommand::Delete { names } => command_many("delete-view", names),
                ViewCommand::AddJobs { view, jobs } => {
                    let mut args = vec!["add-job-to-view".into(), view.clone()];
                    args.extend(jobs.iter().cloned());
                    args
                }
                ViewCommand::RemoveJobs { view, jobs } => {
                    let mut args = vec!["remove-job-from-view".into(), view.clone()];
                    args.extend(jobs.iter().cloned());
                    args
                }
            },
            Self::Folder { command } => match command {
                FolderCommand::List { name } => command_optional("list-jobs", name),
                FolderCommand::Get { name } => vec!["get-job".into(), name.clone()],
                FolderCommand::Delete { name } => vec!["delete-job".into(), name.clone()],
                FolderCommand::Create { .. } => anyhow::bail!("not a native remote command"),
            },
            Self::Pipeline { command } => match command {
                PipelineCommand::Get { name } => vec!["get-job".into(), name.clone()],
                PipelineCommand::Delete { name } => vec!["delete-job".into(), name.clone()],
                _ => anyhow::bail!("not a native remote command"),
            },
            _ => anyhow::bail!("not a remote command"),
        };
        Ok(args)
    }

    pub fn uses_api(&self) -> bool {
        matches!(
            self,
            Self::Artifact { .. }
                | Self::Folder {
                    command: FolderCommand::Create { .. }
                }
                | Self::Pipeline {
                    command: PipelineCommand::Create { .. } | PipelineCommand::Update { .. }
                }
                | Self::Build {
                    command: BuildCommand::Status { .. }
                }
        )
    }
}

fn command_many(command: &str, args: &[String]) -> Vec<String> {
    std::iter::once(command.to_owned())
        .chain(args.iter().cloned())
        .collect()
}

fn command_optional(command: &str, arg: &Option<String>) -> Vec<String> {
    std::iter::once(command.to_owned())
        .chain(arg.iter().cloned())
        .collect()
}

fn with_message(command: &str, args: &[String], message: &Option<String>) -> Vec<String> {
    let mut args = command_many(command, args);
    if let Some(message) = message {
        args.extend(["-m".into(), message.clone()]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_tree_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn native_arguments_are_not_parsed_as_local_flags() {
        let cli = Cli::try_parse_from(["jenkins", "-P", "dev", "console", "job", "-f", "-n", "10"])
            .unwrap();
        assert_eq!(
            cli.command.unwrap().remote_args().unwrap(),
            ["console", "job", "-f", "-n", "10"]
        );
    }

    #[test]
    fn run_escapes_local_command_name_collisions() {
        let cli =
            Cli::try_parse_from(["jenkins", "run", "--", "build", "job", "-s", "-p", "x=a=b"])
                .unwrap();
        assert_eq!(
            cli.command.unwrap().remote_args().unwrap(),
            ["build", "job", "-s", "-p", "x=a=b"]
        );
    }

    #[test]
    fn typed_build_translates_flags_without_losing_parameter_values() {
        let cli = Cli::try_parse_from([
            "jenkins",
            "build",
            "run",
            "job",
            "--wait",
            "--console",
            "-p",
            "x=a=b",
        ])
        .unwrap();
        assert_eq!(
            cli.command.unwrap().remote_args().unwrap(),
            ["build", "job", "-s", "-v", "-p", "x=a=b"]
        );
    }

    #[test]
    fn rejects_malformed_build_parameters() {
        assert!(
            Cli::try_parse_from(["jenkins", "build", "run", "job", "-p", "missing-equals"])
                .is_err()
        );
    }

    #[test]
    fn node_reconnect_force_matches_official_flag() {
        let cli = Cli::try_parse_from(["jenkins", "node", "connect", "agent", "--force"]).unwrap();
        assert_eq!(
            cli.command.unwrap().remote_args().unwrap(),
            ["connect-node", "agent", "-f"]
        );
    }

    #[test]
    fn view_membership_matches_official_argument_order() {
        let cli =
            Cli::try_parse_from(["jenkins", "view", "add-jobs", "team", "one", "two"]).unwrap();
        assert_eq!(
            cli.command.unwrap().remote_args().unwrap(),
            ["add-job-to-view", "team", "one", "two"]
        );
    }

    #[test]
    fn enabling_jobs_rejects_unsupported_multiple_job_arguments_locally() {
        assert!(Cli::try_parse_from(["jenkins", "job", "enable", "one", "two"]).is_err());
    }

    #[test]
    fn profile_selection_can_follow_typed_subcommands() {
        let cli = Cli::try_parse_from(["jenkins", "job", "list", "--profile", "dev"]).unwrap();
        assert_eq!(cli.profile.as_deref(), Some("dev"));
    }

    #[test]
    fn global_profile_does_not_consume_native_or_escaped_plugin_arguments() {
        for args in [
            vec!["jenkins", "some-plugin", "--profile", "remote"],
            vec!["jenkins", "run", "--", "some-plugin", "--profile", "remote"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.profile.is_none());
            assert_eq!(
                cli.command.unwrap().remote_args().unwrap(),
                ["some-plugin", "--profile", "remote"]
            );
        }
    }
}
