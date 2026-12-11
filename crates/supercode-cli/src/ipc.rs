//! Unix-domain-socket IPC between the `SuperCode` PTY supervisor (`HubSocket`)
//! and transient agent hook/plugin/mod bridges.

use serde::{Deserialize, Serialize};

/// Environment variable passing the Hub Unix socket path to spawned agents.
pub const SUPERCODE_SOCK_ENV: &str = "SUPERCODE_SOCK";

/// Environment variable passing the `supercode` binary path to spawned agents.
pub const SUPERCODE_BIN_ENV: &str = "SUPERCODE_BIN";

/// Payload sent by an agent hook/plugin/mod to trigger the `SuperCode` switcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRequest {
    pub command: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
}

/// Action returned by the Hub to the blocked hook bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookAction {
    Return,
    Switch,
    Quit,
}

/// JSON line response sent back over the socket to the hook bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookResponse {
    pub action: HookAction,
}

#[cfg(unix)]
mod imp {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::Shutdown;
    use std::os::fd::{AsFd as _, BorrowedFd};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{HookAction, HookRequest, HookResponse, SUPERCODE_SOCK_ENV};

    /// Non-blocking Unix domain socket listener owned by the PTY supervisor.
    pub struct HubSocket {
        listener: UnixListener,
        path: PathBuf,
    }

    /// Pending hook client connection waiting for the user's dashboard decision.
    pub struct PendingHook {
        stream: UnixStream,
    }

    impl HubSocket {
        /// Binds a non-blocking `UnixListener` at `path` with `0600` permissions.
        pub fn bind(path: PathBuf) -> Result<Self, String> {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path)
                .map_err(|e| format!("failed to bind IPC socket {}: {e}", path.display()))?;
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("failed to set IPC socket non-blocking: {e}"))?;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            Ok(Self { listener, path })
        }

        /// Returns the filesystem path of the bound socket.
        #[must_use]
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Borrows the underlying listener file descriptor for `poll(2)`.
        #[must_use]
        pub fn as_fd(&self) -> BorrowedFd<'_> {
            self.listener.as_fd()
        }

        /// Accepts a pending connection if one is ready and parses its `HookRequest`.
        #[must_use]
        pub fn accept_request(&self) -> Option<(HookRequest, PendingHook)> {
            let Ok((stream, _)) = self.listener.accept() else {
                return None;
            };
            if stream.set_nonblocking(false).is_err() {
                return None;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            let read_bytes = reader.read_line(&mut line).ok()?;
            if read_bytes == 0 {
                return None;
            }
            let req = serde_json::from_str::<HookRequest>(line.trim()).ok()?;
            Some((req, PendingHook { stream }))
        }
    }

    impl Drop for HubSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl PendingHook {
        /// Sends the chosen [`HookAction`] back to the hook bridge and closes the write half.
        pub fn reply(mut self, action: HookAction) {
            if let Ok(mut payload) = serde_json::to_string(&HookResponse { action }) {
                payload.push('\n');
                let _ = self.stream.write_all(payload.as_bytes());
                let _ = self.stream.flush();
            }
            let _ = self.stream.shutdown(Shutdown::Write);
        }
    }

    /// Sends a [`HookRequest`] to `sock_path` and blocks until the Hub replies or closes.
    pub fn send_hook_request_to(sock_path: &Path, req: &HookRequest) -> Result<HookAction, String> {
        let mut stream = UnixStream::connect(sock_path)
            .map_err(|e| format!("failed to connect to {}: {e}", sock_path.display()))?;
        let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("failed to write hook request: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("failed to flush hook request: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|e| format!("failed to read hook response: {e}"))?;
        if bytes == 0 || line.trim().is_empty() {
            return Ok(HookAction::Switch);
        }
        let resp: HookResponse = serde_json::from_str(line.trim())
            .map_err(|e| format!("invalid hook response from hub: {e}"))?;
        Ok(resp.action)
    }

    /// Reads `SUPERCODE_SOCK` from the environment and forwards `req` to the Hub.
    pub fn send_hook_request_from_env(req: &HookRequest) -> Result<HookAction, String> {
        let sock = std::env::var_os(SUPERCODE_SOCK_ENV)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{SUPERCODE_SOCK_ENV} is not set"))?;
        send_hook_request_to(Path::new(&sock), req)
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::Path;

    use super::{HookAction, HookRequest};

    /// Stub Hub socket on non-Unix platforms.
    pub struct HubSocket {
        path: std::path::PathBuf,
    }

    /// Stub pending hook on non-Unix platforms.
    pub struct PendingHook;

    impl HubSocket {
        pub fn bind(path: std::path::PathBuf) -> Result<Self, String> {
            Ok(Self { path })
        }

        #[must_use]
        pub fn path(&self) -> &Path {
            &self.path
        }

        #[must_use]
        pub fn accept_request(&self) -> Option<(HookRequest, PendingHook)> {
            None
        }
    }

    impl PendingHook {
        pub fn reply(self, _action: HookAction) {}
    }

    pub fn send_hook_request_to(
        _sock_path: &Path,
        _req: &HookRequest,
    ) -> Result<HookAction, String> {
        Err("Unix domain socket IPC is only supported on Unix platforms".to_string())
    }

    pub fn send_hook_request_from_env(_req: &HookRequest) -> Result<HookAction, String> {
        Err("Unix domain socket IPC is only supported on Unix platforms".to_string())
    }
}

