//! the daemon-side terminal: a shell on the host the daemon runs on, behind a pty.
//!
//! the daemon owns the pty and the process; the client owns the screen. what crosses the
//! wire is the raw byte stream the shell writes and the bytes the operator types back, so
//! the terminal the client draws is a parse of the same stream a local terminal would see:
//! no second protocol, no server-side rendering, and nothing that depends on what the client
//! is able to draw.
//!
//! output is pushed only to the connection that opened the terminal. a terminal is the
//! operator's own shell, not part of the session's log: nothing about it is persisted, and
//! it ends when its connection does.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use sa_proto::error::{code, RpcError};
use serde_json::{json, Value};

use crate::manager::Manager;

/// why a terminal request failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TermError {
    /// the pty could not be opened or written to.
    #[error("terminal: {0}")]
    Io(String),
    /// no terminal with that id.
    #[error("no terminal with that id: {0}")]
    Unknown(String),
}

impl TermError {
    /// the rpc error this failure is reported as.
    #[must_use]
    pub fn into_rpc(self) -> RpcError {
        match self {
            Self::Unknown(id) => RpcError::new(
                code::INVALID_PARAMS,
                format!("no terminal with that id: {id}"),
            ),
            Self::Io(message) => RpcError::new(code::INTERNAL_ERROR, message),
        }
    }
}

/// the terminals open on this daemon, keyed by id.
///
/// one hub per daemon: a terminal belongs to the connection that opened it, so two clients
/// never share one shell, and a connection that goes away takes its terminals with it.
pub struct Hub {
    manager: Arc<Manager>,
    terms: Arc<Mutex<HashMap<String, Arc<Terminal>>>>,
    next: AtomicU64,
}

struct Terminal {
    /// the pty's write end: what the operator types goes here.
    writer: Mutex<Box<dyn Write + Send>>,
    /// the master side, kept for resize.
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// a handle that stops the shell without waiting on it.
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// the connection that opened it.
    owner: u64,
}

impl Hub {
    /// a hub that pushes terminal output through `manager` to the connection that owns it.
    #[must_use]
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            manager,
            terms: Arc::new(Mutex::new(HashMap::new())),
            next: AtomicU64::new(0),
        }
    }

    /// opens a terminal running a shell in `cwd`, sized `cols` by `rows`, and returns its
    /// id. output arrives as `term.output` notifications on the connection `conn`.
    pub fn open(
        &self,
        conn: u64,
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<String, TermError> {
        let size = PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|err| TermError::Io(err.to_string()))?;

        let env = self
            .manager
            .key_env_for(std::path::Path::new(cwd.unwrap_or_default()));
        let cmd = shell_command(self.manager.shell(), cwd, &env);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| TermError::Io(err.to_string()))?;
        // the slave fd must not stay open in this process, or the master never reads end
        // of file and the shell looks alive after it has exited.
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| TermError::Io(err.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|err| TermError::Io(err.to_string()))?;
        let killer = child.clone_killer();

        let id = format!(
            "term-{}",
            self.next.fetch_add(1, Ordering::Relaxed).saturating_add(1)
        );
        let terminal = Arc::new(Terminal {
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            owner: conn,
        });
        if let Ok(mut terms) = self.terms.lock() {
            terms.insert(id.clone(), terminal);
        }

        // one thread per terminal, blocking on the pty. what it reads goes straight to the
        // connection as it arrives: a terminal that batched its output would feel stuck.
        let manager = Arc::clone(&self.manager);
        let stream_id = id.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = base64::engine::general_purpose::STANDARD
                            .encode(buf.get(..n).unwrap_or_default());
                        manager.notify(
                            conn,
                            "term.output",
                            &json!({"term_id": stream_id, "data": data}),
                        );
                    }
                }
            }
            // end of file is the shell's exit: the code is what the client shows. the id
            // is forgotten when the client closes it or its connection ends.
            let code = child.wait().ok().map(|status| status.exit_code());
            manager.notify(
                conn,
                "term.exited",
                &json!({"term_id": stream_id, "code": code}),
            );
        });

        Ok(id)
    }

    /// sends the operator's keystrokes to the terminal's shell.
    pub fn input(&self, id: &str, data: &[u8]) -> Result<(), TermError> {
        let terminal = self.terminal(id)?;
        let Ok(mut writer) = terminal.writer.lock() else {
            return Err(TermError::Io("terminal writer is poisoned".to_owned()));
        };
        writer
            .write_all(data)
            .and_then(|()| writer.flush())
            .map_err(|err| TermError::Io(err.to_string()))
    }

    /// tells the terminal's shell the screen it has to draw on.
    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), TermError> {
        let terminal = self.terminal(id)?;
        let Ok(master) = terminal.master.lock() else {
            return Err(TermError::Io("terminal master is poisoned".to_owned()));
        };
        master
            .resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| TermError::Io(err.to_string()))
    }

    /// stops a terminal's shell and forgets it.
    pub fn close(&self, id: &str) -> Result<(), TermError> {
        let terminal = self.terminal(id)?;
        if let Ok(mut killer) = terminal.killer.lock() {
            drop(killer.kill());
        }
        if let Ok(mut terms) = self.terms.lock() {
            terms.remove(id);
        }
        Ok(())
    }

    /// stops every terminal a connection opened. a terminal is the operator's shell, so it
    /// does not outlive the connection that was typing into it.
    pub fn close_owned(&self, conn: u64) {
        let owned: Vec<String> = {
            let Ok(mut terms) = self.terms.lock() else {
                return;
            };
            let ids: Vec<String> = terms
                .iter()
                .filter(|(_, term)| term.owner == conn)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                if let Some(term) = terms.remove(id) {
                    if let Ok(mut killer) = term.killer.lock() {
                        drop(killer.kill());
                    }
                }
            }
            ids
        };
        tracing::debug!(conn, closed = owned.len(), "connection's terminals stopped");
    }

    fn terminal(&self, id: &str) -> Result<Arc<Terminal>, TermError> {
        self.terms
            .lock()
            .ok()
            .and_then(|terms| terms.get(id).cloned())
            .ok_or_else(|| TermError::Unknown(id.to_owned()))
    }
}

