use std::io::{self, IsTerminal, Read};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::anyhow;
use cli_prompts::{
    DisplayPrompt, prompts::AbortReason, prompts::Confirmation, style::ConfirmationStyle,
};

pub(crate) fn read_password() -> io::Result<String> {
    if io::stdin().is_terminal() {
        return rpassword::prompt_password("password: ");
    }
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf.trim_end_matches(['\r', '\n']).to_owned())
}

/// The passphrase of an archive (`mn export`, `mn import`): asked for on a
/// terminal, twice with `confirm`; otherwise the first line of stdin.
pub(crate) fn read_passphrase(confirm: bool) -> anyhow::Result<String> {
    let passphrase = if io::stdin().is_terminal() {
        let first = rpassword::prompt_password("archive passphrase: ")?;
        if confirm && rpassword::prompt_password("repeat it: ")? != first {
            anyhow::bail!("the passphrases differ");
        }
        first
    } else {
        let mut buf = String::new();
        io::stdin().read_line(&mut buf)?;
        buf.trim_end_matches(['\r', '\n']).to_owned()
    };
    anyhow::ensure!(!passphrase.is_empty(), "refusing an empty passphrase");
    Ok(passphrase)
}

/// A progress line for the person at the terminal, on stderr. Silent when
/// stderr is no terminal, so scripts and logs only get the result.
pub(crate) fn progress(line: std::fmt::Arguments) {
    if io::stderr().is_terminal() {
        eprintln!("{line}");
    }
}

pub(crate) fn read_stdin_to_string() -> io::Result<String> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

/// Read a message body from stdin. A trailing newline (as `echo` adds it) is
/// dropped; on an interactive terminal a hint says how to finish the input.
pub(crate) fn read_message() -> io::Result<String> {
    if io::stdin().is_terminal() {
        eprintln!("Reading the message from stdin; finish with Ctrl-D.");
    }
    let mut buf = read_stdin_to_string()?;
    buf.truncate(buf.trim_end_matches(['\r', '\n']).len());
    Ok(buf)
}

/// Whether `confirm` is waiting for an answer.
static PROMPT_OPEN: AtomicBool = AtomicBool::new(false);

/// Blocks on terminal input; call it from `spawn_blocking` in async code.
pub(crate) fn confirm(question: &str) -> anyhow::Result<bool> {
    PROMPT_OPEN.store(true, Ordering::SeqCst);
    let answer = Confirmation::new(question)
        .default_positive(false)
        .style(ConfirmationStyle::default())
        .display();
    PROMPT_OPEN.store(false, Ordering::SeqCst);
    answer.map_err(|e| match e {
        AbortReason::Interrupt => anyhow!("interrupted by user"),
        AbortReason::Error(e) => anyhow!(e),
    })
}

/// If `confirm` still waits for an answer nobody needs any more, give the
/// terminal back. Its thread cannot be stopped and would keep the runtime
/// from shutting down, so the caller has to exit the process.
pub(crate) fn abandon_prompt() -> bool {
    let open = PROMPT_OPEN.load(Ordering::SeqCst);
    if open {
        let _ = crossterm::terminal::disable_raw_mode();
        eprintln!();
    }
    open
}
