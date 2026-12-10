//! A fake `ffmpeg` for tests (a Cargo example: `cargo test` builds it). std only.
//!
//! Its scenario is the folder in `$FAKE_VIDEO_DIR` (shared with the fake v4l2-ctl). Every call
//! appends its arguments to `ffmpeg.log` (one line per call, separated by U+001F) and its pid to
//! `ffmpeg.pids`.
//!
//! What it does follows its arguments, like the real program:
//! * `-version`: a version line.
//! * `-i /dev/videoN` (a camera): the node must have a folder `nodes/videoN`, else it fails with
//!   "No such file or directory". One process at a time opens a node (`busy-videoN`, holding the
//!   pid of the one that has it): a second fails with "Device or resource busy".
//!   * output `pipe:1`: small valid JPEGs on stdout (`fps` per second, default 60), each with its
//!     number in the data; endlessly, or `frames=N` of them, then it exits 0.
//!   * `-frames:v 1` and a file: one image (PNG signature for `-c:v png`, else a JPEG).
//!   * `-t <s>` and a file: a recording: `FAKEVIDEO <muxer>` then `rate` bytes per second
//!     (default 100000) in 50 ms steps for `<s>` seconds, or until `q` arrives on stdin.
//! * `-i pipe:0`: reads stdin to its end, counts the JPEGs in it, and writes `FAKEVIDEO <muxer>
//!   frames=<n>` (a recording) or a PNG (`-c:v png`) to the file.
//!
//! `behaviour` (`key=value` lines): `open=busy|missing|denied` (opening a camera fails like
//! that), `fps=N`, `frames=N`, `stall=1` (a camera sends nothing), `rate=N`, `fail=1` (any run
//! fails after opening with "Invalid argument").

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn dir() -> PathBuf {
    match std::env::var_os("FAKE_VIDEO_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            eprintln!("fake ffmpeg: FAKE_VIDEO_DIR is not set");
            exit(70);
        }
    }
}

