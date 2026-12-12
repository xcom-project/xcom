//! Reach: the ssh access to a worker that already exists. xcom uses a
//! control socket someone else opened or the ssh agent it finds, and tests
//! each in batch mode. It never creates or stores a credential.

use std::path::{Path, PathBuf};

use crate::ssh::{self, Endpoint, Master};

#[derive(Debug, Clone, PartialEq)]
pub enum Reach {
    /// A live master in the socket directory.
    Master(PathBuf),
    /// A login through the ssh agent worked.
    Agent,
}

/// `DIR/NAME`, the socket the operator opens for a worker.
pub fn socket_for(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

/// How `endpoint` is reached, or the one-line reason it is not. `name` is
/// the worker's name in the socket directory.
pub fn find(name: &str, endpoint: &Endpoint) -> Result<Reach, String> {
    let mut missing = Vec::new();
    match ssh::control_dir_from_env() {
        Some(dir) => match master_at(&socket_for(&dir, name), &endpoint.host) {
            Ok(path) => return Ok(Reach::Master(path)),
            Err(why) => missing.push(why),
        },
        None => missing.push(format!("{} is not set", ssh::CONTROL_DIR_ENV)),
    }
    match agent_login(endpoint) {
        Ok(()) => Ok(Reach::Agent),
        Err(why) => {
            missing.push(why);
            Err(format!("no ssh reach: {}", missing.join("; ")))
        }
    }
}

fn master_at(socket: &Path, host: &str) -> Result<PathBuf, String> {
    if !socket.exists() {
        return Err(format!("no master socket {}", socket.display()));
    }
    Master::require_shared(host, socket)
        .map(|()| socket.to_path_buf())
        .map_err(|_| format!("no master answers on {}", socket.display()))
}

/// The agent is tried only when one is running: without it ssh would fall
/// back to key files, which a worker source is never meant to rely on.
fn agent_login(endpoint: &Endpoint) -> Result<(), String> {
    if std::env::var_os("SSH_AUTH_SOCK").is_none_or(|v| v.is_empty()) {
        return Err("no ssh agent (SSH_AUTH_SOCK is not set)".into());
    }
    ssh::probe_login(endpoint).map_err(|e| format!("the ssh agent does not log in ({e:#})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_is_named_as_the_worker() {
        assert_eq!(
            socket_for(Path::new("/run/xcom-ssh"), "worker"),
            PathBuf::from("/run/xcom-ssh/worker")
        );
    }

    #[test]
    fn a_missing_socket_is_named_in_the_reason() {
        let why = master_at(Path::new("/nonexistent/worker"), "192.0.2.1").unwrap_err();
        assert_eq!(why, "no master socket /nonexistent/worker");
    }
}
