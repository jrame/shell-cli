mod common;

use common::{parse, TerminalFixture};
use std::time::{Duration, Instant, SystemTime};

/// The silence a resize waits for: `SCREEN_QUIET` in `src/session.rs`.
const QUIET: Duration = Duration::from_millis(200);

/// Wall clock, which the terminal's process shares.
fn now() -> Duration {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
}

/// A resize that returned while the terminal was still redrawing.
struct EarlyReturn {
    started: Duration,
    returned: Duration,
    error: String,
}

impl EarlyReturn {
    /// Whether the terminal was silent for the whole quiet interval during the
    /// resize. Silence before it started or after it returned does not count.
    fn is_justified(&self, fixture: &TerminalFixture) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let gaps = std::fs::read_to_string(fixture.root.join("gaps")).unwrap();
            let mut complete = false;
            for gap in gaps.lines() {
                let (start, end) = gap.split_once(' ').unwrap();
                let [start, end] =
                    [start, end].map(|time| Duration::from_micros(time.parse().unwrap()));
                let silence = end
                    .min(self.returned)
                    .saturating_sub(start.max(self.started));
                if silence >= QUIET {
                    return true;
                }
                complete |= end >= self.returned;
            }
            // A gap still in progress is recorded only by the redraw that ends it.
            if complete {
                return false;
            }
            assert!(Instant::now() < deadline, "the terminal stopped redrawing");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Run `attempt` while the terminal redraws continuously. A loaded machine can
/// hold that output up for the quiet interval, and `quiet` is then the right
/// answer. Repeat an attempt only if the terminal recorded such a silence during
/// the resize: any other early return is a defect.
fn while_redrawing<T>(
    fixture: &TerminalFixture,
    attempt: impl Fn() -> Result<T, EarlyReturn>,
) -> T {
    for _ in 0..5 {
        fixture.control("busy");
        fixture.invoke(&["wait", "debug", "--text", "continuous redraw"], 0);
        match attempt() {
            Ok(result) => return result,
            Err(early) => {
                fixture.control("busy");
                assert!(early.is_justified(fixture), "{}", early.error);
            }
        }
    }
    panic!("the terminal output was held up during every attempt");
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

    // ConPTY repaints on its own after a resize, which starts the quiet interval.
    // Redraw continuously so that it cannot expire before the final frame.
    let screen = while_redrawing(&fixture, || {
        fixture.invoke(&["resize", "debug", "100", "30", "--async"], 0);
        let started = now();
        let resize = fixture.resize("110", "32");
        let resize = std::thread::spawn(move || {
            let output = resize.wait_with_output().unwrap();
            (output, now())
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // Status remains available while resize is waiting, without consuming its screen.
            let status = fixture.invoke(&["status", "debug"], 0);
            if status["size"]["width"] == 110 {
                break;
            }
            assert!(Instant::now() < deadline, "resize was not applied");
            std::thread::sleep(Duration::from_millis(10));
        }
        // One redraw after the resize must not finish it while more follow.
        fixture.invoke(&["wait", "debug", "--change"], 0);
        // A resize that has already returned cannot show the final frame.
        fixture.control("draw final frame");
        let (output, returned) = resize.join().unwrap();
        let screen = parse(output, 0);
        if screen["screen"].as_str().unwrap().contains("final frame") {
            Ok(screen)
        } else {
            Err(EarlyReturn {
                started,
                returned,
                error: format!("resize returned before the final frame: {screen}"),
            })
        }
    });
    assert_eq!(screen["wait_status"], "quiet");
    assert_eq!(screen["screen_mode"], "full");
    assert_eq!(
        screen["size"],
        serde_json::json!({"width": 110, "height": 32})
    );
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
    let timed_out = while_redrawing(&fixture, || {
        fixture.invoke(&["resize", "debug", "110", "32", "--async"], 0);
        let started = now();
        let output = fixture
            .command(&["--timeout", "1", "resize", "debug", "120", "34"], true)
            .output()
            .unwrap();
        if output.status.success() {
            return Err(EarlyReturn {
                started,
                returned: now(),
                error: String::from_utf8(output.stdout).unwrap(),
            });
        }
        Ok(parse(output, 6))
    });
    assert_eq!(timed_out["delivery"], "acknowledged");
    assert_eq!(timed_out["wait_status"], "timeout");
    assert_eq!(timed_out["error"]["code"], "timeout");
    assert_eq!(timed_out["screen_mode"], "full");
    assert_eq!(
        timed_out["size"],
        serde_json::json!({"width": 120, "height": 34})
    );
    assert!(
        timed_out["screen"]
            .as_str()
            .unwrap()
            .contains("continuous redraw"),
        "{timed_out}"
    );
    fixture.control("idle");
    assert_eq!(fixture.invoke(&["status", "debug"], 0)["pane_dead"], false);
}
