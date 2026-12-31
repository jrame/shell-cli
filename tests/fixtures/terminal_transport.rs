//! Local stand-in for SSH: controlled terminal redraws without a network connection.
use std::io::{self, Write};
use std::time::{Duration, SystemTime};

/// Overwrite the screen, then erase the rest. Clearing it first would let a
/// snapshot taken between the two steps see an empty screen.
fn draw(text: &str) {
    print!("\x1b[H{text}\x1b[J");
    io::stdout().flush().unwrap();
}

/// Wall clock, which the test process shares.
fn now() -> u128 {
    let elapsed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    elapsed.unwrap().as_micros()
}

fn main() {
    let bootstrap = std::env::args().last().unwrap();
    let start = bootstrap.find("SHELL_CLI_READY_").unwrap();
    let marker: String = bootstrap[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    println!("{marker}");
    io::stdout().flush().unwrap();

    #[cfg(unix)]
    if std::env::args().any(|a| a == "fixture-posix") {
        use std::os::unix::process::CommandExt;
        panic!(
            "{}",
            std::process::Command::new("/bin/sh")
                .arg("-i")
                .env_remove("ENV")
                .env("PS1", "fixture> ")
                .exec()
        );
    }
    if std::env::args().any(|a| a == "fixture-markers") {
        for line in io::stdin().lines().map_while(Result::ok) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[0] != "printf" {
                continue;
            }
            let end = fields.len() - 3;
            println!(
                "\n{}{}\nfixture output\n{}{}007.",
                fields[2],
                fields[3].trim_end_matches(';'),
                fields[end],
                fields[end + 1]
            );
            io::stdout().flush().unwrap();
        }
        return;
    }
    let control = std::env::var_os("SHELL_CLI_TEST_TERMINAL_CONTROL").unwrap();
    let mut previous = String::new();
    // Record the longest silence each redraw can have ended, from the start of the
    // previous continuous frame to the end of this one, so that a test can tell a
    // loaded machine from a defect.
    let gaps = std::path::Path::new(&control).with_file_name("gaps");
    let mut gaps = std::fs::File::create(gaps).unwrap();
    let mut frame = 0u64;
    let mut last_busy: Option<u128> = None;
    loop {
        let command = std::fs::read_to_string(&control).unwrap_or_default();
        // The file is empty while a test is replacing its contents.
        if !command.is_empty() {
            let started = now();
            let busy = command == "busy";
            if busy {
                frame += 1;
                draw(&format!("continuous redraw {frame}."));
            } else if command != previous {
                if let Some(text) = command.strip_prefix("draw ") {
                    draw(text);
                }
            }
            if let Some(last) = last_busy {
                let gap = format!("{last} {}\n", now());
                gaps.write_all(gap.as_bytes()).unwrap();
            }
            last_busy = busy.then_some(started);
            previous = command;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
