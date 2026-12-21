//! The real `agentflow` program starts and answers, on a Mac as on Linux (D-328): it binds
//! 127.0.0.1 on a free port with a data folder, config and home of its own, serves its pages,
//! keeps out who isn't signed in, and opens its admin socket, which refuses anyone but root (the
//! peer check: SO_PEERCRED on Linux, getpeereid on a Mac).

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// Stops the server when the test ends, however it ends.
struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, log: &Path, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(60) {
            panic!("{what} within 60 s; the server's log:\n{}", std::fs::read_to_string(log).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_real_server_starts_and_answers() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}");
    let (home, handbook) = (dir.path().join("home"), dir.path().join("handbook"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&handbook).unwrap();
    let admin = dir.path().join("run/admin.sock");
    let config = dir.path().join("config.toml");
    let p = |p: &Path| p.display().to_string();
    std::fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:{port}\"\npublic_url = \"{url}\"\ndata_dir = \"{}\"\nadmin_socket = \"{}\"\n\
             token_dir = \"{}\"\nhandbook_dir = \"{}\"\ntranscripts_dir = \"{}\"\n",
            p(&dir.path().join("data")),
            p(&admin),
            p(&dir.path().join("tokens")),
            p(&handbook),
            p(&dir.path().join("transcripts")),
        ),
    )
    .unwrap();
    let log = dir.path().join("server.log");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_agentflow"))
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .env("HOME", &home)
        .env("RUST_LOG", "agentflow=info,warn")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(dir.path().join("server.out")).unwrap())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut server = Server(child);

    let http = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    wait_for("the sign-in page", &log, || {
        assert!(server.0.try_wait().unwrap().is_none(), "the server ended: {}", std::fs::read_to_string(&log).unwrap());
        http.get(format!("{url}/login")).send().is_ok_and(|r| r.status() == 200)
    });
    let script = http.get(format!("{url}/install.sh")).send().unwrap().text().unwrap();
    assert!(script.starts_with("#!/bin/sh") && script.contains(&format!("url='{url}'")), "{script}");
    let status = http.get(format!("{url}/api/status")).send().unwrap().status();
    assert_eq!(status, 401, "nobody is signed in");
    let page = http.get(format!("{url}/")).send().unwrap().status();
    assert!(page == 401 || page.is_redirection(), "the start page is kept from a stranger: {page}");

    // The admin socket answers only root.
    wait_for("the admin socket", &log, || admin.exists());
    let mut stream = std::os::unix::net::UnixStream::connect(&admin).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    writeln!(stream, r#"{{"cmd":"invite"}}"#).unwrap();
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply).unwrap();
    if rustix::process::geteuid().is_root() {
        assert!(!reply.contains("only root may ask"), "{reply}");
    } else {
        assert!(reply.contains("only root may ask: run it with sudo"), "{reply}");
    }
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&admin).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600, "the socket is its user's alone");

    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("admin socket at"), "{text}");
    assert!(server.0.try_wait().unwrap().is_none(), "it still runs: {text}");
    drop(server);
}
