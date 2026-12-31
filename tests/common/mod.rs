//! Shared harness: a real session owner whose SSH is a local terminal stand-in.
#![allow(dead_code)]
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output};
use std::time::Duration;

pub struct TerminalFixture {
    pub root: PathBuf,
    pub ssh: PathBuf,
}

impl TerminalFixture {
    pub fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("shell-cli-terminal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let ssh = root.join(format!(
            "terminal-transport{}",
            std::env::consts::EXE_SUFFIX
        ));
        assert!(Command::new("rustc")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/terminal_transport.rs"
            ))
            .arg("-o")
            .arg(&ssh)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("config.json"), "{}").unwrap();
        Self { root, ssh }
    }

    pub fn command(&self, args: &[&str], json: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shell"));
        command
            .env("SHELL_CLI_STATE_DIR", self.root.join("state"))
            .env("SHELL_CLI_TEST_TERMINAL_CONTROL", self.root.join("control"))
            .arg("--config")
            .arg(self.root.join("config.json"))
            .arg("--ssh")
            .arg(&self.ssh);
        if !args.contains(&"--timeout") {
            command.args(["--timeout", "3"]);
        }
        if json {
            command.args(["--format", "json"]);
        }
        command.args(args);
        command
    }

    pub fn invoke(&self, args: &[&str], code: i32) -> Value {
        parse(self.command(args, true).output().unwrap(), code)
    }

    pub fn control(&self, command: &str) {
        std::fs::write(self.root.join("control"), command).unwrap();
    }

    /// Start a resize that outlasts the commands a test runs while it waits.
    pub fn resize(&self, width: &str, height: &str) -> Child {
        self.command(&["--timeout", "15", "resize", "debug", width, height], true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// The published owner record of session `debug`.
    pub fn record(&self) -> Value {
        std::fs::read_dir(self.root.join("state"))
            .unwrap()
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap())
            .find(|record| record["session"] == "debug")
            .unwrap()
    }

    /// Connect to the owner of session `debug`.
    pub fn connect(&self) -> TcpStream {
        let port = self.record()["port"].as_u64().unwrap() as u16;
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    /// Send one authenticated protocol frame to the owner and return its reply.
    pub fn request(&self, action: Value) -> Value {
        let token = self.record()["token"].clone();
        let mut stream = self.connect();
        let frame = serde_json::json!({"token": token, "timeout": 2, "action": action});
        writeln!(stream, "{frame}").unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for TerminalFixture {
    fn drop(&mut self) {
        let _ = self.command(&["close", "debug"], true).output();
        // The owner closes its PTY and lock handles after acknowledging close.
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub fn parse(output: Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
