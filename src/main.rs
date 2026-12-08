mod utils;

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::Instant;
use utils::ssh::SshConnection;
use utils::{
    dir_size_bytes, elapsed_time, generate_filename, human_bytes, names_beyond_keep,
    parse_backup_name, remove_id_index, send_webhook_message, truncate_for_webhook,
    write_sha256_manifest,
};
use webhook::client::WebhookClient;

struct Config {
    mongodb_uri: String,
    db_name: String,
    base_dir: PathBuf,
    local_keep: usize,
    remote_root: String,
    remote_keep: usize,
    ssh_origin: String,
    ssh_password: String,
    known_hosts: PathBuf,
    state_dir: PathBuf,
    webhook_url: Option<String>,
    parallel_collections: usize,
}

fn required(name: &str) -> String {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            eprintln!("{name} must be set");
            std::process::exit(1)
        })
}

fn optional(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn number(name: &str, default: usize) -> usize {
    optional(name, &default.to_string())
        .parse()
        .unwrap_or_else(|_| {
            eprintln!("{name} must be a number");
            std::process::exit(1)
        })
}

fn safe_name(name: &str, value: String) -> String {
    let ok = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        eprintln!("{name} may only contain letters, digits, '-' and '_'");
        std::process::exit(1);
    }
    value
}

impl Config {
    fn from_env() -> Self {
        let mongodb_uri = required("MONGODB_URI");
        if mongodb_uri.contains(['"', '\n', '\r']) {
            eprintln!("MONGODB_URI must not contain quotes or newlines");
            std::process::exit(1);
        }
        let state_dir = PathBuf::from(optional("STATE_DIR", "/run/rust_backup"));
        Self {
            mongodb_uri,
            db_name: safe_name("DB_NAME", optional("DB_NAME", "Sofi")),
            base_dir: PathBuf::from(optional("BACKUP_BASE_DIR", "/home/backup")),
            local_keep: number("LOCAL_KEEP", 3).max(1),
            remote_root: safe_name("REMOTE_ROOT", optional("REMOTE_ROOT", "rustBackup")),
            remote_keep: number("REMOTE_KEEP", 6).max(1),
            ssh_origin: required("SSH_ORIGIN"),
            ssh_password: required("SSH_PASSWORD"),
            known_hosts: PathBuf::from(optional(
                "SSH_KNOWN_HOSTS",
                "/var/lib/rust_backup/known_hosts",
            )),
            webhook_url: env::var("BACKUP_WEBHOOK_URL")
                .ok()
                .filter(|v| !v.is_empty()),
            parallel_collections: number("PARALLEL_COLLECTIONS", 10).max(1),
            state_dir,
        }
    }
}

struct Cleanup {
    lock: PathBuf,
    dump_config: PathBuf,
    ssh_origin: String,
    ssh_control_path: PathBuf,
    ssh_stderr: PathBuf,
    ssh_master_pid: AtomicI32,
    mongodump_pgid: AtomicI32,
}

static CLEANUP: OnceLock<Cleanup> = OnceLock::new();

fn process_matches(pid: u32, needle: &str) -> bool {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmd| String::from_utf8_lossy(&cmd).contains(needle))
        .unwrap_or(false)
}

fn sync_ssh_pid(ssh: &SshConnection) {
    if let Some(c) = CLEANUP.get() {
        c.ssh_master_pid
            .store(ssh.master_pid().unwrap_or(0) as i32, Ordering::SeqCst);
    }
}

fn cleanup() {
    let Some(c) = CLEANUP.get() else { return };
    let pgid = c.mongodump_pgid.swap(0, Ordering::SeqCst);
    if pgid > 0 {
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{pgid}")])
            .output();
    }
    if c.ssh_control_path.exists() {
        let _ = Command::new("ssh")
            .args(["-O", "exit", "-o"])
            .arg(format!("ControlPath={}", c.ssh_control_path.display()))
            .arg(&c.ssh_origin)
            .output();
    }
    let ssh_pid = c.ssh_master_pid.swap(0, Ordering::SeqCst);
    if ssh_pid > 0 && process_matches(ssh_pid as u32, "sshpass") {
        let _ = Command::new("kill")
            .args(["-TERM", &ssh_pid.to_string()])
            .output();
    }
    let _ = fs::remove_file(&c.ssh_control_path);
    let _ = fs::remove_file(&c.ssh_stderr);
    let _ = fs::remove_file(&c.dump_config);
    let _ = fs::remove_file(&c.lock);
}

async fn fail(client: Option<&WebhookClient>, msg: &str, code: i32) -> ! {
    send_webhook_message(
        client,
        &format!("🚨 **BACKUP FAILED** 🚨\n@everyone\n\n{msg}"),
    )
    .await;
    cleanup();
    std::process::exit(code)
}

fn prepare_state_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn process_alive(pid: u32) -> bool {
    process_matches(pid, "rust_backup")
}

