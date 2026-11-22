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
