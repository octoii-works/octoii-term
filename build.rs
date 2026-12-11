//! Direct build integration for official `libghostty-vt 1.1.0` static libraries.
//!
//! Zero build-dependencies: uses pure-Rust SHA-256 verification against the
//! official Ghostty `SHA256SUMS` manifest.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = "1.1.0";
const RELEASE_BASE: &str = "https://release.files.ghostty.org/libghostty-vt/1.1.0";

const XCFRAMEWORK_ARCHIVE: &str = "ghostty-vt-1.1.0.xcframework.zip";
const XCFRAMEWORK_SHA256: &str =
    "b5f38b438b152a9814ecb17b97b8303e61a56533613034f4486af4395def236a";

const WIN_X64_ARCHIVE: &str = "ghostty-vt-1.1.0-x86_64-windows-gnu.zip";
const WIN_X64_SHA256: &str =
    "60682358c929102311e06f73581359bbf2f14deeb6aa146ceb56d013755a2d7c";

const WIN_ARM64_ARCHIVE: &str = "ghostty-vt-1.1.0-aarch64-windows-gnu.zip";
const WIN_ARM64_SHA256: &str =
    "23186ef7ae9984d3a490f576694b24f8519144fefc88b4dc56192356e7e04d3e";

const SRC_ARCHIVE: &str = "libghostty-vt-1.1.0.tar.gz";
const SRC_SHA256: &str =
    "e6bc7f1299b57c74c61fbf8d8a05cc102974d0a848731dae568bb7a362eee570";

const DEPS_ARCHIVE: &str = "libghostty-vt-1.1.0-deps.tar.gz";
const DEPS_SHA256: &str =
    "a4165a3ad16193a0740eb77d1b1379d43cfd90f42d42a89bf74ce21794eb5ac8";

fn main() {
    println!("cargo:rerun-if-env-changed=GHOSTTY_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=GHOSTTY_VT_CACHE_DIR");
    println!("cargo:rerun-if-env-changed=ZIG");

    if let Ok(lib_dir) = env::var("GHOSTTY_VT_LIB_DIR") {
        let dir = PathBuf::from(lib_dir);
        let lib_name = if dir.join("libghostty-vt-fat.a").exists() {
            "ghostty-vt-fat"
        } else {
            "ghostty-vt"
        };
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static={lib_name}");
        return;
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let cache_root = cache_root();

    match target_os.as_str() {
        "macos" | "ios" => link_apple(&cache_root, &target_os, &target_arch, &target_abi),
        "windows" if target_env == "gnu" => link_windows_gnu(&cache_root, &target_arch),
        _ => link_unix_or_zig(&cache_root, &target_os, &target_arch, &target_env),
    }
}

fn cache_root() -> PathBuf {
    if let Ok(dir) = env::var("GHOSTTY_VT_CACHE_DIR") {
        return PathBuf::from(dir).join(VERSION);
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("octoii-term")
            .join(format!("libghostty-vt-{VERSION}"));
    }
    PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join(format!("libghostty-vt-{VERSION}"))
}

fn link_apple(cache_root: &Path, target_os: &str, target_arch: &str, target_abi: &str) {
    let extracted = cache_root.join("xcframework");
    let (slice, lib_file, lib_name) = match target_os {
        "macos" => ("macos-arm64_x86_64", "libghostty-vt.a", "ghostty-vt"),
        "ios" if target_abi == "sim" || target_arch == "x86_64" => (
            "ios-arm64-simulator",
            "libghostty-vt-fat.a",
            "ghostty-vt-fat",
        ),
        "ios" => ("ios-arm64", "libghostty-vt-fat.a", "ghostty-vt-fat"),
        other => panic!("unsupported Apple target_os: {other}"),
    };

    let lib_dir = extracted.join("ghostty-vt.xcframework").join(slice);
    let lib_path = lib_dir.join(lib_file);

    if !lib_path.exists() {
        let archive = download_verified(cache_root, XCFRAMEWORK_ARCHIVE, XCFRAMEWORK_SHA256);
        extract_archive(&archive, &extracted);
    }
    assert!(
        lib_path.exists(),
        "expected libghostty-vt archive at {}",
        lib_path.display()
    );
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static={lib_name}");
}

fn link_windows_gnu(cache_root: &Path, target_arch: &str) {
    let (archive_name, sha256) = match target_arch {
        "x86_64" => (WIN_X64_ARCHIVE, WIN_X64_SHA256),
        "aarch64" => (WIN_ARM64_ARCHIVE, WIN_ARM64_SHA256),
        other => panic!("unsupported Windows GNU architecture for libghostty-vt: {other}"),
    };
    let extracted = cache_root.join(format!("windows-gnu-{target_arch}"));
    if !extracted.exists() {
        let archive = download_verified(cache_root, archive_name, sha256);
        extract_archive(&archive, &extracted);
    }
    let lib_dir = find_file_parent(&extracted, "libghostty-vt.a").unwrap_or_else(|| {
        panic!(
            "libghostty-vt.a not found under extracted archive {}",
            extracted.display()
        )
    });
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=ghostty-vt");
}

fn link_unix_or_zig(cache_root: &Path, target_os: &str, target_arch: &str, target_env: &str) {
    if let Ok(output) = Command::new("pkg-config")
        .args(["--libs-only-L", "libghostty-vt"])
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for token in stdout.split_whitespace() {
            if let Some(dir) = token.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={dir}");
            }
        }
        println!("cargo:rustc-link-lib=ghostty-vt");
        return;
    }

    let zig = env::var("ZIG").unwrap_or_else(|_| "zig".to_string());
    let zig_target = format!(
        "{target_arch}-{target_os}{}",
        if target_env.is_empty() {
            String::new()
        } else {
            format!("-{target_env}")
        }
    );
    let prefix = cache_root.join(format!("zig-out-{zig_target}"));
    let lib_dir = prefix.join("lib");
    if !lib_dir.join("libghostty-vt.a").exists() {
        let src_archive = download_verified(cache_root, SRC_ARCHIVE, SRC_SHA256);
        let deps_archive = download_verified(cache_root, DEPS_ARCHIVE, DEPS_SHA256);
        let src_parent = cache_root.join("src");
        let deps_parent = cache_root.join("deps");
        if !src_parent.exists() {
            extract_archive(&src_archive, &src_parent);
        }
        if !deps_parent.exists() {
            extract_archive(&deps_archive, &deps_parent);
        }
        let src_root = src_parent.join(format!("libghostty-vt-{VERSION}"));
        let deps_root = deps_parent.join(format!("libghostty-vt-{VERSION}-deps"));
        let status = Command::new(&zig)
            .current_dir(&src_root)
            .args([
                "build",
                "-Doptimize=ReleaseFast",
                &format!("-Dtarget={zig_target}"),
                "--system",
                deps_root.to_str().expect("utf8 deps path"),
                "--prefix",
                prefix.to_str().expect("utf8 prefix path"),
            ])
            .status()
            .unwrap_or_else(|err| {
                panic!(
                    "failed to invoke `{zig}` to build libghostty-vt {VERSION} (set GHOSTTY_VT_LIB_DIR or install pkg-config libghostty-vt): {err}"
                )
            });
        assert!(status.success(), "zig build of libghostty-vt {VERSION} failed");
    }
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=ghostty-vt");
}

