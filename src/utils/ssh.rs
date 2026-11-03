use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub struct SshConnection {
    control_path: PathBuf,
}

impl SshConnection {
    pub fn new(ssh_origin: &str) -> Self {
        let control_dir = PathBuf::from("/tmp/ssh-control");
        fs::create_dir_all(&control_dir).ok();
        let control_path = control_dir.join(format!("backup-{}", ssh_origin.replace('@', "-")));

        Self { control_path }
    }

    pub fn establish(&self, ssh_origin: &str, password: &str) -> bool {
        // Use environment variable to avoid shell escaping issues
        let status = Command::new("sshpass")
            .env("SSHPASS", password)
            .args([
                "-e", // read password from SSHPASS env var
                "ssh",
                "-p",
                "23",
                "-M",
                "-N",
                "-f",
                "-o",
                &format!("ControlPath={}", self.control_path.display()),
                "-o",
                "ControlPersist=10m",
                "-o",
                "StrictHostKeyChecking=no", // for automated use
                "-o",
                "UserKnownHostsFile=/dev/null", // for automated use
                ssh_origin,
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        // Give it a moment to establish
        std::thread::sleep(std::time::Duration::from_secs(1));
        status
    }

    pub fn get_control_path(&self) -> String {
        self.control_path.to_string_lossy().to_string()
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        // Clean up the control socket
        Command::new("ssh")
            .args([
                "-O",
                "exit",
                "-o",
                &format!("ControlPath={}", self.control_path.display()),
            ])
            .output()
            .ok();
    }
}
