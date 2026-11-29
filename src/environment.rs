use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Result;

pub struct Isolation {
    pub home: PathBuf,
    pub temporary: PathBuf,
}

impl Isolation {
    pub fn prepare(root: &Path) -> Result<Self> {
        let home = root.join("home");
        let temporary = root.join("tmp");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&temporary)?;
        Ok(Self { home, temporary })
    }
}

pub fn worker_environment(isolation: &Isolation) -> Vec<(OsString, OsString)> {
    let mut environment = base_environment(isolation);
    for key in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "CODEX_HOME",
        "RUSTUP_HOME",
        "CARGO_HOME",
    ] {
        if let Some(value) = env::var_os(key) {
            environment.push((OsString::from(key), value));
        }
    }
    if env::var_os("CODEX_HOME").is_none() {
        if let Some(home) = env::var_os("HOME") {
            let codex_home = PathBuf::from(home).join(".codex");
            if codex_home.is_dir() {
                environment.push((OsString::from("CODEX_HOME"), codex_home.into_os_string()));
            }
        }
    }
    environment
}

pub fn check_environment(isolation: &Isolation) -> Vec<(OsString, OsString)> {
    let mut environment = base_environment(isolation);
    for key in ["RUSTUP_HOME", "CARGO_HOME"] {
        if let Some(value) = env::var_os(key) {
            environment.push((OsString::from(key), value));
        }
    }
    environment
}

fn base_environment(isolation: &Isolation) -> Vec<(OsString, OsString)> {
    let path = env::var_os("PATH")
        .unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"));
    let mut environment = vec![
        (OsString::from("PATH"), path),
        (
            OsString::from("HOME"),
            isolation.home.clone().into_os_string(),
        ),
        (
            OsString::from("TMPDIR"),
            isolation.temporary.clone().into_os_string(),
        ),
        (OsString::from("TERM"), OsString::from("xterm-256color")),
        (OsString::from("USER"), OsString::from("usine")),
        (OsString::from("LOGNAME"), OsString::from("usine")),
        (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        (
            OsString::from("GIT_CONFIG_GLOBAL"),
            OsString::from("/dev/null"),
        ),
        (OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")),
        (
            OsString::from("GIT_ASKPASS"),
            OsString::from("/usr/bin/false"),
        ),
        (
            OsString::from("SSH_ASKPASS"),
            OsString::from("/usr/bin/false"),
        ),
        (
            OsString::from("GIT_SSH_COMMAND"),
            OsString::from("/usr/bin/false"),
        ),
        (
            OsString::from("GIT_AUTHOR_NAME"),
            OsString::from("Usine Worker"),
        ),
        (
            OsString::from("GIT_AUTHOR_EMAIL"),
            OsString::from("worker@usine.invalid"),
        ),
        (
            OsString::from("GIT_COMMITTER_NAME"),
            OsString::from("Usine Worker"),
        ),
        (
            OsString::from("GIT_COMMITTER_EMAIL"),
            OsString::from("worker@usine.invalid"),
        ),
    ];
    for key in ["LANG", "LC_ALL"] {
        if let Some(value) = env::var_os(key) {
            environment.push((OsString::from(key), value));
        }
    }
    environment
}
