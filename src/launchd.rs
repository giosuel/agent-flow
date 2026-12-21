//! launchd jobs, a Mac's systemd units (D-326 for the builder, D-328 for the server): the
//! property list of a job that runs one program and comes back when it ends, and the
//! `launchctl` commands that load, restart and unload one. Written as text, so the plists are
//! checked by tests on any machine.

use std::path::{Path, PathBuf};

/// Text for an XML property list.
pub fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// One job: a program kept running from when it's loaded.
pub struct Job<'a> {
    pub label: &'a str,
    /// Who wrote it, for the comment at its top, e.g. "AgentFlow's builder (written by flow builder add)".
    pub about: &'a str,
    /// The program and its arguments.
    pub args: Vec<String>,
    /// A LaunchDaemon's user and group; None for a LaunchAgent, which runs as the user it's
    /// loaded for.
    pub user: Option<(&'a str, &'a str)>,
    /// Its HOME and working folder.
    pub home: &'a Path,
    /// Its environment besides HOME, e.g. PATH.
    pub env: Vec<(&'a str, String)>,
    /// Where its output goes (both streams).
    pub log: PathBuf,
    /// The permission bits its files leave out (systemd's UMask), e.g. 0o077.
    pub umask: Option<u32>,
}

impl Job<'_> {
    /// The plist: run at load, kept alive (started again 5 s after it ends, systemd's
    /// Restart=always with RestartSec=5).
    pub fn plist(&self) -> String {
        let home = xml(&self.home.display().to_string());
        let log = xml(&self.log.display().to_string());
        let user = self
            .user
            .map(|(u, g)| {
                format!(
                    "  <key>UserName</key><string>{}</string>\n  <key>GroupName</key><string>{}</string>\n",
                    xml(u),
                    xml(g)
                )
            })
            .unwrap_or_default();
        let args: String = self.args.iter().map(|a| format!("<string>{}</string>", xml(a))).collect();
        let env: String =
            self.env.iter().map(|(k, v)| format!("    <key>{}</key><string>{}</string>\n", xml(k), xml(v))).collect();
        let umask = self.umask.map(|m| format!("  <key>Umask</key><integer>{m}</integer>\n")).unwrap_or_default();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- {about}. -->
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
{user}  <key>ProgramArguments</key><array>{args}</array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>{home}</string>
{env}  </dict>
  <key>WorkingDirectory</key><string>{home}</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>5</integer>
  <key>ProcessType</key><string>Standard</string>
{umask}  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            about = self.about.replace("--", "-"),
            label = xml(self.label),
        )
    }
}

/// This user's launchd domains for an agent: their login session's, or without one (over ssh)
/// the user's own.
pub fn user_domains(uid: u32) -> [String; 2] {
    [format!("gui/{uid}"), format!("user/{uid}")]
}

/// The commands that load a job's plist into a domain in place of one loaded before: unload it
/// (which fails, harmlessly, when it isn't loaded), then load it.
pub fn reload(domain: &str, label: &str, plist: &Path) -> [Vec<String>; 2] {
    [
        vec!["launchctl".into(), "bootout".into(), format!("{domain}/{label}")],
        vec!["launchctl".into(), "bootstrap".into(), domain.into(), plist.display().to_string()],
    ]
}

/// Loads a job into the first of `domains` that takes it, in place of one loaded before. A job
/// just unloaded can take a moment to go, and loading it again meanwhile fails: tried a few times.
pub fn load(domains: &[String], label: &str, plist: &Path) -> anyhow::Result<String> {
    let run = |argv: &[String], quiet: bool| {
        let mut c = std::process::Command::new(&argv[0]);
        c.args(&argv[1..]);
        if quiet {
            c.stderr(std::process::Stdio::null());
        }
        c.status().is_ok_and(|s| s.success())
    };
    for domain in domains {
        let [bootout, bootstrap] = reload(domain, label, plist);
        run(&bootout, true);
        for attempt in 0..10 {
            if run(&bootstrap, attempt < 9) {
                return Ok(domain.clone());
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    anyhow::bail!("launchctl bootstrap {} {} failed", domains.join(" or "), plist.display())
}

/// Unloads a job from whichever of `domains` it's in; false if it was in none.
pub fn unload(domains: &[String], label: &str) -> bool {
    domains.iter().any(|d| {
        std::process::Command::new("launchctl")
            .args(["bootout", &format!("{d}/{label}")])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_macs_launchd_plist_quotes_what_it_holds() {
        let job = Job {
            label: "ch.example.a&b",
            about: "a test -- of comments",
            args: vec!["/bin/x<y".into(), "serve".into()],
            user: Some(("me", "staff")),
            home: Path::new("/Users/me"),
            env: vec![("PATH", "/usr/bin:/bin".into())],
            log: "/Users/me/Library/Logs/x.log".into(),
            umask: Some(0o077),
        };
        let p = job.plist();
        for want in [
            "<!-- a test - of comments. -->",
            "<key>Label</key><string>ch.example.a&amp;b</string>",
            "<key>UserName</key><string>me</string>\n  <key>GroupName</key><string>staff</string>",
            "<array><string>/bin/x&lt;y</string><string>serve</string></array>",
            "<key>HOME</key><string>/Users/me</string>\n    <key>PATH</key><string>/usr/bin:/bin</string>\n  </dict>",
            "<key>Umask</key><integer>63</integer>",
            "<key>StandardErrorPath</key><string>/Users/me/Library/Logs/x.log</string>",
        ] {
            assert!(p.contains(want), "{want} is missing:\n{p}");
        }
        let agent = Job { user: None, umask: None, ..job }.plist();
        assert!(!agent.contains("UserName") && !agent.contains("Umask"), "{agent}");
        let [out, load] = reload("system", "ch.example.x", Path::new("/Library/LaunchDaemons/ch.example.x.plist"));
        assert_eq!(out.join(" "), "launchctl bootout system/ch.example.x");
        assert_eq!(load.join(" "), "launchctl bootstrap system /Library/LaunchDaemons/ch.example.x.plist");
        assert_eq!(user_domains(501), ["gui/501".to_owned(), "user/501".to_owned()]);
    }

    /// The plists are what launchd reads: plutil, the Mac's own checker, finds nothing wrong.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_plutil_accepts_a_plist() {
        let dir = tempfile::tempdir().unwrap();
        let job = Job {
            label: "ch.example.x",
            about: "a test",
            args: vec!["/usr/bin/true".into()],
            user: Some(("nobody", "nobody")),
            home: dir.path(),
            env: vec![("PATH", "/usr/bin:/bin".into())],
            log: dir.path().join("x.log"),
            umask: Some(0o077),
        };
        let file = dir.path().join("x.plist");
        std::fs::write(&file, job.plist()).unwrap();
        let out = std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&file).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    }
}
