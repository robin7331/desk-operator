//! A fake `v4l2-ctl` for tests (a Cargo example: `cargo test` builds it). std only.
//!
//! Its scenario is the folder in `$FAKE_VIDEO_DIR` (shared with the fake ffmpeg). Every call
//! appends its arguments to `v4l2.log` there: one line per call, separated by U+001F.
//!
//! * `nodes/<videoN>/info`: what `--info` prints for `-d /dev/videoN` (a node without a folder
//!   fails like the real program: "Cannot open device …, exiting.")
//! * `nodes/<videoN>/ctrls`: what `--list-ctrls-menus` prints; `--get-ctrl` answers from it and
//!   `--set-ctrl` accepts only its names
//! * `nodes/<videoN>/kept`: `name=value` lines that `--set-ctrl` stored; they replace the values
//!   in `ctrls`
//! * `nodes/<videoN>/formats`: what `--list-formats-ext` prints
//! * `behaviour`: `key=value` lines: `slow=N` (every call takes N ms), `set=fail` (`--set-ctrl`
//!   fails like a device that refuses a value)

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::Duration;

fn dir() -> PathBuf {
    match std::env::var_os("FAKE_VIDEO_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            eprintln!("fake v4l2-ctl: FAKE_VIDEO_DIR is not set");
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

/// `name` and `value` of a control line (`brightness 0x… (int) : … value=50 …`).
fn control_of(line: &str) -> Option<(String, Option<String>)> {
    let (head, rest) = line.trim().split_once(" : ")?;
    let name = head.split_whitespace().next()?.to_string();
    let value = rest
        .split_whitespace()
        .find_map(|f| f.strip_prefix("value="))
        .map(String::from);
    Some((name, value))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = dir();
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("v4l2.log"))
    {
        let _ = writeln!(log, "{}", args.join("\u{1f}"));
    }
    let b = behaviour(&dir);
    if let Some(ms) = b.get("slow").and_then(|s| s.parse().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    if args.iter().any(|a| a == "--version") {
        println!("v4l2-ctl 1.30.1-fake");
        return;
    }
    let mut node = None;
    let mut it = args.iter();
    let mut ops = Vec::new();
    while let Some(a) = it.next() {
        if a == "-d" {
            node = it.next().cloned();
        } else {
            ops.push(a.clone());
        }
    }
    let Some(node) = node else {
        eprintln!("fake v4l2-ctl: no -d");
        exit(64);
    };
    let name = Path::new(&node)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nd = dir.join("nodes").join(&name);
    if !nd.is_dir() {
        eprintln!("Cannot open device {node}, exiting.");
        exit(1);
    }
    let read = |f: &str| std::fs::read_to_string(nd.join(f)).unwrap_or_default();
    let kept: HashMap<String, String> = read("kept")
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let ctrls = read("ctrls");
    // The controls with what was kept.
    let current: Vec<(String, String)> = ctrls
        .lines()
        .filter_map(control_of)
        .map(|(n, v)| {
            let v = kept.get(&n).cloned().or(v).unwrap_or_default();
            (n, v)
        })
        .collect();
    for op in ops {
        if op == "--info" {
            print!("{}", read("info"));
        } else if op == "--list-formats-ext" {
            print!("{}", read("formats"));
        } else if op == "--list-ctrls-menus" {
            for line in ctrls.lines() {
                match control_of(line) {
                    Some((n, Some(old))) if kept.contains_key(&n) => {
                        println!(
                            "{}",
                            line.replacen(
                                &format!("value={old}"),
                                &format!("value={}", kept[&n]),
                                1
                            )
                        );
                    }
                    _ => println!("{line}"),
                }
            }
        } else if let Some(list) = op.strip_prefix("--get-ctrl=") {
            for n in list.split(',') {
                match current.iter().find(|(c, _)| c == n) {
                    Some((_, v)) => println!("{n}: {v}"),
                    None => {
                        eprintln!("unknown control '{n}'");
                        exit(1);
                    }
                }
            }
        } else if let Some(list) = op.strip_prefix("--set-ctrl=") {
            let mut now = kept.clone();
            for pair in list.split(',') {
                let Some((n, v)) = pair.split_once('=') else {
                    eprintln!("control '{pair}' without '='");
                    exit(1);
                };
                if !current.iter().any(|(c, _)| c == n) {
                    eprintln!("unknown control '{n}'");
                    exit(1);
                }
                now.insert(n.to_string(), v.to_string());
            }
            if b.get("set").map(String::as_str) == Some("fail") {
                eprintln!("VIDIOC_S_EXT_CTRLS: failed: Input/output error");
                eprintln!("error 5 setting control");
                exit(1);
            }
            let mut text = String::new();
            let mut keys: Vec<&String> = now.keys().collect();
            keys.sort();
            for k in keys {
                text.push_str(&format!("{k}={}\n", now[k]));
            }
            let _ = std::fs::write(nd.join("kept"), text);
        } else {
            eprintln!("fake v4l2-ctl: unknown option {op}");
            exit(64);
        }
    }
}
