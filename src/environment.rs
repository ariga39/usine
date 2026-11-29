//! The credential-free environment shared by Implementer terminals and host
//! checks.
//!
//! Only portable host values cross this boundary. Forge tokens, SSH agents,
//! Git credential helpers, and provider runtime secrets are deliberately not
//! copied; provider authentication that the native CLI owns stays in its own
//! home-directory configuration.

use std::ffi::{OsStr, OsString};
use std::process::Command;

const PORTABLE_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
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

/// Host values allowed to reach an Implementer terminal or a host check.
pub fn credential_free_values() -> Vec<(OsString, OsString)> {
    let mut values = Vec::new();
    for key in PORTABLE_KEYS {
        if let Some(value) = std::env::var_os(key) {
            values.push((OsString::from(key), value));
        }
    }
    for (key, value) in CREDENTIAL_FREE_GIT {
        values.push((OsString::from(key), OsString::from(value)));
    }
    values
}

/// Apply the same whitelist to a host process that Usine starts directly.
pub fn apply_credential_free(command: &mut Command) {
    command.env_clear();
    for (key, value) in credential_free_values() {
        command.env(key, value);
    }
}

/// The `env -i KEY=VALUE ...` prefix used for a program started by `hc`.
pub fn env_command_arguments() -> Vec<OsString> {
    let mut arguments = vec![OsString::from("-i")];
    for (key, value) in credential_free_values() {
        let mut assignment = key;
        assignment.push(OsStr::new("="));
        assignment.push(value);
        arguments.push(assignment);
    }
    arguments
}
