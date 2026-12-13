//! Recover output flags from a command line rejected by clap.
use super::{Format, Options};
use std::ffi::OsString;
/// Names of every option that takes a value, read from the clap definition of
/// the whole command tree so new options are covered automatically.
pub(super) struct ValueOptions {
    pub(super) long: Vec<String>,
    pub(super) short: Vec<char>,
}

impl ValueOptions {
    pub(super) fn from_cli() -> Self {
        let mut command = <crate::Cli as clap::CommandFactory>::command();
        command.build();
        let mut names = Self {
            long: Vec::new(),
            short: Vec::new(),
        };
        let mut pending = vec![&command];
        while let Some(command) = pending.pop() {
            for arg in command.get_arguments().filter(|arg| {
                !arg.is_positional() && arg.get_num_args().is_some_and(|n| n.takes_values())
            }) {
                names.long.extend(arg.get_long().map(str::to_owned));
                names.long.extend(
                    arg.get_all_aliases()
                        .into_iter()
                        .flatten()
                        .map(str::to_owned),
                );
                names.short.extend(arg.get_short());
                names
                    .short
                    .extend(arg.get_all_short_aliases().into_iter().flatten());
            }
            pending.extend(command.get_subcommands());
        }
        names
    }

    /// Whether `arg` is a value-taking option whose value is the next argument
    /// (not attached with `--name=value`, `-xVALUE` or a short-flag cluster).
    fn consumes_next(&self, arg: &str) -> bool {
        if let Some(long) = arg.strip_prefix("--") {
            return self.long.iter().any(|name| name == long);
        }
        let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.is_empty()) else {
            return false;
        };
        // Like clap: flags may be grouped; the first value option takes the
        // rest of the token, or the next argument when it ends the token.
        let mut chars = cluster.chars();
        while let Some(c) = chars.next() {
            if self.short.contains(&c) {
                return chars.as_str().is_empty();
            }
        }
        false
    }
}

impl Options {
    // Recover output preferences even when clap rejects the command. Skip
    // option values so command text or file paths cannot select output flags.
    pub(crate) fn from_raw_args(args: &[OsString]) -> Self {
        let values = ValueOptions::from_cli();
        let mut options = Self::default();
        let mut args = args.iter().skip(1);
        while let Some(arg) = args.next() {
            let arg = arg.to_string_lossy();
            match arg.as_ref() {
                "--" => break,
                "--detail" => options.detail = true,
                "--format" => {
                    if let Some(value) = args.next() {
                        options.format = Format::parse(&value.to_string_lossy());
                    }
                }
                _ => {
                    if let Some(value) = arg.strip_prefix("--format=") {
                        options.format = Format::parse(value);
                    } else if values.consumes_next(&arg) {
                        args.next();
                    }
                }
            }
        }
        options
    }
}
