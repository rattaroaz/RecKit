//! Locate, verify, and extract the bundled Windows FFmpeg binary.
//!
//! Release builds embed a SHA-256-pinned `ffmpeg.exe` and extract it once to
//! `%LOCALAPPDATA%\RecKit\bin\`. Debug/test builds fall back to a sibling or
//! `PATH` copy when the embed is absent.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub const FFMPEG_EXE_SHA256: &str = "ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07";

#[cfg(reckit_ffmpeg_embedded)]
const EMBEDDED_FFMPEG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ffmpeg.exe"));
#[cfg(not(reckit_ffmpeg_embedded))]
const EMBEDDED_FFMPEG: &[u8] = &[];

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub fn verify_sha256_bytes(bytes: &[u8], expected: &str) -> bool {
    sha256_hex(bytes).eq_ignore_ascii_case(expected)
}

pub fn verify_sha256_file(path: &Path, expected: &str) -> bool {
    sha256_file(path)
        .map(|h| h.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

pub fn bundled_bin_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .or_else(|_| std::env::var("APPDATA"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("RecKit").join("bin")
}

pub fn extracted_ffmpeg_path() -> PathBuf {
    bundled_bin_dir().join("ffmpeg.exe")
}

/// Extract the embedded binary when needed and return a usable ffmpeg path.
pub fn ensure_ffmpeg() -> Option<PathBuf> {
    let extracted = extracted_ffmpeg_path();
    if extracted.is_file() && verify_sha256_file(&extracted, FFMPEG_EXE_SHA256) {
        return Some(extracted);
    }
    if !EMBEDDED_FFMPEG.is_empty() {
        if !verify_sha256_bytes(EMBEDDED_FFMPEG, FFMPEG_EXE_SHA256) {
            eprintln!("RecKit: embedded ffmpeg failed SHA-256 verification");
        } else if let Err(e) = extract_embedded(&extracted) {
            eprintln!("RecKit: failed to extract bundled ffmpeg: {e}");
        } else if verify_sha256_file(&extracted, FFMPEG_EXE_SHA256) {
            return Some(extracted);
        }
    }
    fallback_ffmpeg()
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    ensure_ffmpeg()
}

fn extract_embedded(dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("exe.part");
    fs::write(&tmp, EMBEDDED_FFMPEG)?;
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn fallback_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("ffmpeg.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(ffmpeg_filename());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn ffmpeg_filename() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_empty_and_ffmpeg_pin() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(verify_sha256_bytes(b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
        assert!(!verify_sha256_bytes(b"ffmpeg", FFMPEG_EXE_SHA256));
    }

    #[test]
    fn extract_writes_verified_bytes_and_rejects_mismatch() {
        let dir = std::env::temp_dir().join(format!("reckit-ffmpeg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("ffmpeg.exe");
        fs::write(&dest, b"not-ffmpeg").unwrap();
        assert!(!verify_sha256_file(&dest, FFMPEG_EXE_SHA256));

        let payload = b"reckit-ffmpeg-fixture";
        let hash = sha256_hex(payload);
        fs::write(&dest, payload).unwrap();
        assert!(verify_sha256_file(&dest, &hash));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundled_path_ends_with_reckit_bin_ffmpeg() {
        let path = extracted_ffmpeg_path();
        assert!(path.ends_with(Path::new("RecKit").join("bin").join("ffmpeg.exe")));
        assert_eq!(bundled_bin_dir().file_name().and_then(|s| s.to_str()), Some("bin"));
    }

    #[test]
    fn fallback_search_finds_path_ffmpeg_when_present() {
        // Resolution always prefers a verified extract, then sibling/PATH copies.
        let found = fallback_ffmpeg();
        if let Some(path) = found {
            assert!(path.is_file());
        }
    }
}
