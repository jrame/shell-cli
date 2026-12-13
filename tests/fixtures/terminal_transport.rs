//! Local stand-in for SSH: controlled terminal redraws without a network connection.
use std::io::{self, Write};
use std::time::Duration;

fn draw(text: &str) {
    print!("\x1b[2J\x1b[H{text}");
    io::stdout().flush().unwrap();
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
    loop {
        let command = std::fs::read_to_string(&control).unwrap_or_default();
        if command == "busy" {
            draw("continuous redraw");
        } else if command != previous {
            if let Some(text) = command.strip_prefix("draw ") {
                draw(text);
            }
        }
        previous = command;
        std::thread::sleep(Duration::from_millis(30));
    }
}