fn behaviour(dir: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(dir.join("behaviour"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// A small baseline-looking JPEG whose entropy data holds `n` (with a stuffed `FF 00`).
pub fn jpeg(n: u32) -> Vec<u8> {
    let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    j.extend(b"JFIF\0");
    j.extend([0x01, 0x01, 0x00, 0x00, 0x48, 0x00, 0x48, 0x00, 0x00]);
    j.extend([0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02]);
    j.extend([0xFF, 0xDA, 0x00, 0x03, 0x01]);
    j.extend(n.to_be_bytes());
    j.extend([0xFF, 0x00, 0x55, 0xAA]);
    j.extend([0xFF, 0xD9]);
    j
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake png";

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Take the node like a camera: one process at a time.
fn claim(dir: &Path, name: &str) -> Option<PathBuf> {
    let lock = dir.join(format!("busy-{name}"));
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return Some(lock);
            }
            Err(_) => {
                let holder: Option<u32> = std::fs::read_to_string(&lock)
                    .ok()
                    .and_then(|s| s.trim().parse().ok());
                match holder {
                    Some(pid) if alive(pid) => return None,
                    _ => {
                        let _ = std::fs::remove_file(&lock);
                    }
                }
            }
        }
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = dir();
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ffmpeg.log"))
    {
        let _ = writeln!(log, "{}", args.join("\u{1f}"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ffmpeg.pids"))
    {
        let _ = writeln!(f, "{}", std::process::id());
    }
    if args.iter().any(|a| a == "-version") {
        println!("ffmpeg version 9.0-fake Copyright (c) the fake");
        return;
    }
    let b = behaviour(&dir);
    let num = |k: &str, d: f64| b.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let after = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let input = after("-i").unwrap_or_default();
    let output = args.last().cloned().unwrap_or_default();
    let muxer = after("-f").map(|_| {
        // The last -f is the output's.
        let i = args.iter().rposition(|a| a == "-f").unwrap_or(0);
        args.get(i + 1).cloned().unwrap_or_default()
    });
    let png = after("-c:v").as_deref() == Some("png")
        || args.windows(2).any(|w| w[0] == "-c:v" && w[1] == "png");

    if input == "pipe:0" {
        let mut data = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut data);
        let frames = data.windows(3).filter(|w| *w == [0xFF, 0xD8, 0xFF]).count();
        let body = if png {
            PNG.to_vec()
        } else {
            format!("FAKEVIDEO {} frames={frames}\n", muxer.unwrap_or_default()).into_bytes()
        };
        if std::fs::write(&output, body).is_err() {
            eprintln!("{output}: cannot write");
            exit(1);
        }
        return;
    }

    let Some(name) = input.strip_prefix("/dev/").map(String::from) else {
        eprintln!("fake ffmpeg: unknown input {input}");
        exit(64);
    };
    match b.get("open").map(String::as_str) {
        Some("busy") => {
            eprintln!("[video4linux2,v4l2 @ 0x1] ioctl(VIDIOC_STREAMON): Device or resource busy");
            eprintln!("{input}: Device or resource busy");
            exit(1);
        }
        Some("missing") => {
            eprintln!(
                "[video4linux2,v4l2 @ 0x1] Cannot open video device {input}: No such file or directory"
            );
            eprintln!("Error opening input file {input}.");
            exit(1);
        }
        Some("denied") => {
            eprintln!(
                "[video4linux2,v4l2 @ 0x1] Cannot open video device {input}: Permission denied"
            );
            exit(1);
        }
        _ => {}
    }
    if !dir.join("nodes").join(&name).is_dir() {
        eprintln!(
            "[video4linux2,v4l2 @ 0x1] Cannot open video device {input}: No such file or directory"
        );
        exit(1);
    }
    let Some(lock) = claim(&dir, &name) else {
        eprintln!("[video4linux2,v4l2 @ 0x1] ioctl(VIDIOC_STREAMON): Device or resource busy");
        eprintln!("{input}: Device or resource busy");
        exit(1);
    };
    let release = || {
        let _ = std::fs::remove_file(&lock);
    };
    if b.contains_key("fail") {
        eprintln!("[video4linux2,v4l2 @ 0x1] ioctl(VIDIOC_S_FMT): Invalid argument");
        release();
        exit(1);
    }
    // `q` (or the end of stdin) stops it.
    let quit = Arc::new(AtomicBool::new(false));
    {
        let quit = quit.clone();
        std::thread::spawn(move || {
            let mut byte = [0u8; 1];
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut byte) {
                    Ok(1) if byte[0] == b'q' => break,
                    Ok(1) => {}
                    _ => break,
                }
            }
            quit.store(true, Ordering::SeqCst);
        });
    }
    if output == "pipe:1" {
        if b.contains_key("stall") {
            while !quit.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            release();
            return;
        }
        let fps = num("fps", 60.0);
        let limit = b.get("frames").and_then(|v| v.parse::<u32>().ok());
        let mut out = std::io::stdout().lock();
        let mut n = 0u32;
        while !quit.load(Ordering::SeqCst) && limit.is_none_or(|l| n < l) {
            if out.write_all(&jpeg(n)).and_then(|()| out.flush()).is_err() {
                break;
            }
            n += 1;
            std::thread::sleep(Duration::from_secs_f64(1.0 / fps));
        }
        release();
        return;
    }
    if after("-frames:v").as_deref() == Some("1") {
        std::thread::sleep(Duration::from_millis(30));
        let body = if png { PNG.to_vec() } else { jpeg(7) };
        let ok = std::fs::write(&output, body).is_ok();
        release();
        if !ok {
            eprintln!("{output}: cannot write");
            exit(1);
        }
        return;
    }
    if let Some(t) = after("-t").and_then(|t| t.parse::<f64>().ok()) {
        let rate = num("rate", 100_000.0);
        let Ok(mut f) = std::fs::File::create(&output) else {
            eprintln!("{output}: cannot write");
            release();
            exit(1);
        };
        let _ = writeln!(f, "FAKEVIDEO {}", muxer.unwrap_or_default());
        let start = Instant::now();
        let step = Duration::from_millis(50);
        while start.elapsed().as_secs_f64() < t && !quit.load(Ordering::SeqCst) {
            let _ = f.write_all(&vec![0u8; (rate * 0.05) as usize]);
            std::thread::sleep(step);
        }
        let _ = writeln!(f, "END");
        release();
        return;
    }
    eprintln!("fake ffmpeg: nothing to do with {args:?}");
    release();
    exit(64);
}
