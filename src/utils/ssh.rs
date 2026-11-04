use std::path::PathBuf;
use std::process::{Command, Output};

pub struct SshConnection {
    origin: String,
    control_path: PathBuf,
    known_hosts: PathBuf,
}

impl SshConnection {
    pub fn new(origin: &str, state_dir: &std::path::Path, known_hosts: PathBuf) -> Self {
        Self {
            origin: origin.to_string(),
            control_path: state_dir.join("ssh.sock"),
            known_hosts,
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

    /// Opens the shared control connection. The password reaches sshpass through SSHPASS only.
    pub fn establish(&self, password: &str) -> Result<(), String> {
        let out = Command::new("sshpass")
            .env("SSHPASS", password)
            .arg("-e")
            .arg("ssh")
            .args(self.common_opts())
            .args([
                "-o",
                "BatchMode=no",
                "-M",
                "-N",
                "-f",
                "-o",
                "ControlPersist=20m",
                "-o",
                "ServerAliveInterval=30",
            ])
            .arg(&self.origin)
            .output()
            .map_err(|e| format!("failed to start sshpass: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    }

    /// Reopens the control connection if ControlPersist expired, e.g. during a long dump.
    pub fn ensure(&self, password: &str) -> Result<(), String> {
        let alive = Command::new("ssh")
            .args(self.common_opts())
            .args(["-O", "check"])
            .arg(&self.origin)
            .output()
            .is_ok_and(|o| o.status.success());
        if alive {
            Ok(())
        } else {
            self.establish(password)
        }
    }

    /// Runs one command on the Storage Box over the control connection.
    pub fn run(&self, remote_cmd: &str) -> Output {
        Command::new("ssh")
            .args(self.common_opts())
            .args(["-o", "BatchMode=yes"])
            .arg(&self.origin)
            .arg(remote_cmd)
            .output()
            .unwrap_or_else(|e| panic!("failed to run ssh: {e}"))
    }

    /// `-e` value for rsync so uploads reuse the control connection.
    pub fn rsync_shell(&self) -> String {
        format!(
            "ssh -p 23 -T -o Compression=no -o BatchMode=yes -o ControlPath={} -o UserKnownHostsFile={}",
            self.control_path.display(),
            self.known_hosts.display()
        )
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        let _ = Command::new("ssh")
            .args(["-O", "exit", "-o"])
            .arg(format!("ControlPath={}", self.control_path.display()))
            .arg(&self.origin)
            .output();
    }
}
