use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

const FFMPEG_ZIP_URL: &str =
    "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip";
const FFMPEG_ZIP_SHA256: &str = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd";
const FFMPEG_EXE_SHA256: &str = "ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07";
const FFMPEG_ZIP_ENTRY: &str = "ffmpeg-9.1-essentials_build/bin/ffmpeg.exe";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RECKIT_SKIP_FFMPEG_FETCH");
    println!("cargo:rustc-check-cfg=cfg(reckit_optimized)");
    println!("cargo:rustc-check-cfg=cfg(reckit_ffmpeg_embedded)");

    let opt = env::var("OPT_LEVEL").unwrap_or_else(|_| "0".into());
    if opt != "0" {
        println!("cargo:rustc-cfg=reckit_optimized");
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let embedded = out_dir.join("ffmpeg.exe");
    let target = env::var("TARGET").unwrap_or_default();
    let profile = env::var("PROFILE").unwrap_or_default();
    let windows_target = target.contains("windows");
    let release = profile == "release";

    // Embed only in Windows release builds. Debug/test keep a PATH/sibling fallback.
    if !windows_target || !release {
        let _ = fs::write(&embedded, []);
        return;
    }

    match ensure_ffmpeg_exe(&embedded) {
        Ok(()) => {
            println!("cargo:rustc-cfg=reckit_ffmpeg_embedded");
        }
        Err(err) => {
            if release {
                panic!("release builds must embed a verified ffmpeg.exe: {err}");
            }
            eprintln!("RecKit build: ffmpeg embed skipped ({err}); debug/test will use a fallback");
            let _ = fs::write(&embedded, []);
        }
    }
}

fn ensure_ffmpeg_exe(dest: &Path) -> Result<(), String> {
    if dest.is_file() && sha256_file(dest)? == FFMPEG_EXE_SHA256 {
        return Ok(());
    }

    let cache_dir = cache_dir();
    fs::create_dir_all(&cache_dir).map_err(|e| format!("create ffmpeg cache: {e}"))?;
    let cached_exe = cache_dir.join("ffmpeg.exe");
    if cached_exe.is_file() && sha256_file(&cached_exe)? == FFMPEG_EXE_SHA256 {
        fs::copy(&cached_exe, dest).map_err(|e| format!("copy cached ffmpeg: {e}"))?;
        return Ok(());
    }

    if env::var("RECKIT_SKIP_FFMPEG_FETCH").ok().as_deref() == Some("1") {
        return Err("RECKIT_SKIP_FFMPEG_FETCH=1".into());
    }

    let zip_path = cache_dir.join("ffmpeg-9.1-essentials_build.zip");
    if !(zip_path.is_file() && sha256_file(&zip_path)? == FFMPEG_ZIP_SHA256) {
        download(FFMPEG_ZIP_URL, &zip_path)?;
        let hash = sha256_file(&zip_path)?;
        if hash != FFMPEG_ZIP_SHA256 {
            let _ = fs::remove_file(&zip_path);
            return Err(format!("ffmpeg zip SHA-256 mismatch: {hash}"));
        }
    }

    extract_ffmpeg(&zip_path, &cached_exe)?;
    let exe_hash = sha256_file(&cached_exe)?;
    if exe_hash != FFMPEG_EXE_SHA256 {
        let _ = fs::remove_file(&cached_exe);
        return Err(format!("ffmpeg.exe SHA-256 mismatch: {exe_hash}"));
    }
    fs::copy(&cached_exe, dest).map_err(|e| format!("copy ffmpeg into OUT_DIR: {e}"))?;
    Ok(())
}

fn cache_dir() -> PathBuf {
    PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into())).join("ffmpeg-cache")
}

fn download(url: &str, dest: &Path) -> Result<(), String> {
    let tmp = dest.with_extension("zip.part");
    let status = Command::new("curl")
        .args(["-L", "--fail", "--retry", "3", "--retry-delay", "2", "-o"])
        .arg(&tmp)
        .arg(url)
        .status()
        .map_err(|e| format!("curl spawn: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&tmp);
        return Err(format!("curl failed with {status}"));
    }
    fs::rename(&tmp, dest).map_err(|e| format!("store downloaded zip: {e}"))?;
    Ok(())
}

fn extract_ffmpeg(zip_path: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| format!("open zip: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("read zip: {e}"))?;
    let mut entry = archive
        .by_name(FFMPEG_ZIP_ENTRY)
        .map_err(|e| format!("ffmpeg.exe missing from zip: {e}"))?;
    let tmp = dest.with_extension("exe.part");
    let mut out = File::create(&tmp).map_err(|e| format!("create ffmpeg extract: {e}"))?;
    io::copy(&mut entry, &mut out).map_err(|e| format!("extract ffmpeg.exe: {e}"))?;
    fs::rename(&tmp, dest).map_err(|e| format!("store extracted ffmpeg.exe: {e}"))?;
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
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
