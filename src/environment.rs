//! Environment boundaries for host Git, Implementer terminals, and host checks.
//!
//! Host Git commands run with the host account but disable global Git
//! configuration and terminal prompts. Implementers and host checks instead
//! receive an isolated home and XDG roots, so ordinary credential discovery
//! through `$HOME` or `$XDG_CONFIG_HOME` sees no host account files. Forge
//! tokens, SSH agents, Git credential helpers, and host chat/provider
//! configuration are never copied into either environment.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::error::{Error, Result};

const PORTABLE_KEYS: &[&str] = &[
    "PATH", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "TMP",
    "TEMP",
];

const HOST_GIT_KEYS: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "RUSTUP_HOME",
    "CARGO_HOME",
];

const CREDENTIAL_FREE_GIT: &[(&str, &str)] = &[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// Host values for narrow host Git commands. Worker and check environments do
/// not use this set.
pub fn host_git_values() -> Vec<(OsString, OsString)> {
    let mut values = Vec::new();
    for key in PORTABLE_KEYS.iter().chain(HOST_GIT_KEYS) {
        if let Some(value) = std::env::var_os(key) {
            values.push((OsString::from(key), value));
        }
    }
    for (key, value) in CREDENTIAL_FREE_GIT {
        values.push((OsString::from(key), OsString::from(value)));
    }
    values
}

pub fn apply_host_git(command: &mut Command) {
    apply_values(command, host_git_values());
}

fn apply_values(command: &mut Command, values: Vec<(OsString, OsString)>) {
    command.env_clear();
    for (key, value) in values {
        command.env(key, value);
    }
}

/// Create an empty home with isolated XDG roots.
pub fn prepare_isolated_home(home: &Path) -> Result<()> {
    for directory in [
        home.to_path_buf(),
        home.join(".config"),
        home.join(".cache"),
        home.join(".local").join("share"),
        home.join(".local").join("state"),
    ] {
        fs::create_dir_all(&directory).map_err(|source| Error::Io {
            action: "create isolated home",
            path: directory,
            source,
        })?;
    }
    Ok(())
}

/// The environment for an Implementer terminal or a host check.
pub fn isolated_values(home: &Path) -> Vec<(OsString, OsString)> {
    let mut values = Vec::new();
    for key in PORTABLE_KEYS {
        if let Some(value) = std::env::var_os(key) {
            values.push((OsString::from(key), value));
        }
    }
    values.push((OsString::from("HOME"), home.as_os_str().to_owned()));
    for (key, relative) in [
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
    ] {
        values.push((
            OsString::from(key),
            home.join(relative).as_os_str().to_owned(),
        ));
    }
    for (key, value) in CREDENTIAL_FREE_GIT {
        values.push((OsString::from(key), OsString::from(value)));
    }
    values
}

pub fn apply_isolated(command: &mut Command, home: &Path) {
    apply_values(command, isolated_values(home));
}

/// The `env -i KEY=VALUE ...` prefix used for a program started by `hc`.
pub fn env_command_arguments(values: &[(OsString, OsString)]) -> Vec<OsString> {
    let mut arguments = vec![OsString::from("-i")];
    for (key, value) in values {
        let mut assignment = key.clone();
        assignment.push(OsStr::new("="));
        assignment.push(value);
        arguments.push(assignment);
    }
    arguments
}
