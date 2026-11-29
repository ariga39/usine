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
    forward_if_set(&mut environment, "CODEX_HOME");
    forward_if_set(&mut environment, "RUSTUP_HOME");
    forward_if_set(&mut environment, "CARGO_HOME");
    forward_isolated_home(&mut environment, "CODEX_HOME", ".codex");
    forward_isolated_home(&mut environment, "RUSTUP_HOME", ".rustup");
    environment
}

pub fn check_environment(isolation: &Isolation) -> Vec<(OsString, OsString)> {
    let mut environment = base_environment(isolation);
    forward_if_set(&mut environment, "RUSTUP_HOME");
    forward_if_set(&mut environment, "CARGO_HOME");
    forward_isolated_home(&mut environment, "RUSTUP_HOME", ".rustup");
    environment
}

fn forward_if_set(environment: &mut Vec<(OsString, OsString)>, key: &str) {
    if let Some(value) = env::var_os(key) {
        environment.push((OsString::from(key), value));
    }
}

fn forward_isolated_home(environment: &mut Vec<(OsString, OsString)>, key: &str, directory: &str) {
    if env::var_os(key).is_some() {
        return;
    }
    if let Some(home) = env::var_os("HOME") {
        let path = PathBuf::from(home).join(directory);
        if path.is_dir() {
            environment.push((OsString::from(key), path.into_os_string()));
        }
    }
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
