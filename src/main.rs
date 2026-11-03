mod utils;

use std::env;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use tokio::time::Instant;
use utils::ssh::SshConnection;
use utils::{
    atomic_publish_remote_dir, command_success, dir_size, elapsed_time, find_oldest_file,
    generate_filename, get_time_str, remove_id_index, run_cmd, send_webhook_message,
    sha256_manifest_for_dir, truncate_for_webhook,
};
use webhook::client::WebhookClient;

const DB_NAME: &str = "Sofi";
const LOCAL_DUMP_DIR: &str = "/home/backup/";
const LOCAL_ZIPS_DIR: &str = "/home/backup/zips";

#[tokio::main]
async fn main() {
    // Set up panic handler to ensure cleanup
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        // Kill any running mongodump processes
        let _ = std::process::Command::new("pkill")
            .args(["-f", "mongodump"])
            .output();
        let _ = std::fs::remove_file("/tmp/rust_backup_pid.lock");
        let _ = std::fs::remove_file("/tmp/rust_backup_mongodump.pid");
        eprintln!("Backup process panicked! Lock files cleaned up and mongodump killed.");
        original_hook(panic_info);
    }));
    // ---- PID lock (basic, process-level; still use cron flock too) ----
    let pidlock = "/tmp/rust_backup_pid.lock";

    // Check if another instance is running
    if Path::new(pidlock).exists() {
        // Try to read the PID and check if process is actually running
        if let Ok(pid_str) = std::fs::read_to_string(pidlock) {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                // Check if process is actually running
                let check_cmd = std::process::Command::new("ps")
                    .args(["-p", &pid.to_string()])
                    .output();

                if let Ok(output) = check_cmd {
                    if output.status.success() && !output.stdout.is_empty() {
                        eprintln!("Another backup is running (PID: {}). Exiting.", pid);
                        return;
                    } else {
                        // Process not running, remove stale lock file
                        eprintln!("Removing stale lock file for non-existent process {}", pid);
                        std::fs::remove_file(pidlock).ok();
                    }
                }
            }
        } else {
            // Can't read lock file, remove it
            eprintln!("Removing unreadable lock file");
            std::fs::remove_file(pidlock).ok();
        }
    }

    // Create lock file with current PID
    std::fs::write(pidlock, std::process::id().to_string()).ok();

    let instant = Instant::now();
    let filename = generate_filename(); // e.g., 2025-09-08_06-00-01_AM
    let remote_root = "rustBackup"; // on Storage Box
    let remote_final_dir = format!("{remote_root}/{filename}");
    let remote_tmp_dir = format!("{remote_final_dir}.tmp"); // atomic publish
    let webhook_url = env_var("BACKUP_WEBHOOK_URL");
    let mongodb_uri = env_var("MONGODB_URI");

    // Set up cleanup on ctrl+c
    let pidlock_for_cleanup = pidlock.to_string();
    let webhook_url_for_cleanup = webhook_url.clone();

    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();

        // Send webhook notification about interruption
        let cleanup_client = WebhookClient::new(&webhook_url_for_cleanup);
        send_webhook_message(&cleanup_client, "🔴 Backup interrupted by user (Ctrl+C)").await;

        // Cleanup lock file
        cleanup_lock(&pidlock_for_cleanup);

        // Exit cleanly - let mongodump handle its own termination
        std::process::exit(130); // 128 + SIGINT
    });

    // Parse MongoDB URI to extract connection components
    // Expected format: mongodb://username:password@host:port/database
    let (host, port, username, password) = {
        let uri_without_prefix = mongodb_uri
            .strip_prefix("mongodb://")
            .unwrap_or(&mongodb_uri);
        let parts: Vec<&str> = uri_without_prefix.split('@').collect();
        if parts.len() != 2 {
            eprintln!("Invalid MongoDB URI format. Expected: mongodb://username:password@host:port/database");
            std::process::exit(1);
        }

        let auth_part = parts[0];
        let server_part = parts[1];

        // Extract username and password
        let auth_parts: Vec<&str> = auth_part.split(':').collect();
        if auth_parts.len() != 2 {
            eprintln!("Invalid MongoDB URI authentication format");
            std::process::exit(1);
        }
        let username = auth_parts[0].to_string();
        let password = auth_parts[1].to_string();

        // Extract host and port
        let server_parts: Vec<&str> = server_part
            .split('/')
            .next()
            .unwrap_or(server_part)
            .split(':')
            .collect();
        if server_parts.len() != 2 {
            eprintln!("Invalid MongoDB URI server format");
            std::process::exit(1);
        }
        let host = server_parts[0].to_string();
        let port: u16 = server_parts[1].parse().unwrap_or_else(|_| {
            eprintln!("Invalid port number in MongoDB URI");
            std::process::exit(1);
        });

        (host, port, username, password)
    };
    let ssh_origin = env_var("SSH_ORIGIN"); // e.g., uXXXXX@...your-storagebox.de
    let ssh_password = env_var("SSH_PASSWORD"); // used with sshpass

    // Single webhook client
    let client = WebhookClient::new(webhook_url.as_str());

    // Initialize SSH connection manager
    let ssh_conn = SshConnection::new(&ssh_origin);
    if !ssh_conn.establish(&ssh_origin, &ssh_password) {
        send_error_and_exit(
            &client,
            "Failed to establish SSH control connection",
            pidlock,
            1,
        )
        .await;
    }

    // Ensure base directories exist
    std::fs::create_dir_all(LOCAL_ZIPS_DIR).ok();

    // 1) Clean previous local dump dir
    send_webhook_message(&client, "Cron job started. Cleaning previous local dump…").await;
    run_or_notify(
        &client,
        &format!("rm -rf {LOCAL_DUMP_DIR} && mkdir -p {LOCAL_DUMP_DIR}"),
        "Remove old local dump dir",
    )
    .await;

    send_webhook_message(&client, "Starting MongoDB dump with progress monitoring...").await;

    // Start mongodump with direct output to terminal (no piping)
    // Use process group to ensure we can kill it and all children
    let mut mongodump_process = Command::new("mongodump")
        .args([
            "--host",
            &host,
            "--port",
            &port.to_string(),
            "--username",
            &username,
            "--password",
            &password,
            "--authenticationDatabase",
            "admin",
            "--db",
            DB_NAME,
            "--out",
            LOCAL_DUMP_DIR,
            "--numParallelCollections",
            "24",
            "--gzip",
        ])
        .process_group(0) // Create new process group
        .spawn()
        .expect("Failed to start mongodump");

    // Store mongodump PID in a file for external cleanup
    let mongodump_pid = mongodump_process.id();
    let mongodump_pidfile = "/tmp/rust_backup_mongodump.pid";
    std::fs::write(mongodump_pidfile, mongodump_pid.to_string()).ok();

    // Enhanced cleanup structure that also kills mongodump
    struct ProcessGuard {
        lock_file: String,
        mongodump_pidfile: String,
        mongodump_pid: Option<u32>,
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            // Kill mongodump process and its children aggressively
            if let Some(pid) = self.mongodump_pid {
                eprintln!("Cleaning up: killing mongodump process group {}", pid);

                // Try multiple approaches to ensure mongodump dies

                // 1. Kill the process group (all children)
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &format!("-{}", pid)]) // Negative PID kills process group
                    .output();

                // 2. Kill by name in case process group doesn't work
                let _ = std::process::Command::new("pkill")
                    .args(["-f", "mongodump"])
                    .output();

                // 3. Force kill if still running
                std::thread::sleep(std::time::Duration::from_millis(1000));
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &format!("-{}", pid)])
                    .output();
                let _ = std::process::Command::new("pkill")
                    .args(["-9", "-f", "mongodump"])
                    .output();
            }

            // Remove PID files
            let _ = std::fs::remove_file(&self.lock_file);
            let _ = std::fs::remove_file(&self.mongodump_pidfile);
        }
    }

    let _process_guard = ProcessGuard {
        lock_file: pidlock.to_string(),
        mongodump_pidfile: mongodump_pidfile.to_string(),
        mongodump_pid: Some(mongodump_pid),
    }; // Progress monitoring based on file size
    let dump_dir = format!("{}/{}", LOCAL_DUMP_DIR, DB_NAME);
    let milestones = [
        1.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 45.0, 50.0, 55.0, 60.0, 65.0, 70.0,
        75.0, 80.0, 85.0, 90.0, 95.0,
    ];
    let mut reported_milestones = std::collections::HashSet::new();

    // Estimated final size in bytes (adjust based on your typical backup size)
    // You can adjust this value based on your historical backup sizes
    let estimated_final_size: u64 = 500_000_000_000; // 50GB estimate

    // Monitor progress while mongodump is running
    loop {
        match mongodump_process.try_wait() {
            Ok(Some(status)) => {
                // Process finished
                if !status.success() {
                    send_error_and_exit(
                        &client,
                        &format!(
                            "mongodump FAILED with exit code: {}",
                            status.code().unwrap_or(-1)
                        ),
                        pidlock,
                        2,
                    )
                    .await;
                }
                // Send final completion message
                send_webhook_message(&client, "MongoDB dump 100% complete").await;
                break;
            }
            Ok(None) => {
                // Process still running - check file sizes
                if let Ok(current_size) = dir_size(&dump_dir).await {
                    // Parse size string to bytes for comparison
                    let current_bytes = parse_size_to_bytes(&current_size);
                    let progress_percent =
                        (current_bytes as f64 / estimated_final_size as f64) * 100.0;

                    // Check milestones
                    for &milestone in &milestones {
                        if progress_percent >= milestone
                            && !reported_milestones.contains(&(milestone as u32))
                        {
                            send_webhook_message(
                                &client,
                                &format!(
                                    "MongoDB dump {}% complete (~{} dumped)",
                                    milestone as u32, current_size
                                ),
                            )
                            .await;
                            reported_milestones.insert(milestone as u32);
                            break;
                        }
                    }
                }

                // Wait before checking again
                tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
            }
            Err(_) => {
                send_error_and_exit(&client, "Error monitoring mongodump process", pidlock, 2)
                    .await;
            }
        }
    }

    // Helper function to convert size string to bytes
    fn parse_size_to_bytes(size_str: &str) -> u64 {
        let size_str = size_str.trim();
        if size_str.ends_with("GB") {
            if let Ok(val) = size_str.trim_end_matches("GB").trim().parse::<f64>() {
                return (val * 1_000_000_000.0) as u64;
            }
        } else if size_str.ends_with("MB") {
            if let Ok(val) = size_str.trim_end_matches("MB").trim().parse::<f64>() {
                return (val * 1_000_000.0) as u64;
            }
        } else if size_str.ends_with("KB") {
            if let Ok(val) = size_str.trim_end_matches("KB").trim().parse::<f64>() {
                return (val * 1_000.0) as u64;
            }
        } else if let Ok(val) = size_str.parse::<u64>() {
            return val; // Assume bytes
        }
        0
    }

    send_webhook_message(&client, "MongoDB dump completed.").await;

    // 3) Remove `_id_` from metadata json (as in your original flow)
    send_webhook_message(&client, "Removing `_id_` index from metadata json…").await;
    if let Err(e) = remove_id_index(DB_NAME).await {
        send_error_and_exit(
            &client,
            &format!("Error removing `_id_` from metadata: {e}"),
            pidlock,
            3,
        )
        .await;
    }

    // 4) Compute local size & manifest (bson.gz only)
    let actual_dump_dir = format!("{}/{}", LOCAL_DUMP_DIR, DB_NAME);
    let size_label = dir_size(&actual_dump_dir)
        .await
        .unwrap_or_else(|_| "N/A".into());
    send_webhook_message(
        &client,
        &format!("Native MONGODB compressed (gz) size: {size_label}"),
    )
    .await;

    // 5) Remote housekeeping (list & delete oldest if >=6), and create temp dir
    send_webhook_message(&client, "Remote housekeeping…").await;

    // List existing dated dirs
    let ls_cmd = format!(
        "ssh -o ControlPath={} -p 23 {ssh_origin} 'ls -1 {remote_root} 2>/dev/null || true'",
        ssh_conn.get_control_path()
    );
    let out = run_cmd(&ls_cmd);
    if !out.ok {
        send_error_and_exit(&client, "Error listing remote backup dir.", pidlock, 5).await;
    }
    let oldest = find_oldest_file(&out.stdout);

    if !oldest.is_empty() {
        send_webhook_message(&client, &format!("Deleting oldest remote set `{oldest}`")).await;
        let rm_cmd = format!(
            "ssh -o ControlPath={} -p 23 {ssh_origin} 'rm -rf {remote_root}/{oldest}'",
            ssh_conn.get_control_path()
        );
        run_or_notify(&client, &rm_cmd, "Delete oldest remote dir").await;
    }

    // Make a temp dir for atomic publish
    let mkdir_tmp = format!(
        "ssh -o ControlPath={} -p 23 {ssh_origin} 'mkdir -p {remote_tmp_dir}'",
        ssh_conn.get_control_path()
    );
    run_or_notify(&client, &mkdir_tmp, "Create remote temp dir").await;

    // 6) Move local dump under /home/backup/zips/<timestamp> and upload with rsync (no extra compression)
    send_webhook_message(&client, "Preparing local zips staging dir…").await;
    let staging_dir = format!("{LOCAL_ZIPS_DIR}/{filename}");
    run_or_notify(
        &client,
        &format!("rm -rf {staging_dir} && mkdir -p {staging_dir}"),
        "Reset staging dir",
    )
    .await;

    run_or_notify(
        &client,
        &format!("mv {}/{} {staging_dir}/", LOCAL_DUMP_DIR, DB_NAME),
        "Move dump into staging",
    )
    .await;

    // Generate manifest AFTER moving to staging to ensure correct paths
    send_webhook_message(&client, "Generating SHA-256 manifest…").await;
    let manifest_path = format!("{staging_dir}/{DB_NAME}/sha256sums.txt");
    if let Err(e) = sha256_manifest_for_dir(&format!("{staging_dir}/{DB_NAME}"), &manifest_path) {
        send_error_and_exit(
            &client,
            &format!("Error generating SHA-256 manifest: {e}"),
            pidlock,
            4,
        )
        .await;
    }

    // rsync flags:
    // -a: archive
    // -r: recursive (redundant with -a, but ok)
    // --partial: resume support
    // --inplace: more efficient if network hiccups
    // -z is avoided for *.gz (we add --no-compress to skip recompressing gz)
    // --info=progress2 for visibility
    // --human-readable for nicer sizes
    let rsync = format!(
        "rsync -e 'ssh -p23 -T -c aes128-gcm@openssh.com -o Compression=no -o ControlPath={}' \
         -a --partial --partial-dir=.rsync-partial --inplace --append-verify \
         --human-readable --info=progress2 \
         --no-compress='*.gz,*.bson.gz,*.json.gz' \
         --checksum-choice=xxh64 \
         --no-times --no-perms --no-owner --no-group \
         --block-size=512000 \
         --whole-file \
         --bwlimit=0 \
         {staging_dir}/{DB_NAME} {ssh_origin}:{remote_tmp_dir}/",
        ssh_conn.get_control_path()
    );
    send_webhook_message(&client, "Uploading files to Storage Box (rsync)…").await;
    run_or_notify(&client, &rsync, "rsync upload").await;

    // 7) Upload manifest & verify remotely; then atomically publish (rename tmp -> final)
    send_webhook_message(&client, "Verifying remote checksums…").await;

    let rsync_manifest = format!(
        "rsync -e 'ssh -p23 -o ControlPath={}' \
         -a --inplace --no-compress='*.txt' \
         {staging_dir}/{DB_NAME}/sha256sums.txt {ssh_origin}:{remote_tmp_dir}/{DB_NAME}/",
        ssh_conn.get_control_path()
    );
    run_or_notify(&client, &rsync_manifest, "Upload SHA256 manifest").await;

    if let Err(e) = atomic_publish_remote_dir(
        &ssh_origin,
        &ssh_conn.get_control_path(),
        &remote_tmp_dir,
        &remote_final_dir,
        DB_NAME,
    ) {
        send_error_and_exit(
            &client,
            &format!("Remote verification failed: {e}"),
            pidlock,
            6,
        )
        .await;
    }

    // 8) Local cleanup of staging
    send_webhook_message(&client, "Cleaning local staging…").await;
    run_or_notify(
        &client,
        &format!("rm -rf {staging_dir}"),
        "Remove local staging",
    )
    .await;

    // 9) Finish
    send_webhook_message(
        &client,
        &format!("Cron job finished. Time Taken: {}", elapsed_time(instant)),
    )
    .await;

    cleanup_lock(pidlock);
    println!("{}: Cron job finished.", get_time_str());
}

fn env_var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} must be set"))
}

async fn run_or_notify(client: &WebhookClient, cmd: &str, label: &str) {
    let output = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .expect("failed to run shell command");
    let ok = command_success(&output, &format!("{}: {label}.", get_time_str()));
    if !ok {
        let err = String::from_utf8_lossy(&output.stderr);
        send_webhook_message(
            client,
            &format!(
                "🚨 **COMMAND FAILED** 🚨\n@everyone\n\n`{label}` failed:\n{}",
                truncate_for_webhook(&err, 1800)
            ),
        )
        .await;
        panic!("Command failed: {label}");
    }
}

fn cleanup_lock(path: &str) {
    let _ = std::fs::remove_file(path);
}

async fn send_error_and_exit(
    client: &WebhookClient,
    error_msg: &str,
    pidlock: &str,
    exit_code: i32,
) {
    send_webhook_message(
        client,
        &format!("🚨 **BACKUP FAILED** 🚨\n@everyone\n\n{}", error_msg),
    )
    .await;
    cleanup_lock(pidlock);
    std::process::exit(exit_code);
}
