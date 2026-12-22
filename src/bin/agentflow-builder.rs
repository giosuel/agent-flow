//! `agentflow-builder`: a build machine's background program. It connects to the AgentFlow server
//! and runs the builds and tests agents send with `flow remote` (the owner, 2026-11-13). Its
//! service (systemd on Linux, launchd on a Mac, a Windows service) starts it; `flow builder add`
//! sets it up.

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
#[command(name = "agentflow-builder", version = agentflow::clients::version(), about = "AgentFlow's builder: runs builds and tests for agents (flow builder add sets it up)")]
struct Args {
    /// Its config (default ~/.config/agentflow/builder.toml, written by flow builder add).
    #[arg(long, env = "AGENTFLOW_BUILDER_CONFIG")]
    config: Option<PathBuf>,
    #[cfg(windows)]
    #[command(subcommand)]
    command: Option<agentflow::windows_builder::Command>,
}

fn main() -> anyhow::Result<()> {
    // Jobs run as this user and can send this program a signal: no core dump, which would hold
    // its token for them to read, and no reading its memory either (T-168). On a Mac only the
    // core dump needs turning off: reading another process's memory takes a debugger's
    // entitlement there. Windows writes no dumps unless told to.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    #[cfg(target_os = "macos")]
    let _ = rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit { current: Some(0), maximum: Some(0) },
    );
    let args = Args::parse();
    #[cfg(windows)]
    if let Some(command) = args.command {
        std::process::exit(agentflow::windows_builder::run(command, args.config)?);
    }
    let path = args.config.unwrap_or_else(agentflow::builder::Config::default_path);
    let cfg = agentflow::builder::Config::load(&path)?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(agentflow::builder::run(cfg))
}
