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

/// Host checks need the rustup toolchain root because `cargo` and `rustc` are
/// shims. Cargo configuration and credentials remain isolated through the check
/// home; only the toolchain location is borrowed from the host.
pub fn check_values(home: &Path) -> Vec<(OsString, OsString)> {
    check_values_with(
        home,
        resolve_rustup_home(std::env::var_os("RUSTUP_HOME"), std::env::var_os("HOME")),
    )
}

/// Worker values add a neutral, credential-free commit identity. The resolved
/// rustup toolchain location is reused here so cargo/rustc shims work without
/// host Git or Cargo configuration.
pub fn worker_values(home: &Path) -> Vec<(OsString, OsString)> {
    worker_values_with(
        home,
        resolve_rustup_home(std::env::var_os("RUSTUP_HOME"), std::env::var_os("HOME")),
    )
}

fn worker_values_with(home: &Path, rustup_home: Option<OsString>) -> Vec<(OsString, OsString)> {
    let mut values = check_values_with(home, rustup_home);
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "Usine Implementer"),
        ("GIT_AUTHOR_EMAIL", "usine@localhost"),
        ("GIT_COMMITTER_NAME", "Usine Implementer"),
        ("GIT_COMMITTER_EMAIL", "usine@localhost"),
    ] {
        values.push((OsString::from(key), OsString::from(value)));
    }
    values
}

fn check_values_with(home: &Path, rustup_home: Option<OsString>) -> Vec<(OsString, OsString)> {
    let mut values = isolated_values(home);
    if let Some(rustup_home) = rustup_home {
        values.push((OsString::from("RUSTUP_HOME"), rustup_home));
    }
    values
}

fn resolve_rustup_home(explicit: Option<OsString>, home: Option<OsString>) -> Option<OsString> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        return Some(explicit);
    }
    let home = home.filter(|value| !value.is_empty())?;
    let candidate = Path::new(&home).join(".rustup");
    candidate.is_dir().then(|| candidate.into_os_string())
}

pub fn apply_check_environment(command: &mut Command, home: &Path) {
    apply_values(command, check_values(home));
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn explicit_rustup_home_wins_over_the_host_default() {
        let directory = tempfile::tempdir().expect("temp directory");
        let home = directory.path().join("home");
        fs::create_dir_all(home.join(".rustup")).expect("default rustup");
        let explicit = directory.path().join("explicit-rustup");
        let resolved = resolve_rustup_home(
            Some(explicit.clone().into_os_string()),
            Some(home.clone().into_os_string()),
        );
        assert_eq!(resolved, Some(explicit.into_os_string()));
    }

    #[test]
    fn existing_host_rustup_under_home_is_mapped_to_checks_only() {
        let directory = tempfile::tempdir().expect("temp directory");
        let home = directory.path().join("host-home");
        let check_home = directory.path().join("check-home");
        fs::create_dir_all(home.join(".rustup")).expect("host rustup");
        fs::create_dir_all(&check_home).expect("check home");
        let rustup_home = resolve_rustup_home(None, Some(home.clone().into_os_string()));
        assert_eq!(
            rustup_home,
            Some(home.join(".rustup").into_os_string()),
            "host .rustup must be found without rustup installed"
        );
        let check_values = check_values_with(&check_home, rustup_home);
        assert!(
            check_values
                .iter()
                .any(|(key, value)| key == "RUSTUP_HOME"
                    && value == home.join(".rustup").as_os_str())
        );
        assert!(!check_values.iter().any(|(key, _)| key == "CARGO_HOME"));
        assert!(
            !isolated_values(&check_home)
                .iter()
                .any(|(key, _)| key == "RUSTUP_HOME")
        );
    }

    #[test]
    fn missing_rustup_home_is_omitted() {
        let directory = tempfile::tempdir().expect("temp directory");
        assert_eq!(
            resolve_rustup_home(None, Some(directory.path().as_os_str().to_owned())),
            None
        );
    }
}
