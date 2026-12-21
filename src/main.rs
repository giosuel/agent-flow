//! `agentflow`: the AgentFlow server, a background program started by systemd (`agentflow serve`;
//! on a Mac by launchd), with its setup and the helper that works as the agents' user. People and
//! agents type `flow`.

use std::ffi::OsString;
use std::path::PathBuf;

use agentflow::{config, db, github, hands, push, setup, util, web};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "agentflow", version = agentflow::clients::version(), about = "The AgentFlow server (people and agents use `flow`)")]
struct Args {
    /// The server's config file.
    #[arg(long, global = true, env = "AGENTFLOW_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve,
    /// Write every project as Markdown, readable without AgentFlow, into <data_dir>/export or
    /// another folder. Opens the database read-only, so the server may keep running. Not a backup:
    /// back up the data folder yourself (see the self-hosting docs).
    Export {
        /// The folder to write into.
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Print the root command that installs Claude Code managed settings keeping agents' file
    /// tools away from AgentFlow's tokens and data (the packages will do this themselves).
    ManagedSettings,
    /// Make AgentFlow a system service running as its own user (run once with sudo after
    /// installing; `--dry-run` shows the steps). On a Mac too, with launchd.
    Setup(setup::SetupArgs),
    /// On a Mac: run this program as your own server, a launchd agent that starts at your login
    /// (scripts/install.sh runs it). On Linux, the install script's systemd user service does that.
    #[cfg_attr(not(target_os = "macos"), command(hide = true))]
    LaunchAgent(setup::LaunchAgentArgs),
    /// The programs handed out to Macs (Apple silicon): `flow` and `agentflow-builder` built on a
    /// Mac, of this server's version. A released server takes them from its GitHub release itself.
    #[command(subcommand)]
    Clients(ClientsCommand),
    /// Do the server's jobs as the agents' user (run as that user, when AgentFlow runs as its own):
    /// the owner's buttons, gh, token files, new projects' folders, transcripts.
    Hands {
        /// Where to listen.
        #[arg(long, default_value = setup::HANDS_SOCKET)]
        socket: PathBuf,
        /// The only user allowed to send jobs: AgentFlow's own.
        #[arg(long, default_value = "agentflow")]
        server_user: String,
    },
    /// The client commands moved to `flow`. For one release, `flow hello`, `news`,
    /// `publish` and the others are handed to `flow`, so hooks written before keep working.
    #[command(external_subcommand)]
    Moved(Vec<OsString>),
}

#[derive(Subcommand)]
enum ClientsCommand {
    /// Hand these programs out: files named flow and agentflow-builder, built for the platform
    /// from this server's commit (`cargo build --release --bin flow --bin agentflow-builder`).
    Add {
        /// The only one so far: macos-aarch64.
        platform: String,
        /// The programs.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Only check them (their kind and version).
        #[arg(long)]
        check: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "agentflow=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let config_path = args.config.clone().unwrap_or_else(config::Config::default_path);
    match args.command {
        Command::Serve => {
            let config = config::Config::load(&config_path)?;
            config.apply();
            // A first start: the data folder may not be there yet (systemd's StateDirectory makes
            // the system install's; a user's server, on Linux or a Mac, has none to make it).
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(config.data_dir())?;
            let vapid = push::Vapid::load_or_create(&config.data_dir())?;
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            runtime.block_on(async {
                let db = db::Db::open(config.database()?).await?;
                web::serve(web::AppState::new(db, config, vapid, std::sync::Arc::new(github::GhCli))).await
            })
        }
        Command::Export { to } => {
            let config = config::Config::load(&config_path)?;
            let dir = to.unwrap_or_else(|| config.data_dir().join("export"));
            let (db, out) = (config.database()?, dir.clone());
            let n = agentflow::db::blocking(async move { agentflow::export::export_from(&db, &out).await })?;
            println!("exported {n} projects to {}", dir.display());
            Ok(())
        }
        Command::ManagedSettings => {
            let config = config::Config::load(&config_path)?;
            print!("{}", agentflow::hardening::managed_settings_command(&config)?);
            Ok(())
        }
        Command::Clients(ClientsCommand::Add { platform, files, check }) => {
            let config = config::Config::load(&config_path)?;
            let names = agentflow::clients::add(&config, &platform, &files, check)?;
            let what = format!("{} for {platform}, version {}", names.join(" and "), agentflow::clients::version());
            if check {
                println!("{what}: fine");
            } else {
                println!("handing out {what}");
            }
            Ok(())
        }
        Command::Setup(a) => setup::setup(a),
        Command::LaunchAgent(a) => setup::launch_agent(a),
        Command::Hands { socket, server_user } => hands::serve(&socket, util::uid_of(&server_user)?),
        Command::Moved(rest) => moved(args.config, rest),
    }
}

/// Hands a client command that used to be `agentflow <command>` to `flow`, with the same
/// arguments and environment. Only the commands that moved; anything else is an error as before.
fn moved(config: Option<PathBuf>, rest: Vec<OsString>) -> anyhow::Result<()> {
    let name = rest.first().and_then(|n| n.to_str()).unwrap_or("");
    if !util::MOVED_TO_FLOW.contains(&name) {
        anyhow::bail!("unknown command {name:?} (see agentflow --help; people and agents use `flow`)");
    }
    eprintln!("note: `agentflow {name}` is now `flow {name}`; this forwarding goes away in the next release");
    let mut cmd = std::process::Command::new(util::flow_path());
    if let Some(c) = config {
        cmd.arg("--config").arg(c);
    }
    use std::os::unix::process::CommandExt;
    let err = cmd.args(rest).exec();
    Err(anyhow::anyhow!("starting flow ({}): {err}", util::flow_path().display()))
}