/// Returns false when another live backup already holds the lock.
fn acquire_lock(lock: &Path) -> bool {
    for _ in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(lock)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let holder = fs::read_to_string(lock)
                    .ok()
                    .and_then(|s| s.trim().parse().ok());
                if holder.is_some_and(process_alive) {
                    return false;
                }
                let _ = fs::remove_file(lock);
            }
            Err(e) => {
                eprintln!("cannot create lock {}: {e}", lock.display());
                std::process::exit(1);
            }
        }
    }
    false
}

fn write_dump_config(path: &Path, uri: &str) -> std::io::Result<()> {
    let _ = fs::remove_file(path);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    writeln!(f, "uri: \"{uri}\"")
}

fn newest_backup_size(zips: &Path) -> Option<u64> {
    let newest = fs::read_dir(zips)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            parse_backup_name(&name).map(|ts| (ts, e.path()))
        })
        .max_by_key(|(ts, _)| *ts)?;
    Some(dir_size_bytes(&newest.1)).filter(|s| *s > 0)
}

async fn remote(
    client: Option<&WebhookClient>,
    ssh: &SshConnection,
    cmd: &str,
    label: &str,
) -> String {
    let out = ssh.run(cmd);
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        fail(
            client,
            &format!("`{label}` failed:\n{}", truncate_for_webhook(&err, 1800)),
            5,
        )
        .await;
    }
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[tokio::main]
async fn main() {
    let cfg = Config::from_env();
    let webhook = cfg.webhook_url.as_deref().map(WebhookClient::new);
    let client = webhook.as_ref();
    let instant = Instant::now();

    let known_hosts_dir = cfg.known_hosts.parent().unwrap_or(Path::new("/"));
    for dir in [cfg.state_dir.as_path(), known_hosts_dir] {
        if let Err(e) = prepare_state_dir(dir) {
            eprintln!("cannot prepare {}: {e}", dir.display());
            std::process::exit(1);
        }
    }
    let lock = cfg.state_dir.join("lock");
    if !acquire_lock(&lock) {
        eprintln!("Another backup is already running. Exiting.");
        return;
    }
    let mut ssh = SshConnection::new(&cfg.ssh_origin, &cfg.state_dir, cfg.known_hosts.clone());
    let _ = CLEANUP.set(Cleanup {
        lock,
        dump_config: cfg.state_dir.join("mongodump.yaml"),
        ssh_origin: ssh.origin().to_string(),
        ssh_control_path: ssh.control_path().to_path_buf(),
        ssh_stderr: ssh.stderr_path().to_path_buf(),
        ssh_master_pid: AtomicI32::new(0),
        mongodump_pgid: AtomicI32::new(0),
    });

    let signal_client = cfg.webhook_url.clone();
    tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return;
        };
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        let client = signal_client.as_deref().map(WebhookClient::new);
        send_webhook_message(
            client.as_ref(),
            "🔴 Backup interrupted (signal); cleaned up.",
        )
        .await;
        cleanup();
        std::process::exit(130);
    });

    let label = format!("`{}` backup", cfg.db_name);
    send_webhook_message(client, &format!("{label} started.")).await;

    if let Err(e) = ssh.establish(&cfg.ssh_password) {
        fail(
            client,
            &format!(
                "Storage Box connection failed: {}",
                truncate_for_webhook(&e, 1500)
            ),
            1,
        )
        .await;
    }
    sync_ssh_pid(&ssh);

    let dump_root = cfg.base_dir.join("dump");
    let zips = cfg.base_dir.join("zips");
    let _ = fs::remove_dir_all(&dump_root);
    if let Err(e) = fs::create_dir_all(&dump_root).and_then(|_| fs::create_dir_all(&zips)) {
        fail(client, &format!("Cannot create local dirs: {e}"), 1).await;
    }

    let dump_config = &CLEANUP.get().expect("cleanup set").dump_config;
    if let Err(e) = write_dump_config(dump_config, &cfg.mongodb_uri) {
        fail(client, &format!("Cannot write mongodump config: {e}"), 1).await;
    }

    let estimate = newest_backup_size(&zips);
    let mut child = match Command::new("mongodump")
        .arg(format!("--config={}", dump_config.display()))
        .arg(format!("--db={}", cfg.db_name))
        .arg(format!("--out={}", dump_root.display()))
        .arg("--gzip")
        .arg(format!(
            "--numParallelCollections={}",
            cfg.parallel_collections
        ))
        .process_group(0)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => fail(client, &format!("Cannot start mongodump: {e}"), 2).await,
    };
    let pgid = child.id() as i32;
    CLEANUP
        .get()
        .expect("cleanup set")
        .mongodump_pgid
        .store(pgid, Ordering::SeqCst);

    let dumped_dir = dump_root.join(&cfg.db_name);
    let mut next_report = 10u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Some(total) = estimate {
                    let pct = dir_size_bytes(&dumped_dir) * 100 / total;
                    if pct >= next_report && next_report < 100 {
                        send_webhook_message(
                            client,
                            &format!("Dump ~{next_report}% (estimated from last backup)"),
                        )
                        .await;
                        next_report = (pct / 10 + 1) * 10;
                    }
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
            Err(e) => fail(client, &format!("Lost track of mongodump: {e}"), 2).await,
        }
    };
    CLEANUP
        .get()
        .expect("cleanup set")
        .mongodump_pgid
        .store(0, Ordering::SeqCst);
    let _ = fs::remove_file(dump_config);
    if !status.success() {
        fail(client, &format!("mongodump exited with {status}"), 2).await;
    }

    match remove_id_index(&dumped_dir) {
        Ok(n) => println!("Removed `_id_` index from {n} metadata files."),
        Err(e) => {
            fail(
                client,
                &format!("Error removing `_id_` from metadata: {e}"),
                3,
            )
            .await
        }
    }

    let name = generate_filename();
    let local_dir = zips.join(&name);
    if let Err(e) = fs::rename(&dumped_dir, &local_dir) {
        fail(
            client,
            &format!("Cannot move dump to {}: {e}", local_dir.display()),
            4,
        )
        .await;
    }
    let size = human_bytes(dir_size_bytes(&local_dir));
    send_webhook_message(
        client,
        &format!("Dump finished ({size}). Checksumming and uploading…"),
    )
    .await;

    let remote_tmp = format!("{}/{name}.tmp", cfg.remote_root);
    let remote_final = format!("{}/{name}", cfg.remote_root);
    let remote_manifest = match write_sha256_manifest(&local_dir, &remote_tmp) {
        Ok(m) => m,
        Err(e) => fail(client, &format!("Error writing SHA-256 manifest: {e}"), 4).await,
    };
    if let Err(e) = fs::write(local_dir.join("sha256sums.remote.txt"), remote_manifest) {
        fail(client, &format!("Error writing remote manifest: {e}"), 4).await;
    }

    if let Err(e) = ssh.ensure(&cfg.ssh_password) {
        fail(
            client,
            &format!(
                "Storage Box reconnect failed: {}",
                truncate_for_webhook(&e, 1500)
            ),
            1,
        )
        .await;
    }
    sync_ssh_pid(&ssh);

    remote(
        client,
        &ssh,
        &format!("mkdir -p {}", cfg.remote_root),
        "Create remote root",
    )
    .await;
    remote(
        client,
        &ssh,
        &format!("rm -rf {remote_tmp}"),
        "Clear remote temp dir",
    )
    .await;

    let rsync = Command::new("rsync")
        .args([
            "-r",
            "--times",
            "--partial",
            "--whole-file",
            "--info=stats1",
            "-e",
        ])
        .arg(ssh.rsync_shell())
        .arg(format!("{}/", local_dir.display()))
        .arg(format!("{}:{remote_tmp}/", ssh.origin()))
        .output();
    match rsync {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            fail(
                client,
                &format!("rsync upload failed:\n{}", truncate_for_webhook(&err, 1800)),
                5,
            )
            .await
        }
        Err(e) => fail(client, &format!("Cannot start rsync: {e}"), 5).await,
    }

    if let Err(e) = ssh.ensure(&cfg.ssh_password) {
        fail(
            client,
            &format!(
                "Storage Box reconnect failed after upload: {}",
                truncate_for_webhook(&e, 1500)
            ),
            1,
        )
        .await;
    }
    sync_ssh_pid(&ssh);

    remote(
        client,
        &ssh,
        &format!("sha256sum -c --quiet {remote_tmp}/sha256sums.remote.txt"),
        "Verify uploaded checksums",
    )
    .await;
    remote(
        client,
        &ssh,
        &format!("mv {remote_tmp} {remote_final}"),
        "Publish backup",
    )
    .await;
    send_webhook_message(
        client,
        &format!("Uploaded and verified as `{remote_final}`."),
    )
    .await;

    let listing = remote(
        client,
        &ssh,
        &format!("ls -1 {}", cfg.remote_root),
        "List remote backups",
    )
    .await;
    let names: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut remote_delete = names_beyond_keep(names.iter().copied(), cfg.remote_keep);
    remote_delete.extend(
        names
            .iter()
            .filter_map(|n| n.strip_suffix(".tmp"))
            .filter(|base| parse_backup_name(base).is_some())
            .map(|base| format!("{base}.tmp")),
    );
    for old in &remote_delete {
        remote(
            client,
            &ssh,
            &format!("rm -rf {}/{old}", cfg.remote_root),
            "Delete old remote backup",
        )
        .await;
    }

    let local_names: Vec<String> = fs::read_dir(&zips)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    let local_delete = names_beyond_keep(local_names.iter().map(String::as_str), cfg.local_keep);
    for old in &local_delete {
        let _ = fs::remove_dir_all(zips.join(old));
    }

    send_webhook_message(
        client,
        &format!(
            "{label} finished in {} ({size}). Removed {} old remote and {} old local backups.",
            elapsed_time(instant),
            remote_delete.len(),
            local_delete.len()
        ),
    )
    .await;
    ssh.close();
    sync_ssh_pid(&ssh);
    cleanup();
}
