//! Triple-tap copy clipboard file transfer (controller or controlled side -> peer Downloads).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use log::{debug, info, warn};

use crate::core::Core;
use crate::net::Net;
use crate::platform;

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Send { files: Vec<PathBuf>, total_bytes: u64, skipped_dirs: usize },
    Empty,
    OnlyUnsupported { skipped_dirs: usize },
    TooLarge { total_bytes: u64, max_bytes: u64 },
}

pub fn plan_clipboard_files(paths: &[PathBuf], max_mb: u64) -> Plan {
    if max_mb == 0 {
        return Plan::Empty;
    }
    let max_bytes = max_mb.saturating_mul(1024 * 1024);
    let mut seen: HashSet<&Path> = HashSet::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut skipped_dirs = 0usize;
    for p in paths {
        if !seen.insert(p.as_path()) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(p) else { continue };
        if meta.is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
            files.push(p.clone());
        } else if meta.is_dir() {
            skipped_dirs += 1;
        }
    }
    if files.is_empty() {
        return if skipped_dirs > 0 { Plan::OnlyUnsupported { skipped_dirs } } else { Plan::Empty };
    }
    if total_bytes > max_bytes {
        return Plan::TooLarge { total_bytes, max_bytes };
    }
    Plan::Send { files, total_bytes, skipped_dirs }
}

pub fn watch_clipboard_sends(core: &'static Core, net: Arc<Net>, rx: Receiver<Option<u64>>) {
    while let Ok(seq_before) = rx.recv() {
        let mut changed = seq_before.is_none();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(80));
            if let Some(before) = seq_before {
                if platform::clipboard_seq().is_some_and(|after| after != before) {
                    changed = true;
                    break;
                }
            } else {
                break;
            }
        }
        if !changed {
            debug!("Triple-tap copy ignored: clipboard did not change");
            continue;
        }
        let Some(paths) = platform::clipboard_files() else { continue };
        let max_mb = core.clipboard_file_max_mb();
        match plan_clipboard_files(&paths, max_mb) {
            Plan::Empty => continue,
            Plan::OnlyUnsupported { skipped_dirs } => {
                info!("Skipping clipboard transfer: {skipped_dirs} folder(s) selected (files only)");
                continue;
            }
            Plan::TooLarge { total_bytes, max_bytes } => {
                info!(
                    "Clipboard files ({:.1} MB) exceed {} MB limit; not sending",
                    total_bytes as f64 / 1_048_576.0,
                    max_bytes / 1_048_576
                );
                continue;
            }
            Plan::Send { files, total_bytes, skipped_dirs } => {
                if skipped_dirs > 0 {
                    info!("Skipping {skipped_dirs} folder(s) in clipboard transfer (files only)");
                }
                info!(
                    "Sending {} clipboard file(s) ({:.1} MB) to peer",
                    files.len(),
                    total_bytes as f64 / 1_048_576.0
                );
                for path in files {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    match net.send_file(&path, true) {
                        Ok(true) => info!("Sent clipboard file {name}"),
                        Ok(false) => {
                            warn!("Peer declined or disconnected before receiving {name}");
                            break;
                        }
                        Err(e) => {
                            warn!("Could not send clipboard file {name}: {e}");
                            break;
                        }
                    }
                }
            }
        }
        while rx.try_recv().is_ok() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("magicinput-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plan_allows_files_within_limit_and_dedups() {
        let dir = temp_dir("dedup");
        let a = dir.join("a.bin");
        let b = dir.join("b.bin");
        std::fs::write(&a, vec![1u8; 400_000]).unwrap();
        std::fs::write(&b, vec![2u8; 600_000]).unwrap();

        let plan = plan_clipboard_files(&[a.clone(), a.clone(), b.clone()], 1);
        assert_eq!(plan, Plan::Send { files: vec![a, b], total_bytes: 1_000_000, skipped_dirs: 0 });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_rejects_oversized_batch_and_disabled_limit() {
        let dir = temp_dir("limit");
        let a = dir.join("big.bin");
        std::fs::write(&a, vec![0u8; 2 * 1024 * 1024 + 1]).unwrap();

        assert_eq!(
            plan_clipboard_files(&[a.clone()], 2),
            Plan::TooLarge { total_bytes: 2 * 1024 * 1024 + 1, max_bytes: 2 * 1024 * 1024 }
        );
        assert_eq!(plan_clipboard_files(&[a], 0), Plan::Empty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_skips_directories_and_missing_paths() {
        let dir = temp_dir("dirs");
        let sub = dir.join("folder");
        std::fs::create_dir_all(&sub).unwrap();
        let missing = dir.join("missing.txt");
        let ok = dir.join("ok.txt");
        std::fs::write(&ok, b"hello").unwrap();

        assert_eq!(
            plan_clipboard_files(&[sub.clone(), missing.clone()], 10),
            Plan::OnlyUnsupported { skipped_dirs: 1 }
        );
        assert_eq!(
            plan_clipboard_files(&[sub, missing, ok.clone()], 10),
            Plan::Send { files: vec![ok], total_bytes: 5, skipped_dirs: 1 }
        );
        assert_eq!(plan_clipboard_files(&[], 10), Plan::Empty);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
