pub mod ssh;

use chrono::Local;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use tokio::fs::{read, read_dir, write as async_write};
use tokio::time::Instant;
use webhook::client::WebhookClient;

pub fn get_time_str() -> String {
    let now = Local::now();
    now.format("%m/%d/%Y, %I:%M:%S %p").to_string()
}

pub async fn dir_size(directory: &str) -> Result<String, Box<dyn std::error::Error>> {
    let mut total: u64 = 0;
    let mut entries = read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.is_file() {
            total += entry.metadata().await?.len();
        } else if path.is_dir() {
            total += dir_size_recursive(&path);
        }
    }
    Ok(human_bytes(total))
}

fn dir_size_recursive(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(read) = fs::read_dir(dir) {
        for e in read.flatten() {
            let meta = match e.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_file() {
                total += meta.len();
            } else if meta.is_dir() {
                total += dir_size_recursive(&e.path());
            }
        }
    }
    total
}

fn human_bytes(bytes: u64) -> String {
    let gb = bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    let mb = bytes as f64 / 1024.0 / 1024.0;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{mb:.2} MB")
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Index {
    name: String,
    key: serde_json::Value,
    v: serde_json::Value,
}

#[derive(Debug, Deserialize, Serialize)]
struct MetaJson {
    #[serde(default)]
    indexes: Vec<Index>,
}

// Remove `_id_` index from all `*.metadata.json.gz` files inside the DB dump dir.
pub async fn remove_id_index(database_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let base = format!("/home/backup/{database_name}");
    let mut db_dir = read_dir(&base).await?;
    while let Some(entry) = db_dir.next_entry().await? {
        let fp = entry.path();
        if fp.is_file() {
            if let Some(name) = fp.file_name().and_then(OsStr::to_str) {
                if name.ends_with(".metadata.json.gz") {
                    let content = read(&fp).await?;
                    on_metadata_gz(&content, &fp).await?;
                }
            }
        }
    }
    Ok(())
}

async fn on_metadata_gz(
    gz_content: &[u8],
    file_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // decode
    let mut decoder = GzDecoder::new(gz_content);
    let mut json_content = Vec::new();
    decoder.read_to_end(&mut json_content)?;

    // mutate
    let mut meta: MetaJson = serde_json::from_slice(&json_content)?;
    meta.indexes.retain(|ix| ix.name != "_id_");
    let new_json = serde_json::to_vec(&meta)?;

    // re-encode
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&new_json)?;
    let gzipped = encoder.finish()?;

    async_write(file_path, gzipped).await?;
    Ok(())
}

// Manifest of SHA-256 for all regular files in `dir`, relative paths
pub fn sha256_manifest_for_dir(dir: &str, manifest_path: &str) -> std::io::Result<()> {
    use rayon::prelude::*;

    // Collect all files first
    let files: Vec<_> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().to_owned())
        .collect();

    // Process files in parallel
    let mut lines: Vec<_> = files
        .par_iter()
        .map(|p| {
            let hash = sha256_file(p);
            let rel = path_relative_to(p, dir);
            format!("{hash}  {rel}")
        })
        .collect();

    // Sort for consistency
    lines.sort_unstable();
    fs::write(manifest_path, lines.join("\n"))
}

fn sha256_file(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut file = File::open(p).expect("open for hashing");
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let out = hasher.finalize();
    hex::encode(out)
}

fn path_relative_to(p: &Path, base: &str) -> String {
    let b = Path::new(base);
    let rel = p.strip_prefix(b).unwrap_or(p);
    rel.to_string_lossy().to_string()
}

// Remote: verify sha256sums and mv tmp -> final in one logical step
pub fn atomic_publish_remote_dir(
    ssh_origin: &str,
    control_path: &str,
    tmp_dir: &str,
    final_dir: &str,
    db_name: &str,
) -> Result<(), String> {
    // Verify checksums on remote
    let verify = format!(
        "ssh -o ControlPath={} -p 23 {ssh_origin} \
         'cd {tmp_dir}/{db_name} && sha256sum -c sha256sums.txt'",
        control_path
    );
    let v = run_cmd(&verify);
    if !v.ok {
        return Err(format!(
            "Remote checksum verification failed:\n{}",
            v.stderr
        ));
    }

    // Rename tmp -> final atomically
    let mv_cmd = format!(
        "ssh -o ControlPath={} -p 23 {ssh_origin} \
         'rm -rf {final_dir} && mv {tmp_dir} {final_dir}'",
        control_path
    );
    let m = run_cmd(&mv_cmd);
    if !m.ok {
        return Err(format!("Remote publish (mv) failed:\n{}", m.stderr));
    }
    Ok(())
}

pub async fn send_webhook_message(client: &WebhookClient, msg: &str) {
    let fut = client
        .send(|message| {
            message
                .username("Sofi-Backup")
                .content(format!("`{}`: {}", get_time_str(), msg).as_str())
        })
        .await;

    if let Err(why) = fut {
        eprintln!("Error sending message: {why:?}");
    }
}

pub fn command_success(output: &std::process::Output, msg: &str) -> bool {
    if output.status.success() {
        println!("{msg}");
        true
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("Error executing command: {stderr}");
        false
    }
}

pub struct CmdOut {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_cmd(cmd: &str) -> CmdOut {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .unwrap_or_else(|e| {
            panic!("failed to execute: {}: {}", cmd, e);
        });
    CmdOut {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

// same policy as before: keep 6 most recent; return oldest name to delete
pub fn find_oldest_file(files_list: &str) -> &str {
    let filenames: Vec<&str> = files_list
        .split('\n')
        .filter(|f| !f.trim().is_empty())
        .collect();
    if filenames.len() < 6 {
        return "";
    }
    use chrono::{NaiveDate, TimeZone, Utc};
    // Names like 2025-09-08_06-00-01_AM
    let mut best_idx: Option<usize> = None;
    let mut best_ts: i64 = i64::MAX;

    for (i, name) in filenames.iter().enumerate() {
        if let Some(date_part) = name.split('_').next() {
            if let Ok(date) = NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
                let ts = Utc
                    .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
                    .unwrap()
                    .timestamp();
                if ts < best_ts {
                    best_ts = ts;
                    best_idx = Some(i);
                }
            }
        }
    }
    best_idx.map(|i| filenames[i]).unwrap_or("")
}

// Shorten noisy output before posting to Discord
pub fn truncate_for_webhook(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut cut = s[..max].to_string();
        cut.push_str("\n...<truncated>...");
        cut
    }
}

pub fn generate_filename() -> String {
    let now = Local::now();
    let date_part = now.format("%Y-%m-%d").to_string();
    let time_part = now.format("%I-%M-%S_%p").to_string();
    format!("{date_part}_{time_part}")
}

pub fn elapsed_time(start: Instant) -> String {
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs();
    let mins = secs / 60;
    let secs = secs % 60;
    let millis = elapsed.subsec_millis();
    format!("{mins}m {secs}s {millis}ms")
}
