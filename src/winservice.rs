//! A Windows builder's service, as `flow builder add` sets it up: `agentflow-builder service`
//! under a virtual account of its own (`NT SERVICE\agentflow-builder`), which Windows makes with
//! the service and which has no password. It runs from boot with nobody logged in, can't read the
//! owner's files, and has a home of its own (C:\Windows\ServiceProfiles\agentflow-builder) for the
//! work folders and the tools `flow remote --setup` installs. Its config and token are in
//! %ProgramData%\agentflow-builder, which only it and administrators can open; the program is in
//! %ProgramFiles%\agentflow-builder, which it can't change.
//!
//! Everything here is a program Windows has (sc, icacls, reg), shown before it runs, as the Linux
//! and Mac setups do. What the service does while it runs is in `windows_builder`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::builder_cmd::run_shown;

pub const SERVICE: &str = "agentflow-builder";
/// The account Windows gives the service.
const ACCOUNT: &str = r"NT SERVICE\agentflow-builder";

/// What a machine without Git for Windows is told.
pub const NEEDS_GIT: &str = "the builder needs Git for Windows (it brings the shell that builders run their scripts with):\n  winget install --id Git.Git -e --source winget";

fn folder(var: &str, usual: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| usual.into(), PathBuf::from)
}

/// Where its config, token and log are.
pub fn data_dir() -> PathBuf {
    folder("ProgramData", r"C:\ProgramData").join(SERVICE)
}

fn program_dir() -> PathBuf {
    folder("ProgramFiles", r"C:\Program Files").join(SERVICE)
}

/// Where Git for Windows is installed, if it is with its shell (MinGit comes without one): where
/// `git` on the PATH says, or the usual place, for a terminal from before it was installed.
pub fn git_root() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|d| d.join("git.exe").is_file())
        // <root>\cmd, or <root>\mingw64\bin.
        .flat_map(|d| d.ancestors().skip(1).take(2).map(Path::to_owned).collect::<Vec<_>>())
        .chain([folder("ProgramFiles", r"C:\Program Files").join("Git")])
        .find(|root| root.join(r"usr\bin\sh.exe").is_file())
}

/// Whether this machine has the builder's service.
pub fn installed() -> bool {
    std::process::Command::new("sc").args(["query", SERVICE]).output().is_ok_and(|o| o.status.success())
}

/// `sc create`'s arguments; it wants each `name=` and its value apart.
fn create_args(program: &Path) -> Vec<String> {
    let run = format!("\"{}\" service", program.display());
    ["create", SERVICE, "binPath=", &run, "start=", "auto", "obj=", ACCOUNT, "DisplayName=", "AgentFlow builder"]
        .map(str::to_owned)
        .to_vec()
}

fn shown(program: &str, args: &[&str]) -> anyhow::Result<()> {
    run_shown(&[&[program], args].concat(), None)
}

