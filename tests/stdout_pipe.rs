//! A reader that stops early (`kpw6 … | head`) closes the pipe under kpw6's stdout. kpw6 must
//! then end quietly, like `cat` killed by SIGPIPE (status 141), not panic or abort.
//!
//! Host only: under qemu-user the armv7 test binary could not exec the armv7 kpw6 without
//! binfmt_misc, which CI runners don't promise.
#![cfg(not(target_arch = "arm"))]

use std::io::Read;
use std::process::{Command, Stdio};

#[test]
fn closed_stdout_pipe_ends_quietly() {
    // Far more than a pipe holds, so kpw6 is still writing when it finds the reader gone.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kpw6"));
    cmd.arg("pinyin").args(std::iter::repeat_n("zhongguo", 20_000));
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take()); // the reader goes away before reading anything
    let mut err = String::new();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    let st = child.wait().unwrap();
    assert!(!err.contains("panicked"), "kpw6 panicked: {err}");
    assert_eq!(st.code(), Some(141), "status {st:?}, stderr: {err}");
}
