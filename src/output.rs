//! All text that the CLI prints goes through this module.
//!
//! A reader can close its end of a pipe at any time (`verdict runs | head -3`). The macros of the
//! standard library then stop the program with a panic, so `clippy::print_stdout` and
//! `clippy::print_stderr` forbid them in this crate. Use `outln!`,
//! `outp!`, `errln!` and `errp!`.

use std::fmt::Arguments;
use std::io::{self, Write};

fn write(mut to: impl Write, text: Arguments, end: &str) {
    // A closed pipe is not an error: the reader has all that it wants.
    let _ = write!(to, "{text}{end}").and_then(|()| to.flush());
}

pub fn stdout(text: Arguments, end: &str) {
    write(io::stdout().lock(), text, end);
}

pub fn stderr(text: Arguments, end: &str) {
    write(io::stderr().lock(), text, end);
}

/// Prints a line on stdout.
#[macro_export]
macro_rules! outln {
    () => { $crate::output::stdout(format_args!(""), "\n") };
    ($($text:tt)*) => { $crate::output::stdout(format_args!($($text)*), "\n") };
}

/// Prints text on stdout, without the end of a line.
#[macro_export]
macro_rules! outp {
    ($($text:tt)*) => { $crate::output::stdout(format_args!($($text)*), "") };
}

/// Prints a line on stderr.
#[macro_export]
macro_rules! errln {
    () => { $crate::output::stderr(format_args!(""), "\n") };
    ($($text:tt)*) => { $crate::output::stderr(format_args!($($text)*), "\n") };
}

/// Prints text on stderr, without the end of a line.
#[macro_export]
macro_rules! errp {
    ($($text:tt)*) => { $crate::output::stderr(format_args!($($text)*), "") };
}

/// Strip ANSI CSI/OSC escape sequences and raw C0 control chars (preserving `\n`, `\r`, `\t`)
/// so hostile benchmark output cannot manipulate the user's terminal via `verdict logs`.
pub fn strip_terminal_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}