/// Installs and starts the service.
pub fn install(program: &Path, toml_text: &str, token: &str) -> anyhow::Result<()> {
    let (data, programs) = (data_dir(), program_dir());
    std::fs::create_dir_all(&programs).with_context(|| format!("creating {}", programs.display()))?;
    let installed = programs.join("agentflow-builder.exe");
    std::fs::copy(program, &installed).with_context(|| format!("copying the program to {}", installed.display()))?;
    // Closed to everyone but the system and administrators (by their ids: the names are
    // translated) before the token is written into it.
    std::fs::create_dir_all(&data).with_context(|| format!("creating {}", data.display()))?;
    let d = data.display().to_string();
    shown(
        "icacls",
        &[&d, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "/grant:r", "*S-1-5-32-544:(OI)(CI)F", "/q"],
    )?;
    std::fs::write(data.join("builder.token"), format!("{token}\n"))?;
    std::fs::write(data.join("builder.toml"), config_text(toml_text, &data))?;
    // So the builder can make a project's links, and paths can be longer than 260 characters:
    // Windows keeps both for administrators or off unless told otherwise.
    for (key, value) in [
        (r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock", "AllowDevelopmentWithoutDevLicense"),
        (r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem", "LongPathsEnabled"),
    ] {
        shown("reg", &["add", key, "/v", value, "/t", "REG_DWORD", "/d", "1", "/f"])?;
    }
    let args = create_args(&installed);
    shown("sc", &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    shown("sc", &["description", SERVICE, "Runs builds and tests for AgentFlow (set up by flow builder add)."])?;
    // Started again whenever it ends, also with an error of its own.
    shown("sc", &["failure", SERVICE, "reset=", "86400", "actions=", "restart/5000/restart/5000/restart/30000"])?;
    shown("sc", &["failureflag", SERVICE, "1"])?;
    shown("icacls", &[&d, "/grant", &format!("{ACCOUNT}:(OI)(CI)M"), "/q"])?;
    shown("sc", &["start", SERVICE])
}

/// The builder's config with where its token is: not in its home, as elsewhere.
fn config_text(toml_text: &str, data: &Path) -> String {
    let token = data.join("builder.token").display().to_string();
    format!("{toml_text}token_file = {}\n", toml::Value::String(token))
}

/// Stops the service, and waits until it has.
fn stop() -> anyhow::Result<()> {
    let sc = |args: &[&str]| std::process::Command::new("sc").args(args).output();
    sc(&["stop", SERVICE])?;
    for _ in 0..60 {
        // "STATE : 1 STOPPED": the number is the same in every language.
        let o = sc(&["query", SERVICE])?;
        let said = String::from_utf8_lossy(&o.stdout).into_owned();
        if !o.status.success() || state_of(&said) == Some(1) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("the service {SERVICE} didn't stop within 30 s")
}

/// The state's number in what `sc query` says: its second line with a number after the colon
/// (the first is the service's type).
fn state_of(said: &str) -> Option<u32> {
    said.lines().filter_map(|l| l.split_once(": ")?.1.split_whitespace().next()?.parse().ok()).nth(1)
}

/// Starts it again, for a changed config.
pub fn restart() -> anyhow::Result<()> {
    stop()?;
    shown("sc", &["start", SERVICE])
}

/// Removes the service, its program, config and token; with `home`, its account's folder too
/// (work folders, stored files, tools).
pub fn remove(home: bool) -> anyhow::Result<()> {
    stop()?;
    if home {
        // `rd` removes the links in it and not what they lead to. Windows keeps the account's
        // registry files (a few MB) open until it restarts: they stay, and a builder added again
        // uses them.
        let home = folder("SystemRoot", r"C:\Windows").join("ServiceProfiles").join(SERVICE);
        let long = format!(r"\\?\{}", home.display());
        let _ = std::process::Command::new("cmd").args(["/c", "rd", "/s", "/q", &long]).output();
        let left = [home.join("agentflow"), home.join(".local")];
        if let Some(d) = left.iter().find(|d| d.exists()) {
            eprintln!("couldn't delete all of {}; delete it by hand", d.display());
        }
    }
    shown("sc", &["delete", SERVICE])?;
    for d in [program_dir(), data_dir()] {
        // Its program is in use for a moment after Windows calls the service stopped.
        let mut gone = std::fs::remove_dir_all(&d);
        for _ in 0..20 {
            if !d.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            gone = std::fs::remove_dir_all(&d);
        }
        if let (Err(e), true) = (gone, d.exists()) {
            eprintln!("couldn't delete {}: {e}", d.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_builders_service() {
        let args = create_args(Path::new(r"C:\Program Files\agentflow-builder\agentflow-builder.exe"));
        let at = |name: &str| args[args.iter().position(|a| a == name).unwrap() + 1].clone();
        // The program's path has a space, so it's quoted: Windows would try C:\Program.exe first.
        assert_eq!(at("binPath="), r#""C:\Program Files\agentflow-builder\agentflow-builder.exe" service"#);
        assert_eq!(at("obj="), r"NT SERVICE\agentflow-builder");
        assert_eq!(at("start="), "auto");
        let said = "\r\nSERVICE_NAME: agentflow-builder \r\n        TYPE               : 10  WIN32_OWN_PROCESS  \r\n        STATE              : 4  RUNNING \r\n        WIN32_EXIT_CODE    : 0  (0x0)\r\n";
        assert_eq!(state_of(said), Some(4));
        // Its config is read back with the token's path as it is, backslashes and all.
        let text = config_text("url = \"https://x\"\nname = \"w\"\n", Path::new(r"C:\ProgramData\agentflow-builder"));
        let c: crate::builder::Config = toml::from_str(&text).unwrap();
        assert!(c.name == "w" && c.token_file.starts_with(r"C:\ProgramData\agentflow-builder"), "{c:?}");
    }
}
