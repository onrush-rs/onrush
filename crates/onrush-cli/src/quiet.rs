//! Silencing (and, in tests, capturing) the generators' output.
//!
//! `--dry-run` runs the real generator against a scratch copy of the app and reports
//! what that run changed, so the report cannot drift from the real run. The generator's
//! own progress lines must not reach stdout then (stdout carries only the JSON report).
//! These macros shadow `println!`/`print!` crate-wide: they print as usual unless the
//! current thread is inside [`silenced`]. Tests wrap a run in `capture` to read what
//! it printed.

use std::cell::{Cell, RefCell};
use std::fmt::Arguments;

thread_local! {
    static QUIET: Cell<bool> = const { Cell::new(false) };
    static CAPTURE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Whether progress output is currently suppressed on this thread.
pub fn is_quiet() -> bool {
    QUIET.with(Cell::get)
}

/// Run `f` with progress output suppressed.
pub fn silenced<T>(f: impl FnOnce() -> T) -> T {
    let before = QUIET.with(|q| q.replace(true));
    let out = f();
    QUIET.with(|q| q.set(before));
    out
}

/// What `println!`/`print!` do: drop the text when silenced, collect it when capturing,
/// else write it to stdout.
pub fn write_out(args: Arguments<'_>, newline: bool) {
    if is_quiet() {
        return;
    }
    let captured = CAPTURE.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            use std::fmt::Write;
            let _ = buf.write_fmt(args);
            if newline {
                buf.push('\n');
            }
            true
        } else {
            false
        }
    });
    if !captured {
        if newline {
            std::println!("{args}");
        } else {
            std::print!("{args}");
        }
    }
}

/// Print the `--dry-run` report on stdout.
pub fn emit(text: &str) {
    write_out(format_args!("{text}"), false);
}

/// Run `f` and return what it printed instead of printing it (tests).
#[cfg(test)]
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, String) {
    CAPTURE.with(|c| *c.borrow_mut() = Some(String::new()));
    let out = f();
    let text = CAPTURE.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (out, text)
}

macro_rules! println {
    () => {
        $crate::quiet::write_out(format_args!(""), true)
    };
    ($($arg:tt)*) => {
        $crate::quiet::write_out(format_args!($($arg)*), true)
    };
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::quiet::write_out(format_args!($($arg)*), false)
    };
}
