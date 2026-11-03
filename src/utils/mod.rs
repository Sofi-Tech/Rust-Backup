pub mod ssh;

use chrono::{Local, NaiveDateTime};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use tokio::time::Instant;
use webhook::client::WebhookClient;

const NAME_FORMAT: &str = "%Y-%m-%d_%I-%M-%S_%p";

pub fn get_time_str() -> String {
    Local::now().format("%m/%d/%Y, %I:%M:%S %p").to_string()
}

pub fn generate_filename() -> String {
    Local::now().format(NAME_FORMAT).to_string()
}

pub fn parse_backup_name(name: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(name, NAME_FORMAT).ok()
}

/// Backup directory names to delete so that only the `keep` newest remain. Names that are not
/// backup timestamps are never returned.
pub fn names_beyond_keep<'a>(names: impl IntoIterator<Item = &'a str>, keep: usize) -> Vec<String> {
    let mut dated: Vec<(NaiveDateTime, &str)> = names
        .into_iter()
        .filter_map(|n| parse_backup_name(n).map(|ts| (ts, n)))
        .collect();
    dated.sort_by_key(|d| std::cmp::Reverse(d.0));
    dated
        .into_iter()
        .skip(keep)
        .map(|(_, n)| n.to_string())
        .collect()
}

pub fn dir_size_bytes(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn human_bytes(bytes: u64) -> String {
    let gb = bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{:.2} MB", bytes as f64 / 1024.0 / 1024.0)
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct MetaJson {
    #[serde(default)]
    indexes: Vec<serde_json::Value>,
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

/// Removes the `_id_` index from every `*.metadata.json.gz` in the dumped database directory.
pub fn remove_id_index(db_dir: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    let mut changed = 0;
    for entry in fs::read_dir(db_dir)? {
        let path = entry?.path();
        let is_meta = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| n.ends_with(".metadata.json.gz"));
        if !is_meta || !path.is_file() {
            continue;
        }
        let mut json = Vec::new();
        GzDecoder::new(File::open(&path)?).read_to_end(&mut json)?;
        let mut meta: MetaJson = serde_json::from_slice(&json)?;
        let before = meta.indexes.len();
        meta.indexes
            .retain(|ix| ix.get("name").and_then(|n| n.as_str()) != Some("_id_"));
        if meta.indexes.len() == before {
            continue;
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&serde_json::to_vec(&meta)?)?;
        fs::write(&path, encoder.finish()?)?;
        changed += 1;
    }
    Ok(changed)
}

/// Writes `sha256sums.txt` (paths relative to `dir`) and returns the manifest lines with
/// `remote_prefix/` prepended, for verifying the uploaded copy without changing directory.
pub fn write_sha256_manifest(dir: &Path, remote_prefix: &str) -> std::io::Result<String> {
    use rayon::prelude::*;
    use sha2::{Digest, Sha256};

    let files: Vec<_> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.file_name() != "sha256sums.txt")
        .map(|e| e.path().to_owned())
        .collect();

    let mut entries = files
        .par_iter()
        .map(|p| -> std::io::Result<(String, String)> {
            let mut file = File::open(p)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 1024 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let rel = p
                .strip_prefix(dir)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string();
            Ok((rel, hex::encode(hasher.finalize())))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();

    let local: Vec<String> = entries
        .iter()
        .map(|(rel, h)| format!("{h}  {rel}"))
        .collect();
    fs::write(dir.join("sha256sums.txt"), local.join("\n") + "\n")?;
    Ok(entries
        .iter()
        .map(|(rel, h)| format!("{h}  {remote_prefix}/{rel}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n")
}

pub async fn send_webhook_message(client: Option<&WebhookClient>, msg: &str) {
    println!("{}: {msg}", get_time_str());
    let Some(client) = client else { return };
    let sent = client
        .send(|message| {
            message
                .username("Sofi-Backup")
                .content(format!("`{}`: {}", get_time_str(), msg).as_str())
        })
        .await;
    if let Err(why) = sent {
        eprintln!("Error sending webhook message: {why:?}");
    }
}

pub fn truncate_for_webhook(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...<truncated>...", &s[..end])
}

pub fn elapsed_time(start: Instant) -> String {
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs();
    format!(
        "{}m {}s {}ms",
        secs / 60,
        secs % 60,
        elapsed.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_by_full_timestamp() {
        let names = [
            "2026-11-03_08-00-01_PM",
            "2026-11-03_12-00-01_PM",
            "2026-11-03_04-00-01_PM",
            "2026-11-03_09-34-39_PM",
            "2026-11-03_08-00-02_AM",
            "notes.txt",
            "2026-11-04_12-00-02_AM.tmp",
        ];
        let mut gone = names_beyond_keep(names.iter().copied(), 3);
        gone.sort();
        assert_eq!(gone, ["2026-11-03_08-00-02_AM", "2026-11-03_12-00-01_PM"]);
    }

    #[test]
    fn keep_more_than_present_deletes_nothing() {
        assert!(names_beyond_keep(["2026-11-03_08-00-01_PM"], 6).is_empty());
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert!(truncate_for_webhook("ééé", 3).starts_with('é'));
    }
}
