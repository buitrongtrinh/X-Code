//! Direct native process launcher (`--direct` fallback outside PTY supervisor).

use std::path::Path;
use std::process::Command;

use supercode_core::WrittenSession;

use crate::pty::LaunchSpec;

/// Directly launches `spec` in its recorded working directory without PTY wrapping.
pub fn launch_spec_direct(spec: &LaunchSpec) -> Result<(), String> {
    exec_binary(&spec.bin, &spec.args, spec.cwd.as_deref())
}

/// Launches a written native session directly via `execvp` (for `--direct` mode).
#[allow(dead_code)]
pub fn launch_written_session(written: &WrittenSession) -> Result<(), String> {
    let (bin, args) = &written.resume_cmd;
    let cwd = written
        .cwd
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(Path::new);
    exec_binary(bin, args, cwd)
}

fn exec_binary(bin: &str, args: &[String], cwd: Option<&Path>) -> Result<(), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);

    if let Some(dir) = cwd.filter(|p| p.is_dir()) {
        cmd.current_dir(dir);
    }

    let display = if args.is_empty() {
        bin.to_string()
    } else {
        format!("{bin} {}", args.join(" "))
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(format!(
            "failed to exec `{display}`: {err} (is `{bin}` installed and on PATH?)"
        ))
    }

    #[cfg(not(unix))]
    {
        let status = cmd.status().map_err(|err| {
            format!("failed to spawn `{display}`: {err} (is `{bin}` installed and on PATH?)")
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("`{display}` exited with status {status}"))
        }
    }
}