pub use imp::{HubSocket, send_hook_request_from_env, send_hook_request_to};

/// Resolves `SUPERCODE_SOCK` from the environment if present and non-empty.
#[must_use]
pub fn sock_path_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os(SUPERCODE_SOCK_ENV)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_sock_dir() -> Result<PathBuf, String> {
        let dir = std::env::temp_dir().join(format!(
            "sc-ipc-test-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    #[test]
    fn roundtrip_return_and_switch_actions() -> Result<(), String> {
        let dir = temp_sock_dir()?;
        let sock_path = dir.join("hub.sock");
        let hub = HubSocket::bind(sock_path.clone())?;

        for expected in [HookAction::Return, HookAction::Switch] {
            let client_path = sock_path.clone();
            let handle = thread::spawn(move || {
                send_hook_request_to(
                    &client_path,
                    &HookRequest {
                        command: "/x-resume".into(),
                        session_id: Some("ses-123".into()),
                        cwd: Some("/tmp/repo".into()),
                        transcript_path: None,
                    },
                )
            });

            let (req, pending) = loop {
                if let Some(pair) = hub.accept_request() {
                    break pair;
                }
                thread::yield_now();
            };

            assert_eq!(req.command, "/x-resume");
            assert_eq!(req.session_id.as_deref(), Some("ses-123"));
            assert_eq!(req.cwd.as_deref(), Some("/tmp/repo"));

            pending.reply(expected);
            let actual = handle
                .join()
                .map_err(|_| "client thread panicked".to_string())??;
            assert_eq!(actual, expected);
        }

        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn clean_eof_defaults_to_switch_action() -> Result<(), String> {
        let dir = temp_sock_dir()?;
        let sock_path = dir.join("hub.sock");
        let listener =
            std::os::unix::net::UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;

        let client_path = sock_path.clone();
        let handle = thread::spawn(move || {
            send_hook_request_to(
                &client_path,
                &HookRequest {
                    command: "/x-resume".into(),
                    session_id: None,
                    cwd: None,
                    transcript_path: None,
                },
            )
        });

        let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
        let mut reader = std::io::BufReader::new(&stream);
        let mut req_line = String::new();
        let _ =
            std::io::BufRead::read_line(&mut reader, &mut req_line).map_err(|e| e.to_string())?;
        drop(reader);
        drop(stream);
        drop(listener);

        let actual = handle
            .join()
            .map_err(|_| "client thread panicked".to_string())??;
        assert_eq!(actual, HookAction::Switch);

        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn malformed_client_disconnect_returns_none() -> Result<(), String> {
        let dir = temp_sock_dir()?;
        let sock_path = dir.join("hub.sock");
        let hub = HubSocket::bind(sock_path.clone())?;

        let stream = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
        drop(stream);
        thread::yield_now();
        assert!(hub.accept_request().is_none());

        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
