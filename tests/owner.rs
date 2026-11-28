//! The real session owner's loopback protocol, driven with a local terminal stand-in.
mod common;

use common::TerminalFixture;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn open() -> TerminalFixture {
    let fixture = TerminalFixture::new();
    fixture.invoke(
        &["open", "debug", "lab", "--width", "80", "--height", "24"],
        0,
    );
    fixture
}

#[test]
fn slow_client_does_not_delay_other_requests() {
    let fixture = open();
    // One idle connection and one stalled inside its request frame.
    let _idle = fixture.connect();
    let mut stalled = fixture.connect();
    stalled.write_all(b"{\"token\":").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let status = fixture.request(json!({"Status": {"host": "lab", "session": "debug"}}));
    let elapsed = started.elapsed();
    assert!(status["error"].is_null(), "{status}");
    assert_eq!(status["pane_dead"], false);
    // Frame reads have a two-second timeout, but never on the owner loop.
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    // The stalled client is eventually dropped without a reply.
    let mut byte = [0; 1];
    assert!(!matches!(stalled.read(&mut byte), Ok(n) if n > 0));
    assert!(
        fixture.request(json!({"Status": {"host": "lab", "session": "debug"}}))["error"].is_null()
    );
}

#[test]
fn viewer_refresh_omits_an_unchanged_screen() {
    let fixture = open();
    let id = fixture.record()["id"].clone();
    let view = |revision: Option<u64>, width: u16| -> Value {
        let reply = fixture.request(json!({"View": {
            "host": "lab", "session": "debug", "id": id, "bytes": [],
            "width": width, "height": 24, "screen_revision": revision
        }}));
        assert!(reply["error"].is_null(), "{reply}");
        assert_eq!(reply["pane_dead"], false);
        reply
    };
    let revision_of = |reply: &Value| reply["screen_revision"].as_u64().unwrap();
    // Late terminal output (such as a ConPTY repaint) may still change the
    // screen; follow it until a refresh reports no change.
    let settle = |mut revision: u64, width: u16| -> u64 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let reply = view(Some(revision), width);
            if reply["screen"].is_null() {
                assert_eq!(revision_of(&reply), revision);
                return revision;
            }
            revision = revision_of(&reply);
            assert!(Instant::now() < deadline, "screen never settled");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let first = view(None, 80);
    assert!(first["screen"].is_string());
    let revision = settle(revision_of(&first), 80);
    // A viewer without a revision always receives the screen.
    assert!(view(None, 80)["screen"].is_string());

    fixture.control("draw changed frame");
    let deadline = Instant::now() + Duration::from_secs(3);
    let changed = loop {
        let reply = view(Some(revision), 80);
        if reply["screen"]
            .as_str()
            .is_some_and(|s| s.contains("changed frame"))
        {
            break reply;
        }
        assert!(Instant::now() < deadline, "new output was not returned");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(revision_of(&changed), revision);
    let revision = settle(revision_of(&changed), 80);

    // Following a console resize returns the resized screen without output.
    let resized = view(Some(revision), 90);
    assert!(resized["screen"].is_string());
    assert_ne!(revision_of(&resized), revision);
    settle(revision_of(&resized), 90);
}
