//! The real binary as a running server, for tests of what a start does with its settings.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// An address nothing is listening on right now.
pub fn free_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// `spokes` with the database in `dir`, a free LAN port and only the given SPOKES_* settings.
fn command(dir: &Path, lan: SocketAddr, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spokes"));
    for (k, _) in std::env::vars() {
        if k.starts_with("SPOKES_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("SPOKES_DB_PATH", dir.join("spokes.db"))
        .env("SPOKES_BIND", lan.to_string())
        .envs(env.iter().copied());
    cmd
}

/// The server, running until dropped.
pub struct Running {
    child: Child,
    dir: PathBuf,
    env: Vec<(String, String)>,
    pub lan: SocketAddr,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    /// Starts it and waits for the LAN `/health`; panics with its output if it exits instead.
    pub fn start(dir: &Path, env: &[(&str, &str)]) -> Running {
        let lan = free_addr();
        let out = std::fs::File::create(dir.join("out.log")).unwrap();
        let child = command(dir, lan, env)
            .stderr(Stdio::from(out.try_clone().unwrap()))
            .stdout(Stdio::from(out))
            .spawn()
            .unwrap();
        let mut running = Running {
            child,
            dir: dir.to_path_buf(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            lan,
        };
        for _ in 0..200 {
            if let Some(status) = running.child.try_wait().unwrap() {
                panic!("spokes exited ({status}): {}", running.output());
            }
            if healthy(lan) {
                return running;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no /health: {}", running.output());
    }

    pub fn output(&self) -> String {
        std::fs::read_to_string(self.dir.join("out.log")).unwrap()
    }

    /// The one ERROR line of a start that left the public listener off.
    pub fn error_line(&self) -> String {
        let out = self.output();
        let errors: Vec<&str> = out.lines().filter(|l| l.contains("ERROR")).collect();
        assert_eq!(errors.len(), 1, "expected one error: {out}");
        assert!(errors[0].contains("public listener is off"), "{out}");
        errors[0].to_string()
    }

    /// Whether `spokes healthcheck`, the container's probe, passes with the same settings.
    pub fn healthcheck_passes(&self) -> bool {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        command(&self.dir, self.lan, &env)
            .arg("healthcheck")
            .status()
            .unwrap()
            .success()
    }
}

fn healthy(addr: SocketAddr) -> bool {
    let probe = || -> std::io::Result<bool> {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        write!(
            stream,
            "GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response.starts_with("HTTP/1.1 200"))
    };
    probe().unwrap_or(false)
}
