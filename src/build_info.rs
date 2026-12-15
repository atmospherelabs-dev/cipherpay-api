//! Identity of the running binary, reported by `/api/health`.
//!
//! The release pipeline sets `CIPHERPAY_BUILD_COMMIT` while compiling, so a
//! CI build reports the exact `main` commit it was built from. Local builds
//! report "unknown". The binary digest is read from the running executable
//! at startup and matches `sha256sum` of the deployed file.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::OnceLock;
use std::time::Instant;
use time::OffsetDateTime;

struct Info {
    binary_sha256: Option<String>,
    started_at: OffsetDateTime,
    started: Instant,
}

static INFO: OnceLock<Info> = OnceLock::new();

pub fn commit() -> &'static str {
    match option_env!("CIPHERPAY_BUILD_COMMIT") {
        Some(sha) if !sha.is_empty() => sha,
        _ => "unknown",
    }
}

/// Record the start time and hash the running executable. Call once at startup.
pub fn init() {
    INFO.get_or_init(|| {
        let binary_sha256 = match executable_sha256() {
            Ok(digest) => Some(digest),
            Err(e) => {
                tracing::warn!(error = %e, "Could not hash the running executable");
                None
            }
        };
        Info {
            binary_sha256,
            started_at: crate::timefmt::now(),
            started: Instant::now(),
        }
    });
}

fn executable_sha256() -> std::io::Result<String> {
    // /proc/self/exe still opens the original file if it was replaced on disk.
    #[cfg(target_os = "linux")]
    let path = std::path::PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let path = std::env::current_exe()?;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The `build` object of `/api/health`. Values that are not known are null.
pub fn json() -> serde_json::Value {
    let info = INFO.get();
    serde_json::json!({
        "commit": commit(),
        "binary_sha256": info.and_then(|i| i.binary_sha256.clone()),
        "started_at": info.map(|i| crate::timefmt::rfc3339_secs_z(i.started_at)),
        "uptime_secs": info.map(|i| i.started.elapsed().as_secs()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_hex_digest_and_uptime_after_init() {
        init();
        let value = json();
        let digest = value["binary_sha256"].as_str().expect("digest");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(value["uptime_secs"].as_u64().is_some());
        assert!(value["started_at"].as_str().unwrap().ends_with('Z'));
        let commit = value["commit"].as_str().unwrap();
        assert!(
            commit == "unknown"
                || (commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()))
        );
    }
}
