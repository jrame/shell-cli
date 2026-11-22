use serde_json::Value;
use std::path::PathBuf;
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

struct TerminalFixture {
    root: PathBuf,
    ssh: PathBuf,
}

impl TerminalFixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("shell-cli-resize-{}", uuid::Uuid::new_v4()));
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

    fn command(&self, args: &[&str], json: bool) -> Command {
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

    fn invoke(&self, args: &[&str], code: i32) -> Value {
        parse(self.command(args, true).output().unwrap(), code)
    }

    fn control(&self, command: &str) {
        std::fs::write(self.root.join("control"), command).unwrap();
    }

    fn resize(&self, width: &str, height: &str) -> Child {
        self.command(&["resize", "debug", width, height], true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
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

fn parse(output: Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn resize_waits_for_redraw_returns_full_screen_and_supports_async() {
    let fixture = TerminalFixture::new();
    fixture.invoke(
        &["open", "debug", "lab", "--width", "80", "--height", "24"],
        0,
    );
    fixture.invoke(&["read", "debug"], 0);

    let ack = fixture.invoke(&["resize", "debug", "100", "30", "--async"], 0);
    assert_eq!(ack["delivery"], "acknowledged");
    assert_eq!(ack["wait_status"], "skipped");
    assert_eq!(ack["size"], serde_json::json!({"width": 100, "height": 30}));
    assert!(ack["screen"].is_null());
    assert!(ack["screen_mode"].is_null());
    // An async resize does not consume the baseline; the next read must be full.
    assert_eq!(fixture.invoke(&["read", "debug"], 0)["screen_mode"], "full");

    let mut resize = fixture.resize("110", "32");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // Status remains available while resize is waiting, without consuming its screen.
        let status = fixture.invoke(&["status", "debug"], 0);
        if status["size"]["width"] == 110 {
            break;
        }
        assert!(Instant::now() < deadline, "resize was not applied");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(resize.try_wait().unwrap().is_none());
    fixture.control("draw intermediate frame");
    std::thread::sleep(Duration::from_millis(100));
    fixture.control("draw final frame");
    let screen = parse(resize.wait_with_output().unwrap(), 0);
    assert_eq!(screen["wait_status"], "quiet");
    assert_eq!(screen["screen_mode"], "full");
    assert_eq!(
        screen["size"],
        serde_json::json!({"width": 110, "height": 32})
    );
    assert!(screen["screen"].as_str().unwrap().contains("final frame"));
    assert_eq!(screen["row_wrapped"].as_array().unwrap().len(), 32);
    // The returned full screen becomes the baseline for subsequent delta reads.
    let delta = fixture.invoke(&["read", "debug"], 0);
    assert_eq!(delta["screen_mode"], "delta");
    assert_eq!(delta["screen"], "");

    let unchanged = fixture.invoke(&["resize", "debug", "110", "32"], 0);
    assert_eq!(unchanged["wait_status"], "unchanged");
    assert_eq!(unchanged["screen_mode"], "full");
    assert!(unchanged["screen"]
        .as_str()
        .unwrap()
        .contains("final frame"));
    let output = fixture
        .command(&["resize", "debug", "110", "32"], false)
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("###screen full\n"));
    assert!(text.contains("size: height: 32 width: 110\n"));

    let output = fixture
        .command(&["resize", "debug", "110", "32", "--async"], false)
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("###screen"));
    assert!(!text.contains("###metadata"));
    assert!(text.contains("size:\n  height: 32\n  width: 110\n"));

    // Continuous output cannot satisfy the quiet interval. The deadline still
    // returns the applied size and full screen without undoing the resize.
    fixture.control("busy");
    let timed_out = fixture.invoke(&["--timeout", "1", "resize", "debug", "120", "34"], 6);
    assert_eq!(timed_out["delivery"], "acknowledged");
    assert_eq!(timed_out["wait_status"], "timeout");
    assert_eq!(timed_out["error"]["code"], "timeout");
    assert_eq!(timed_out["screen_mode"], "full");
    assert_eq!(
        timed_out["size"],
        serde_json::json!({"width": 120, "height": 34})
    );
    assert!(timed_out["screen"]
        .as_str()
        .unwrap()
        .contains("continuous redraw"));
    fixture.control("idle");
    assert_eq!(fixture.invoke(&["status", "debug"], 0)["pane_dead"], false);
}
