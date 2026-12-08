use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(45);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CLOSE_WAIT: Duration = Duration::from_secs(2);

pub struct SshConnection {
    origin: String,
    control_path: PathBuf,
    stderr_path: PathBuf,
    known_hosts: PathBuf,
    master: Option<Child>,
}

impl SshConnection {
    pub fn new(origin: &str, state_dir: &Path, known_hosts: PathBuf) -> Self {
        Self {
            origin: origin.to_string(),
            control_path: state_dir.join("ssh.sock"),
            stderr_path: state_dir.join("ssh.stderr"),
            known_hosts,
            master: None,
        }
    }

    fn common_opts(&self) -> Vec<String> {
        vec![
            "-p".into(),
            "23".into(),
            "-o".into(),
            format!("ControlPath={}", self.control_path.display()),
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
            "-o".into(),
            format!("UserKnownHostsFile={}", self.known_hosts.display()),
        ]
    }

    pub fn is_alive(&self) -> bool {
        Command::new("ssh")
            .args(self.common_opts())
            .args(["-O", "check"])
            .arg(&self.origin)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn read_stderr(&self, status: Option<ExitStatus>) -> String {
        let stderr = fs::read_to_string(&self.stderr_path)
            .unwrap_or_default()
            .trim()
            .to_string();
        format_establish_error(&stderr, status)
    }

    /// Stops any live control master and removes stale socket/stderr state files.
    pub fn close(&mut self) {
        if self.control_path.exists() {
            let _ = Command::new("ssh")
                .args(["-O", "exit", "-o"])
                .arg(format!("ControlPath={}", self.control_path.display()))
                .arg(&self.origin)
                .output();
        }
        if let Some(mut child) = self.master.take() {
            let deadline = Instant::now() + CLOSE_WAIT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        let _ = fs::remove_file(&self.control_path);
        let _ = fs::remove_file(&self.stderr_path);
    }

    /// Opens the shared control connection without `-f` so `sshpass` never closes its PTY while
    /// the master is still starting (avoiding the fork/`setsid` `SIGHUP` race that leaves a stale
    /// control socket behind). The password reaches `sshpass` through `SSHPASS` only.
    pub fn establish(&mut self, password: &str) -> Result<(), String> {
        self.close();

        let stderr_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.stderr_path)
            .map_err(|e| format!("failed to open {}: {e}", self.stderr_path.display()))?;

        let child = Command::new("sshpass")
            .env("SSHPASS", password)
            .arg("-e")
            .arg("ssh")
            .args(self.common_opts())
            .args([
                "-o",
                "BatchMode=no",
                "-o",
                "ConnectTimeout=30",
                "-M",
                "-N",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
            ])
            .arg(&self.origin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("failed to start sshpass: {e}"))?;

        self.master = Some(child);

        let deadline = Instant::now() + ESTABLISH_TIMEOUT;
        loop {
            if self.is_alive() {
                return Ok(());
            }
            if let Some(child) = self.master.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        self.master = None;
                        let err = self.read_stderr(Some(status));
                        self.close();
                        return Err(err);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.close();
                        return Err(format!("lost track of ssh master: {e}"));
                    }
                }
            }
            if Instant::now() >= deadline {
                let err = self.read_stderr(None);
                self.close();
                return Err(if err.is_empty() {
                    "timed out waiting for SSH control socket".to_string()
                } else {
                    format!("timed out waiting for SSH control socket: {err}")
                });
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Reopens the control connection if the master died (e.g. network drop during a long dump).
    pub fn ensure(&mut self, password: &str) -> Result<(), String> {
        if self.is_alive() {
            Ok(())
        } else {
            self.establish(password)
        }
    }

    /// Runs one command on the Storage Box over the control connection.
    pub fn run(&self, remote_cmd: &str) -> Output {
        Command::new("ssh")
            .args(self.common_opts())
            .args(["-o", "ControlMaster=no", "-o", "BatchMode=yes"])
            .arg(&self.origin)
            .arg(remote_cmd)
            .output()
            .unwrap_or_else(|e| panic!("failed to run ssh: {e}"))
    }

    /// `-e` value for rsync so uploads reuse the control connection.
    pub fn rsync_shell(&self) -> String {
        format!(
            "ssh -p 23 -T -o Compression=no -o ControlMaster=no -o BatchMode=yes -o ControlPath={} -o UserKnownHostsFile={}",
            self.control_path.display(),
            self.known_hosts.display()
        )
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn control_path(&self) -> &Path {
        &self.control_path
    }

    pub fn stderr_path(&self) -> &Path {
        &self.stderr_path
    }

    pub fn master_pid(&self) -> Option<u32> {
        self.master.as_ref().map(Child::id)
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        self.close();
    }
}

fn format_establish_error(stderr: &str, status: Option<ExitStatus>) -> String {
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    match status.and_then(|s| s.code()) {
        Some(5) => "sshpass exited with code 5 (invalid password / authentication failed)".into(),
        Some(code) => format!("sshpass exited with code {code}"),
        None => status
            .map(|s| format!("sshpass terminated ({s})"))
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn prefers_stderr_when_present() {
        let status = ExitStatus::from_raw(5 << 8);
        assert_eq!(
            format_establish_error("Permission denied", Some(status)),
            "Permission denied"
        );
    }

    #[test]
    fn explains_sshpass_auth_exit_code_when_stderr_empty() {
        let status = ExitStatus::from_raw(5 << 8);
        assert!(format_establish_error("", Some(status)).contains("code 5"));
    }

    #[test]
    fn close_removes_stale_socket_and_stderr() {
        let dir = std::env::temp_dir().join(format!("rust_backup_ssh_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ssh.sock");
        let stderr = dir.join("ssh.stderr");
        fs::write(&sock, b"").unwrap();
        fs::write(&stderr, b"stale").unwrap();

        let mut conn = SshConnection::new("user@example.invalid", &dir, dir.join("known_hosts"));
        conn.close();

        assert!(!sock.exists());
        assert!(!stderr.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
