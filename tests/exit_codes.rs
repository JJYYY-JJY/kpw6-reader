//! Scripts (and dist/kpw6-run.sh) go by kpw6's exit status, so a mistake or a failure must
//! not end in 0: help asked for is 0, an unknown command is not, and a command that could not
//! do its job says so in its status.
//!
//! Host only, like stdout_pipe.rs: the armv7 test binary cannot exec the armv7 kpw6 under
//! qemu-user without binfmt_misc.
#![cfg(not(target_arch = "arm"))]

use std::path::PathBuf;
use std::process::{Command, Output};

fn kpw6(dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kpw6")).args(args).env("KPW6_PICA_DIR", dir).output().unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn mistakes_and_failures_do_not_end_in_success() {
    let dir = std::env::temp_dir().join(format!("kpw6-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Help, asked for: 0.
    for args in [&[][..], &["help"], &["pica"], &["pica", "help"]] {
        let o = kpw6(&dir, args);
        assert_eq!(o.status.code(), Some(0), "kpw6 {args:?}: {}", text(&o));
    }
    // A command that does not exist: help, and not 0.
    for args in [&["shwo"][..], &["pica", "serch"]] {
        let o = kpw6(&dir, args);
        assert_ne!(o.status.code(), Some(0), "kpw6 {args:?}: {}", text(&o));
        assert!(text(&o).contains(args[args.len() - 1]), "kpw6 {args:?} names the command: {}", text(&o));
    }
    // jpeginfo on a file that is not there or not a JPEG: said per file, and not 0.
    let good = dir.join("x.txt");
    std::fs::write(&good, b"not a jpeg").unwrap();
    let o = kpw6(&dir, &["jpeginfo", good.to_str().unwrap(), "/nonexistent/a.jpg"]);
    assert_ne!(o.status.code(), Some(0), "{}", text(&o));
    assert!(text(&o).contains("/nonexistent/a.jpg"), "{}", text(&o));
    // logout that could not remove the token does not say it did.
    std::fs::create_dir_all(dir.join("token").join("x")).unwrap();
    let o = kpw6(&dir, &["pica", "logout"]);
    assert_ne!(o.status.code(), Some(0), "{}", text(&o));
    assert!(!text(&o).contains("已删除令牌"), "{}", text(&o));
    // With no token at all there is nothing to remove: fine.
    std::fs::remove_dir_all(dir.join("token")).unwrap();
    let o = kpw6(&dir, &["pica", "logout"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let _ = std::fs::remove_dir_all(&dir);
}
