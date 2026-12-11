use std::{env, io, path::PathBuf};

pub const ADMIN_SOCKET: &str = "/run/jobqd/admin.sock";

pub fn socket_path() -> PathBuf {
    env::var_os("JOBQ_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/run/jobq/control.sock".into())
}

pub fn error(s: impl Into<String>) -> io::Error {
    io::Error::other(s.into())
}

pub fn valid_role(role: &str) -> bool {
    (1..=64).contains(&role.len())
        && role
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
}
