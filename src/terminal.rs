use std::fs::File;
use std::io::{self, IsTerminal, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, anyhow};
use cli_prompts::{
    DisplayPrompt, prompts::AbortReason, prompts::Confirmation, style::ConfirmationStyle,
};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};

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

/// While `confirm` waits for an answer: the terminal and its state before the
/// prompt switched it to raw mode.
static OPEN_PROMPT: Mutex<Option<(OwnedFd, Termios)>> = Mutex::new(None);

fn set_open_prompt(prompt: Option<(OwnedFd, Termios)>) -> Option<(OwnedFd, Termios)> {
    let mut open = OPEN_PROMPT.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::replace(&mut *open, prompt)
}

/// The terminal a prompt reads from, and its state.
fn terminal_state() -> io::Result<(OwnedFd, Termios)> {
    let stdin = io::stdin();
    let terminal = if stdin.is_terminal() {
        stdin.as_fd().try_clone_to_owned()?
    } else {
        File::open("/dev/tty")?.into()
    };
    let state = tcgetattr(&terminal)?;
    Ok((terminal, state))
}

/// Blocks on terminal input; call it from `spawn_blocking` in async code.
/// Asks one question at a time: two would compete for the input, and the
/// second would take the first one's raw mode for the terminal's own state.
pub(crate) fn confirm(question: &str) -> anyhow::Result<bool> {
    static ASKING: Mutex<()> = Mutex::new(());
    let _asking = ASKING.lock().unwrap_or_else(PoisonError::into_inner);
    set_open_prompt(Some(terminal_state().context("no terminal to ask on")?));
    let answer = Confirmation::new(question)
        .default_positive(false)
        .style(ConfirmationStyle::default())
        .display();
    set_open_prompt(None);
    answer.map_err(|e| match e {
        AbortReason::Interrupt => anyhow!("interrupted by user"),
        AbortReason::Error(e) => anyhow!(e),
    })
}

/// If `confirm` still waits for an answer nobody needs any more, give the
/// terminal back. Its thread cannot be stopped and would keep the runtime
/// from shutting down, so the caller has to exit the process.
pub(crate) fn abandon_prompt() -> bool {
    let Some((terminal, state)) = set_open_prompt(None) else {
        return false;
    };
    let _ = tcsetattr(&terminal, OptionalActions::Now, &state);
    eprintln!();
    true
}
