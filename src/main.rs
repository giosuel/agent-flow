//! `agentflow`: the AgentFlow server, a background program started by systemd (`agentflow serve`),
//! with its setup and the helper that works as the agents' user. People and agents type `flow`.

use std::ffi::OsString;
use std::path::PathBuf;

use agentflow::{config, db, github, hands, push, setup, util, web};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "agentflow", version = env!("APP_VERSION"), about = "The AgentFlow server (people and agents use `flow`)")]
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
    /// Back up the database now, into the data folder's backups (e.g. before an install). Opens it
    /// read-only, so it never migrates it; the server may keep running.
    Backup {
        /// What it's for, in the file's name, e.g. "pre-install".
        #[arg(long, default_value = "")]
        name: String,
    },
    /// Put a backup back in place of the database, with its notes, screenshots and push key when
    /// it has them. AgentFlow must be stopped; what it replaces is kept beside it.
    Restore {
        /// The backup, e.g. <data_dir>/backups/flow-2026-11-30.db.
        file: PathBuf,
    },
    /// Print the root command that installs Claude Code managed settings keeping agents' file
    /// tools away from AgentFlow's tokens and data (the packages will do this themselves).
    ManagedSettings,
    /// Make AgentFlow a system service running as its own user (run once with sudo after
    /// installing; `--dry-run` shows the steps).
    Setup(setup::SetupArgs),
    /// Do the server's jobs as the agents' user (run as that user, when AgentFlow runs as its own):
    /// the owner's buttons, gh, token files, new projects' folders, transcripts.
    Hands {
        /// Where to listen.
        #[arg(long, default_value = "/run/agentflow-hands/hands.sock")]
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
            let db = db::Db::open(&config.db_path())?;
            let vapid = push::Vapid::load_or_create(&config.data_dir())?;
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            runtime.block_on(web::serve(web::AppState::new(db, config, vapid, std::sync::Arc::new(github::GhCli))))
        }
        Command::Backup { name } => {
            let config = config::Config::load(&config_path)?;
            let path = agentflow::backup::backup_named(&config.data_dir(), &config.db_path(), &name)?;
            println!("{}", path.display());
            Ok(())
        }
        Command::Restore { file } => {
            let config = config::Config::load(&config_path)?;
            agentflow::backup::refuse_if_running(config.listen, &config.admin_socket())?;
            let r = agentflow::backup::restore(&config.data_dir(), &config.db_path(), &file)?;
            println!("restored {}", file.display());
            if let Some(b) = &r.before {
                println!("the database it replaced is kept as {}", b.display());
            }
            match &r.files {
                Some(f) => println!(
                    "notes, screenshots and vapid.key came from {} (the ones before are kept beside them)",
                    f.display()
                ),
                None => println!("this backup has no files folder: notes, screenshots and keys were left as they are"),
            }
            if !r.missing.is_empty() {
                println!("{} files the database names are missing: {}", r.missing.len(), r.missing.join(", "));
            }
            println!("start AgentFlow again; an older backup is brought up to date as it starts");
            Ok(())
        }
        Command::ManagedSettings => {
            let config = config::Config::load(&config_path)?;
            print!("{}", agentflow::hardening::managed_settings_command(&config)?);
            Ok(())
        }
        Command::Setup(a) => setup::setup(a),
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