fn find_file_parent(root: &Path, filename: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|s| s.to_str()) == Some(filename) {
            return path.parent().map(Path::to_path_buf);
        }
        if path.is_dir()
            && let Some(found) = find_file_parent(&path, filename)
        {
            return Some(found);
        }
    }
    None
}

fn download_verified(cache_root: &Path, filename: &str, expected_sha256: &str) -> PathBuf {
    fs::create_dir_all(cache_root).expect("create libghostty-vt cache directory");
    let dest = cache_root.join(filename);
    if dest.exists() {
        if sha256_file(&dest) == expected_sha256 {
            return dest;
        }
        let _ = fs::remove_file(&dest);
    }

    let tmp = cache_root.join(format!("{filename}.part.{}", std::process::id()));
    let url = format!("{RELEASE_BASE}/{filename}");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&tmp)
        .arg(&url)
        .status()
        .unwrap_or_else(|err| panic!("failed to run curl to download {url}: {err}"));
    assert!(status.success(), "curl failed downloading {url}");

    let actual = sha256_file(&tmp);
    if actual != expected_sha256 {
        let _ = fs::remove_file(&tmp);
        panic!(
            "SHA-256 mismatch for {filename}: expected {expected_sha256}, got {actual}"
        );
    }
    let _ = fs::rename(&tmp, &dest);
    dest
}

fn extract_archive(archive: &Path, dest: &Path) {
    let parent = dest.parent().expect("dest parent");
    fs::create_dir_all(parent).expect("create extract parent");
    let staging = parent.join(format!(
        ".extract-{}-{}",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).expect("create staging dir");

    let ext = archive.extension().and_then(|s| s.to_str()).unwrap_or("");
    let status = if ext == "zip" {
        Command::new("unzip")
            .args(["-q", "-o"])
            .arg(archive)
            .arg("-d")
            .arg(&staging)
            .status()
            .or_else(|_| {
                Command::new("tar")
                    .args(["-xf"])
                    .arg(archive)
                    .arg("-C")
                    .arg(&staging)
                    .status()
            })
            .expect("unzip or tar required to extract libghostty-vt zip")
    } else {
        Command::new("tar")
            .args(["-xzf"])
            .arg(archive)
            .arg("-C")
            .arg(&staging)
            .status()
            .expect("tar required to extract libghostty-vt tarball")
    };
    assert!(status.success(), "failed to extract {}", archive.display());

    if fs::rename(&staging, dest).is_err() {
        // Another parallel build beat us to creating `dest`.
        let _ = fs::remove_dir_all(&staging);
    }
}

fn sha256_file(path: &Path) -> String {
    let mut file = File::open(path).expect("open file for sha256");
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).expect("read file for sha256");
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

// Minimal dependency-free FIPS 180-4 SHA-256 for verifying release archives in build.rs.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            let rem = 64 - self.buf_len;
            self.update(&pad[..rem]);
        }
        let pad = [0u8; 56];
        let rem = 56 - self.buf_len;
        self.update(&pad[..rem]);
        self.update(&total_bits.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&ki, &wi) in Self::K.iter().zip(&w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}