/// what the terminal's shell is started with.
///
/// the daemon's environment is the one its unit set, which is deliberately narrow, and it
/// carries the guards that say the login files have already been sourced. the operator's own
/// shell must build its own: the guards are dropped, or a nixos shell keeps the daemon's path
/// and everything in the user's profile (`zoxide`, `direnv`) is missing.
fn shell_command(shell: &str, cwd: Option<&str>, env: &[(String, String)]) -> CommandBuilder {
    let shell = if shell.trim().is_empty() {
        "/bin/sh"
    } else {
        shell.trim()
    };
    let mut cmd = CommandBuilder::new(shell);
    cmd.env("TERM", "xterm-256color");
    for (name, value) in env {
        cmd.env(name, value);
    }
    for guard in SHELL_SETUP_GUARDS {
        cmd.env_remove(guard);
    }
    if let Some(dir) = cwd.filter(|dir| !dir.is_empty()) {
        cmd.cwd(dir);
    }
    cmd
}

/// the variables that say the shell's startup files have already been sourced. they are
/// true of the daemon, which started from a session that sourced them, and false of a shell
/// the operator is about to type into.
const SHELL_SETUP_GUARDS: &[&str] = &[
    "__ETC_PROFILE_DONE",
    "__ETC_PROFILE_SOURCED",
    "__ETC_ZSHENV_SOURCED",
    "__HM_SESS_VARS_SOURCED",
    "__HM_ZSH_SESS_VARS_SOURCED",
    "__NIXOS_SET_ENVIRONMENT_DONE",
];

/// the params every terminal method names its terminal with.
pub fn term_id(params: &Value) -> Result<String, RpcError> {
    params
        .get("term_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "term_id required"))
}

/// a size from the params: missing or zero becomes the default 80x24.
pub fn size(params: &Value) -> (u16, u16) {
    let cols = params.get("cols").and_then(Value::as_u64).unwrap_or(80);
    let rows = params.get("rows").and_then(Value::as_u64).unwrap_or(24);
    (
        u16::try_from(cols).unwrap_or(80).max(1),
        u16::try_from(rows).unwrap_or(24).max(1),
    )
}

/// decodes the base64 payload every data-carrying method sends.
pub fn decode(data: &str) -> Result<Vec<u8>, RpcError> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|err| RpcError::new(code::INVALID_PARAMS, format!("bad data: {err}")))
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    /// the daemon runs with the guard set, because the session it started from sourced its
    /// login files. the operator's shell must not inherit that claim.
    ///
    /// the guard only matters when it is inherited, and `std::env::set_var` is disallowed in
    /// this workspace, so the check runs in a child of this test that has it set.
    #[test]
    fn the_shell_is_not_told_its_startup_files_are_already_sourced() {
        if std::env::var("SA_TERM_GUARD_PROBE").is_ok() {
            let cmd = shell_command("/bin/sh", None, &[]);
            for guard in SHELL_SETUP_GUARDS {
                assert!(
                    cmd.get_env(guard).is_none(),
                    "the shell was handed the daemon's sourced guard {guard}"
                );
            }
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "term::tests::the_shell_is_not_told_its_startup_files_are_already_sourced",
                "--exact",
            ])
            .env("SA_TERM_GUARD_PROBE", "1")
            .env("__NIXOS_SET_ENVIRONMENT_DONE", "1")
            .status()
            .expect("re-run this test with the guard set");
        assert!(status.success(), "the guarded shell leaked its guard");
    }
}
