//! Video cameras (V4L2) as a connection kind: desk runs `v4l2-ctl` (controls, formats, what a
//! node is) and `ffmpeg` (still images, recordings, live streams) as child processes. Nothing is
//! bundled or linked.
//!
//! * A **backend** is that pair of programs: the implicit `video` (both found on PATH), or a
//!   provider `kind = "video"` naming its own `v4l2_ctl` and `ffmpeg`.
//! * A **binding** names the camera: `video = { usb_vid, usb_pid, serial_number, usb_path,
//!   device, backend }` on a script binding of any capability, like `port`. The model gives the
//!   USB ids; which unit (`serial_number`, `usb_path`, `device`) and `backend` are per bench.
//!   `/dev/videoN` numbers change between boots, so a camera is found through sysfs
//!   (`/sys/class/video4linux`), and only its node with the Video Capture capability is used
//!   (not the metadata node next to it).
//! * The driver script uses `ctx.video` (`src/script/video.rs`). The core builds every command
//!   line, one checked argument per element, no shell: a script never passes raw arguments, a
//!   path or a program.
//! * When the device's stream runs in the daemon, a command for the same device may run beside
//!   it (`Connections::beside_stream`): controls and formats still go to the camera, which allows
//!   that while it streams, but a still image or a recording takes the frames of the running
//!   stream (a [`Tap`]) instead of opening the camera, which serves one stream at a time.
//!
//! V4L2 is Linux only: elsewhere every camera call fails with a clear error.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::capture::Output;
use crate::config::ProviderConfig;
use crate::error::{DeskError, Result};
use crate::providers::BuildContext;
use crate::stream::{Item, MJPEG, StreamOutput, Tap};

/// The provider kind of a video backend.
pub const KIND: &str = "video";
/// The backend that exists without configuration: `v4l2-ctl` and `ffmpeg` on PATH.
pub const IMPLICIT: &str = "video";
pub const V4L2_CTL: &str = "v4l2-ctl";
pub const FFMPEG: &str = "ffmpeg";
/// Timeout of the short queries (info, controls, formats, get, set) unless the provider sets one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a still image may take by default: opening the camera, the frames it skips, one
/// frame.
pub const GRAB_TIMEOUT: Duration = Duration::from_secs(15);
/// What a recording may take beyond its duration: opening the camera, finishing the file.
const RECORD_SLACK: Duration = Duration::from_secs(20);
/// How long ffmpeg gets to finish a file after `q` (or the end of its input).
const FINISH: Duration = Duration::from_secs(5);
/// The sysfs root (`/sys`); `$DESK_SYSFS_ROOT` replaces it in tests.
const SYSFS_ENV: &str = "DESK_SYSFS_ROOT";
/// The most of stdout a query keeps, and of stderr an error message.
const MAX_STDOUT: usize = 1 << 20;
const MAX_STDERR: usize = 64 * 1024;
/// How much of a pipe is read at once.
const READ_CHUNK: usize = 256 * 1024;
/// The hint of a missing program.
const MISSING_HINT: &str = "install v4l-utils (v4l2-ctl) and ffmpeg from your package manager, or set `v4l2_ctl` and `ffmpeg` in [providers.<id>] kind = \"video\" (docs/video.md)";

// ---------------------------------------------------------------------------------------------
// The binding

/// `video = { usb_vid, usb_pid, serial_number, usb_path, device, backend }` of a script binding.
/// Every given field must match.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VideoSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_vid: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_pid: Option<u16>,
    /// The USB serial number (per bench).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    /// The USB device's place in sysfs, e.g. `3-2.1`: the physical port (per bench).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_path: Option<String>,
    /// A device node: `/dev/video2`, or a stable link like `/dev/v4l/by-id/…` (per bench).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The backend (provider id) to run it with (per bench).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

/// The keys a model may give (the others are per bench).
pub const MODEL_KEYS: &[&str] = &["usb_vid", "usb_pid"];
const KEYS: &str = "usb_vid, usb_pid, serial_number, usb_path, device, backend";

fn valid_text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}

fn valid_usb_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == '.')
}

impl TryFrom<toml::Table> for VideoSpec {
    type Error = String;

    fn try_from(t: toml::Table) -> std::result::Result<Self, String> {
        let mut spec = VideoSpec::default();
        for (k, v) in t {
            match (k.as_str(), v) {
                ("usb_vid" | "usb_pid", toml::Value::Integer(i)) => {
                    let id = u16::try_from(i)
                        .map_err(|_| format!("video.{k} must be 0..=0xFFFF, got {i}"))?;
                    if k == "usb_vid" {
                        spec.usb_vid = Some(id);
                    } else {
                        spec.usb_pid = Some(id);
                    }
                }
                ("usb_vid" | "usb_pid", _) => {
                    return Err(format!("video.{k} must be a number, e.g. 0x1234"));
                }
                ("serial_number", toml::Value::String(s)) if valid_text(&s) => {
                    spec.serial_number = Some(s);
                }
                ("usb_path", toml::Value::String(s)) if valid_usb_path(&s) => {
                    spec.usb_path = Some(s);
                }
                ("usb_path", _) => {
                    return Err(
                        "video.usb_path must be the USB device's sysfs name, like \"3-2.1\" \
                         (`desk provider endpoints video` shows it)"
                            .into(),
                    );
                }
                ("device", toml::Value::String(s)) if valid_text(&s) && s.starts_with('/') => {
                    spec.device = Some(s);
                }
                ("device", _) => {
                    return Err(
                        "video.device must be an absolute device path like \"/dev/video2\" or \
                         \"/dev/v4l/by-id/…\""
                            .into(),
                    );
                }
                ("backend", toml::Value::String(s)) if crate::config::valid_id(&s) => {
                    spec.backend = Some(s);
                }
                ("serial_number" | "backend", _) => {
                    return Err(format!(
                        "video.{k} must be a string without control characters"
                    ));
                }
                (other, _) => {
                    return Err(format!("unknown key `video.{other}` (allowed: {KEYS})"));
                }
            }
        }
        Ok(spec)
    }
}

impl std::fmt::Display for VideoSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if let Some(d) = &self.device {
            parts.push(d.clone());
        }
        match (self.usb_vid, self.usb_pid) {
            (Some(v), Some(p)) => parts.push(format!("usb {v:04x}:{p:04x}")),
            (Some(v), None) => parts.push(format!("usb vid {v:04x}")),
            (None, Some(p)) => parts.push(format!("usb pid {p:04x}")),
            (None, None) => {}
        }
        if let Some(s) = &self.serial_number {
            parts.push(format!("serial {s}"));
        }
        if let Some(p) = &self.usb_path {
            parts.push(format!("usb path {p}"));
        }
        if parts.is_empty() {
            parts.push("any camera".into());
        }
        write!(f, "video {}", parts.join(", "))?;
        if let Some(b) = &self.backend {
            write!(f, " via {b}")?;
        }
        Ok(())
    }
}

/// Check a model's `video` table: only `usb_vid` and `usb_pid`; nothing per bench.
pub fn check_model_table(t: &toml::Value) -> std::result::Result<(), String> {
    let toml::Value::Table(t) = t else {
        return Err("`video` must be a table like { usb_vid = 0x1234, usb_pid = 0x5678 }".into());
    };
    for k in t.keys() {
        if !MODEL_KEYS.contains(&k.as_str()) {
            return Err(match k.as_str() {
                "serial_number" | "usb_path" | "device" | "backend" => format!(
                    "`video.{k}` is per bench: it belongs in the user's desk.toml, not in a model"
                ),
                other => format!("unknown key `video.{other}` (a model gives: usb_vid, usb_pid)"),
            });
        }
    }
    VideoSpec::try_from(t.clone()).map(drop)
}

// ---------------------------------------------------------------------------------------------
// Backends

/// One program of a backend.
#[derive(Debug, Clone)]
pub struct Program {
    /// The program (resolved), or what was looked for.
    pub path: PathBuf,
    pub found: bool,
    name: &'static str,
}

/// The programs desk runs for cameras.
#[derive(Debug, Clone)]
pub struct Backend {
    pub id: String,
    pub v4l2_ctl: Program,
    pub ffmpeg: Program,
    pub timeout: Duration,
    /// The implicit backend (no `[providers.video]`).
    pub implicit: bool,
}

/// Look `name` up on PATH (with `.exe` on Windows).
fn on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(&paths)
        .filter(|d| !d.as_os_str().is_empty())
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| p.is_file())
}

impl Program {
    fn on_path(name: &'static str) -> Program {
        match on_path(name) {
            Some(path) => Program {
                path,
                found: true,
                name,
            },
            None => Program {
                path: PathBuf::from(name),
                found: false,
                name,
            },
        }
    }
}

/// Whether V4L2 cameras work on this system.
pub fn supported() -> bool {
    cfg!(target_os = "linux")
}

fn unsupported(provider: &str) -> DeskError {
    DeskError::ProviderUnreachable {
        provider: provider.to_string(),
        message: format!(
            "video cameras (V4L2) work on Linux only; this is {}",
            std::env::consts::OS
        ),
        hint: None,
    }
}

impl Backend {
    /// The implicit backend: `v4l2-ctl` and `ffmpeg` on PATH.
    pub fn implicit() -> Backend {
        Backend {
            id: IMPLICIT.into(),
            v4l2_ctl: Program::on_path(V4L2_CTL),
            ffmpeg: Program::on_path(FFMPEG),
            timeout: DEFAULT_TIMEOUT,
            implicit: true,
        }
    }

    /// A `[providers.<id>] kind = "video"`: `v4l2_ctl` and `ffmpeg` (relative to the config
    /// folder, `~/` expanded; default: on PATH) and `timeout` for the short queries.
    pub fn configured(id: &str, cfg: &ProviderConfig, ctx: &BuildContext) -> Result<Backend> {
        let p = crate::providers::Params::new(&cfg.settings, format!("provider `{id}`"));
        p.only(&["v4l2_ctl", "ffmpeg", "timeout"])?;
        let timeout = p.duration("timeout")?.unwrap_or(DEFAULT_TIMEOUT);
        let program = |key: &str, name: &'static str| -> Result<Program> {
            match p.str(key)? {
                None => Ok(Program::on_path(name)),
                Some(s) if s.trim().is_empty() => Err(DeskError::ConfigInvalid(format!(
                    "provider `{id}`: `{key}` is empty"
                ))),
                Some(s) => {
                    let path = ctx.resolve_path(s);
                    let found = path.is_file();
                    Ok(Program { path, found, name })
                }
            }
        };
        Ok(Backend {
            id: id.into(),
            v4l2_ctl: program("v4l2_ctl", V4L2_CTL)?,
            ffmpeg: program("ffmpeg", FFMPEG)?,
            timeout,
            implicit: ctx.implicit,
        })
    }

    fn missing(&self, p: &Program) -> DeskError {
        let how = if self.implicit {
            "on PATH".to_string()
        } else {
            format!("at {}", p.path.display())
        };
        DeskError::ProviderUnreachable {
            provider: self.id.clone(),
            message: format!("{} not found {how}", p.name),
            hint: Some(MISSING_HINT),
        }
    }

    fn command(&self, p: &Program, args: &[OsString]) -> Result<tokio::process::Command> {
        if !supported() {
            return Err(unsupported(&self.id));
        }
        if !p.found {
            return Err(self.missing(p));
        }
        let mut c = tokio::process::Command::new(&p.path);
        c.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(c)
    }

    fn spawn(&self, p: &Program, args: &[OsString]) -> Result<tokio::process::Child> {
        let mut cmd = self.command(p, args)?;
        cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                self.missing(p)
            } else {
                DeskError::ProviderUnreachable {
                    provider: self.id.clone(),
                    message: format!("cannot run {}: {e}", p.path.display()),
                    hint: None,
                }
            }
        })
    }

    /// Run `v4l2-ctl` with `args` to its end (killed at the backend's timeout); its stdout.
    pub async fn v4l2(&self, node: &str, args: &[&str]) -> Result<String> {
        let mut all: Vec<OsString> = Vec::new();
        if !node.is_empty() {
            all.push("-d".into());
            all.push(node.into());
        }
        all.extend(args.iter().map(OsString::from));
        let child = self.spawn(&self.v4l2_ctl, &all)?;
        let what = format!("`v4l2-ctl {}` ({})", args_text(&all), self.id);
        let ran = finish(child, self.timeout).await;
        match ran {
            Some(Ok(r)) if r.ok && !r.stderr.contains(": failed:") => Ok(r.stdout),
            Some(Ok(r)) => Err(classify(
                node,
                &format!("{what} failed: {}", r.error_text()),
                &self.id,
            )),
            Some(Err(e)) => Err(DeskError::Internal(format!("waiting for v4l2-ctl: {e}"))),
            None => Err(DeskError::Timeout {
                what: format!("v4l2-ctl {what}"),
                after: self.timeout,
            }),
        }
    }

    /// The first line of `v4l2-ctl --version` and of `ffmpeg -version`.
    pub async fn versions(&self) -> Result<(String, String)> {
        let v4l2 = self.v4l2("", &["--version"]).await?;
        let args: Vec<OsString> = vec!["-hide_banner".into(), "-version".into()];
        let child = self.spawn(&self.ffmpeg, &args)?;
        let ff = match finish(child, self.timeout).await {
            Some(Ok(r)) if r.ok => r.stdout,
            Some(Ok(r)) => {
                return Err(DeskError::ProviderUnreachable {
                    provider: self.id.clone(),
                    message: format!("`ffmpeg -version` failed: {}", r.error_text()),
                    hint: None,
                });
            }
            Some(Err(e)) => return Err(DeskError::Internal(format!("waiting for ffmpeg: {e}"))),
            None => {
                return Err(DeskError::Timeout {
                    what: "ffmpeg -version".into(),
                    after: self.timeout,
                });
            }
        };
        let first = |s: &str| {
            s.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("unknown version")
                .to_string()
        };
        Ok((first(&v4l2), first(&ff)))
    }
}

/// Every video backend by id: a configured `kind = "video"`, or the implicit `video`.
pub fn backend(
    configs: &indexmap::IndexMap<String, ProviderConfig>,
    base_dir: &Path,
    id: &str,
) -> Result<Backend> {
    let configured = BuildContext {
        base_dir,
        implicit: false,
    };
    match configs.get(id) {
        Some(cfg) if cfg.kind == KIND => Backend::configured(id, cfg, &configured),
        Some(cfg) => Err(DeskError::ConfigInvalid(format!(
            "provider `{id}` is a `{}` provider, not a video backend (kind = \"video\")",
            cfg.kind
        ))),
        None if crate::providers::kind_of(id, configs) == Some(KIND) => Ok(Backend::implicit()),
        None => Err(DeskError::ConfigInvalid(format!(
            "no video backend `{id}`: define `[providers.{id}] kind = \"video\"`, or use the \
             implicit `{IMPLICIT}` (v4l2-ctl and ffmpeg on PATH)"
        ))),
    }
}

/// The backend of a binding: its `backend`, else `video` (configured or implicit).
pub fn resolve(
    configs: &indexmap::IndexMap<String, ProviderConfig>,
    base_dir: &Path,
    spec: &VideoSpec,
) -> Result<Backend> {
    backend(
        configs,
        base_dir,
        spec.backend.as_deref().unwrap_or(IMPLICIT),
    )
}

// ---------------------------------------------------------------------------------------------
// Running programs

struct Ran {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn error_text(&self) -> String {
        let mut text = clean(&self.stderr);
        if text.is_empty() {
            text = clean(&self.stdout);
        }
        if text.is_empty() {
            text = "no message".into();
        }
        match self.code {
            Some(c) => format!("{text} (exit {c})"),
            None => format!("{text} (killed by a signal)"),
        }
    }
}

/// The last few meaningful lines of a program's output, for an error message.
fn clean(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(6);
    let mut s = lines[start..].join("\n");
    if s.len() > 2000 {
        let mut cut = s.len() - 2000;
        while !s.is_char_boundary(cut) {
            cut += 1;
        }
        s = format!("…{}", &s[cut..]);
    }
    s
}

fn args_text(args: &[OsString]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read a pipe to its end, keeping at most `max` bytes (the head, or the tail with `tail`).
async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    max: usize,
    tail: bool,
) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tail {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > max {
                        buf.drain(..buf.len() - max);
                    }
                } else if buf.len() < max {
                    let room = max - buf.len();
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Wait for a short program (stdin closed, stdout and stderr read). `None`: it was killed at
/// `timeout`.
async fn finish(
    mut child: tokio::process::Child,
    timeout: Duration,
) -> Option<std::io::Result<Ran>> {
    drop(child.stdin.take());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let work = async {
        let (out, err) = tokio::join!(
            read_bounded(stdout, MAX_STDOUT, false),
            read_bounded(stderr, MAX_STDERR, true)
        );
        let status = child.wait().await;
        status.map(|s| Ran {
            ok: s.success(),
            code: s.code(),
            stdout: out,
            stderr: err,
        })
    };
    let r = tokio::time::timeout(timeout, work).await.ok();
    if r.is_none() {
        let _ = child.kill().await;
    }
    r
}

/// Known failures in a program's text: busy, missing, no permission.
fn classify(node: &str, text: &str, backend: &str) -> DeskError {
    let lower = text.to_ascii_lowercase();
    let endpoint = if node.is_empty() {
        backend.to_string()
    } else {
        node.to_string()
    };
    if lower.contains("device or resource busy") {
        return DeskError::EndpointUnavailable {
            endpoint,
            message: format!(
                "the camera is busy: another program uses it (a viewer, a video call; close it \
                 and try again): {text}"
            ),
        };
    }
    if lower.contains("permission denied") {
        return DeskError::EndpointUnavailable {
            endpoint,
            message: format!(
                "no permission to open the camera (is your user in the `video` group?): {text}"
            ),
        };
    }
    if lower.contains("no such file or directory")
        || lower.contains("no such device")
        || lower.contains("cannot open device")
    {
        return DeskError::EndpointUnavailable {
            endpoint,
            message: format!("the camera is gone (unplugged?): {text}"),
        };
    }
    DeskError::ScriptFailed(text.to_string())
}

// ---------------------------------------------------------------------------------------------
// Finding cameras

/// A video node as sysfs shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Node {
    /// `/dev/video2`.
    pub node: String,
    /// sysfs `name`: usually the card.
    pub name: String,
    pub usb_vid: Option<u16>,
    pub usb_pid: Option<u16>,
    pub serial_number: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    /// The USB device's sysfs name, e.g. `3-2.1`.
    pub usb_path: Option<String>,
}

/// What `v4l2-ctl --info` says about a node.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Info {
    pub driver: String,
    pub card: String,
    pub bus_info: String,
    /// The node itself captures video (Device Caps has Video Capture), unlike a metadata node.
    pub capture: bool,
}

/// A camera: a node that captures video, with what sysfs and v4l2-ctl say about it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Camera {
    #[serde(flatten)]
    pub node: Node,
    pub card: String,
    pub driver: String,
    pub bus_info: String,
}

fn sysfs_root() -> PathBuf {
    std::env::var_os(SYSFS_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"))
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn hex_id(p: &Path) -> Option<u16> {
    read_trim(p).and_then(|s| u16::from_str_radix(&s, 16).ok())
}

/// Every video node in sysfs, sorted by number (`video2` before `video10`).
pub fn nodes() -> Result<Vec<Node>> {
    if !supported() {
        return Err(unsupported(IMPLICIT));
    }
    let class = sysfs_root().join("class").join("video4linux");
    let entries = match std::fs::read_dir(&class) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(DeskError::Internal(format!(
                "cannot list {}: {e}",
                class.display()
            )));
        }
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        if !file.starts_with("video") {
            continue;
        }
        let dir = e.path();
        let mut n = Node {
            node: format!("/dev/{file}"),
            name: read_trim(&dir.join("name")).unwrap_or_default(),
            usb_vid: None,
            usb_pid: None,
            serial_number: None,
            manufacturer: None,
            product: None,
            usb_path: None,
        };
        // `device` is the USB interface; its parent the USB device.
        if let Some(usb) = std::fs::canonicalize(dir.join("device"))
            .ok()
            .and_then(|i| i.parent().map(Path::to_path_buf))
            && usb.join("idVendor").is_file()
        {
            n.usb_vid = hex_id(&usb.join("idVendor"));
            n.usb_pid = hex_id(&usb.join("idProduct"));
            n.serial_number = read_trim(&usb.join("serial"));
            n.manufacturer = read_trim(&usb.join("manufacturer"));
            n.product = read_trim(&usb.join("product"));
            n.usb_path = usb.file_name().map(|f| f.to_string_lossy().into_owned());
        }
        out.push(n);
    }
    let number = |n: &Node| -> u64 {
        n.node
            .trim_start_matches("/dev/video")
            .parse()
            .unwrap_or(u64::MAX)
    };
    out.sort_by_key(number);
    Ok(out)
}

/// `v4l2-ctl --info`: the driver, card, bus and whether the node captures video (its Device Caps,
/// or Capabilities when there are none).
pub fn parse_info(text: &str) -> Info {
    let mut info = Info::default();
    let mut caps: Vec<String> = Vec::new();
    let mut device_caps: Option<Vec<String>> = None;
    // Which list the indented lines belong to: 1 Capabilities, 2 Device Caps.
    let mut list = 0;
    for line in text.lines() {
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if let Some((k, v)) = t.split_once(':')
            && indent <= 1
        {
            let (k, v) = (k.trim(), v.trim());
            list = 0;
            match k {
                "Driver name" if info.driver.is_empty() => info.driver = v.to_string(),
                "Card type" if info.card.is_empty() => info.card = v.to_string(),
                "Bus info" if info.bus_info.is_empty() => info.bus_info = v.to_string(),
                "Capabilities" if caps.is_empty() => list = 1,
                "Device Caps" if device_caps.is_none() => {
                    device_caps = Some(Vec::new());
                    list = 2;
                }
                _ => {}
            }
            continue;
        }
        if indent == 0 {
            list = 0;
            continue;
        }
        match list {
            1 => caps.push(t.to_string()),
            2 => {
                if let Some(d) = device_caps.as_mut() {
                    d.push(t.to_string());
                }
            }
            _ => {}
        }
    }
    let caps = device_caps.unwrap_or(caps);
    info.capture = caps
        .iter()
        .any(|c| c == "Video Capture" || c == "Video Capture Multiplanar");
    info
}

impl Backend {
    /// What a node is.
    pub async fn info(&self, node: &str) -> Result<Info> {
        Ok(parse_info(&self.v4l2(node, &["--info"]).await?))
    }

    /// Every camera (a node that captures video).
    pub async fn cameras(&self) -> Result<Vec<Camera>> {
        let mut out = Vec::new();
        for n in nodes()? {
            let info = match self.info(&n.node).await {
                Ok(i) => i,
                // A node that went away or that this user may not open: not listed.
                Err(DeskError::EndpointUnavailable { .. }) => continue,
                Err(e) => return Err(e),
            };
            if info.capture {
                out.push(Camera {
                    node: n,
                    card: info.card,
                    driver: info.driver,
                    bus_info: info.bus_info,
                });
            }
        }
        Ok(out)
    }

    /// The one camera a binding names.
    pub async fn locate(&self, spec: &VideoSpec) -> Result<Camera> {
        let ids_match = |n: &Node| {
            spec.usb_vid.is_none_or(|x| n.usb_vid == Some(x))
                && spec.usb_pid.is_none_or(|x| n.usb_pid == Some(x))
                && spec
                    .serial_number
                    .as_ref()
                    .is_none_or(|x| n.serial_number.as_ref() == Some(x))
                && spec
                    .usb_path
                    .as_ref()
                    .is_none_or(|x| n.usb_path.as_ref() == Some(x))
        };
        let all = nodes()?;
        if let Some(device) = &spec.device {
            // A link like /dev/v4l/by-id/… names its node.
            let real = std::fs::canonicalize(device).unwrap_or_else(|_| PathBuf::from(device));
            let name = real
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(n) = all.into_iter().find(|n| n.node == format!("/dev/{name}")) else {
                return Err(DeskError::EndpointUnavailable {
                    endpoint: device.clone(),
                    message: "no such video device (is the camera plugged in? `desk provider \
                              endpoints video` lists the cameras)"
                        .into(),
                });
            };
            if !ids_match(&n) {
                return Err(DeskError::EndpointUnavailable {
                    endpoint: device.clone(),
                    message: format!(
                        "this is {}, but the binding expects {spec} (another camera on that node?)",
                        describe_node(&n)
                    ),
                });
            }
            let info = self.info(&n.node).await?;
            if !info.capture {
                return Err(DeskError::EndpointUnavailable {
                    endpoint: device.clone(),
                    message: format!(
                        "{} doesn't capture video (a metadata node?); `desk provider endpoints \
                         video` lists the camera nodes",
                        n.node
                    ),
                });
            }
            return Ok(Camera {
                node: n,
                card: info.card,
                driver: info.driver,
                bus_info: info.bus_info,
            });
        }
        let mut found = Vec::new();
        for n in all.into_iter().filter(ids_match) {
            let info = match self.info(&n.node).await {
                Ok(i) => i,
                Err(DeskError::EndpointUnavailable { .. }) => continue,
                Err(e) => return Err(e),
            };
            if info.capture {
                found.push(Camera {
                    node: n,
                    card: info.card,
                    driver: info.driver,
                    bus_info: info.bus_info,
                });
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(DeskError::EndpointUnavailable {
                endpoint: spec.to_string(),
                message: "no camera matches (is it plugged in? `desk provider endpoints video` \
                          lists the cameras)"
                    .into(),
            }),
            _ => Err(DeskError::ConfigInvalid(format!(
                "several cameras match {spec}: {}; add `usb_path` (the USB port), \
                 `serial_number` or `device` to `video = {{ … }}` (`desk provider endpoints \
                 video` lists them)",
                found
                    .iter()
                    .map(|c| format!("{} ({})", c.node.node, describe_node(&c.node)))
                    .collect::<Vec<_>>()
                    .join("; ")
            ))),
        }
    }
}

/// `usb 1234:5678, serial …, usb path 3-2.1`.
pub fn describe_node(n: &Node) -> String {
    let mut parts = Vec::new();
    if let (Some(v), Some(p)) = (n.usb_vid, n.usb_pid) {
        parts.push(format!("usb {v:04x}:{p:04x}"));
    }
    if let Some(s) = &n.serial_number {
        parts.push(format!("serial {s}"));
    }
    if let Some(p) = &n.usb_path {
        parts.push(format!("usb path {p}"));
    }
    if parts.is_empty() {
        "not a USB camera".into()
    } else {
        parts.join(", ")
    }
}

// ---------------------------------------------------------------------------------------------
// Controls

/// One control as `v4l2-ctl --list-ctrls-menus` shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Control {
    pub name: String,
    /// `int`, `bool`, `menu`, `intmenu`, `button`, `int64`, `bitmask`, `str`, …
    #[serde(rename = "type")]
    pub kind: String,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: Option<i64>,
    pub default: Option<i64>,
    /// `None` for a control without a value (a button) or one v4l2-ctl couldn't read.
    pub value: Option<i64>,
    pub flags: Vec<String>,
    /// A menu's valid items: index and name.
    pub menu: Vec<(i64, String)>,
}

/// A control name: lowercase letters, digits and `_`.
pub fn check_control_name(n: &str) -> std::result::Result<(), String> {
    let ok = !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "control `{}` must be lowercase letters, digits and `_` (V4L2's names, e.g. brightness)",
            n.escape_debug()
        ))
    }
}

/// `v4l2-ctl --list-ctrls-menus`.
pub fn parse_controls(text: &str) -> Vec<Control> {
    let mut out: Vec<Control> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // `name 0x00980900 (int)    : min=0 max=100 …`
        if let Some((head, rest)) = t.split_once(" : ").or_else(|| {
            t.strip_suffix(':')
                .map(|h| (h, ""))
                .filter(|(h, _)| h.contains("(") && h.contains("0x"))
        }) {
            let mut words = head.split_whitespace();
            let (Some(name), Some(id), Some(kind)) = (words.next(), words.next(), words.next())
            else {
                continue;
            };
            if !id.starts_with("0x") || !kind.starts_with('(') || check_control_name(name).is_err()
            {
                continue;
            }
            let kind = kind.trim_matches(|c| c == '(' || c == ')').to_string();
            let mut c = Control {
                name: name.to_string(),
                kind,
                min: None,
                max: None,
                step: None,
                default: None,
                value: None,
                flags: Vec::new(),
                menu: Vec::new(),
            };
            let mut fields = rest.split_whitespace().peekable();
            while let Some(f) = fields.next() {
                let Some((k, v)) = f.split_once('=') else {
                    continue;
                };
                match k {
                    "min" => c.min = v.parse().ok(),
                    "max" => c.max = v.parse().ok(),
                    "step" => c.step = v.parse().ok(),
                    "default" => c.default = v.parse().ok(),
                    "value" => c.value = v.parse().ok(),
                    "flags" => {
                        // `flags=inactive, has-min-max`: the list goes on after commas.
                        let mut list = v.to_string();
                        while list.ends_with(',') {
                            match fields.next() {
                                Some(more) => list.push_str(more),
                                None => break,
                            }
                        }
                        c.flags = list
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    _ => {}
                }
            }
            out.push(c);
            continue;
        }
        // A menu item of the control above: `0: Disabled`.
        if let Some((i, name)) = t.split_once(": ")
            && let Ok(i) = i.trim().parse::<i64>()
            && let Some(c) = out.last_mut()
            && (c.kind == "menu" || c.kind == "intmenu")
        {
            c.menu.push((i, name.trim().to_string()));
        }
    }
    out
}

/// `v4l2-ctl --get-ctrl=a,b`: `a: 50` per line, in the order asked for.
pub fn parse_get(names: &[String], text: &str) -> std::result::Result<Vec<(String, i64)>, String> {
    let mut got = std::collections::HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            // A menu prints its index; a value like `2 (60 Hz)` keeps the number.
            let num = v.split_whitespace().next().unwrap_or("");
            if let Ok(n) = num.parse::<i64>() {
                got.insert(k.trim().to_string(), n);
            }
        }
    }
    names
        .iter()
        .map(|n| match got.get(n) {
            Some(v) => Ok((n.clone(), *v)),
            None => Err(format!(
                "v4l2-ctl printed no value for `{n}`: {}",
                excerpt(text)
            )),
        })
        .collect()
}

fn excerpt(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return "nothing".into();
    }
    let mut cut = t.len().min(300);
    while !t.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{:?}", &t[..cut])
}

impl Control {
    /// Check a value for this control: the range, the step, a menu's items, a boolean.
    pub fn check(&self, v: i64) -> std::result::Result<(), String> {
        match self.kind.as_str() {
            "bool" if v == 0 || v == 1 => return Ok(()),
            "bool" => return Err(format!("`{}` is a boolean (0 or 1), got {v}", self.name)),
            "menu" | "intmenu" => {
                if self.menu.iter().any(|(i, _)| *i == v) {
                    return Ok(());
                }
                return Err(format!(
                    "`{}` has no item {v} (it has: {})",
                    self.name,
                    self.menu
                        .iter()
                        .map(|(i, n)| format!("{i} {n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            "int" | "int64" | "bitmask" | "u8" | "u16" | "u32" => {}
            other => {
                return Err(format!(
                    "`{}` is a `{other}` control: desk sets numbers, booleans and menus only",
                    self.name
                ));
            }
        }
        if let Some(min) = self.min
            && v < min
        {
            return Err(format!("`{}` is at least {min}, got {v}", self.name));
        }
        if let Some(max) = self.max
            && v > max
        {
            return Err(format!("`{}` is at most {max}, got {v}", self.name));
        }
        if let (Some(min), Some(step)) = (self.min, self.step)
            && step > 1
            && (v - min) % step != 0
        {
            return Err(format!(
                "`{}` goes in steps of {step} from {min}, got {v}",
                self.name
            ));
        }
        Ok(())
    }

    /// A menu item's index by its name (any case).
    pub fn menu_index(&self, name: &str) -> Option<i64> {
        self.menu
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(i, _)| *i)
    }
}

impl Backend {
    pub async fn controls(&self, node: &str) -> Result<Vec<Control>> {
        Ok(parse_controls(
            &self.v4l2(node, &["--list-ctrls-menus"]).await?,
        ))
    }

    /// Read controls, in the order asked for.
    pub async fn get(&self, node: &str, names: &[String]) -> Result<Vec<(String, i64)>> {
        let arg = format!("--get-ctrl={}", names.join(","));
        let out = self.v4l2(node, &[&arg]).await?;
        parse_get(names, &out).map_err(DeskError::ScriptFailed)
    }

    /// Change controls (names and values already checked), in one run.
    pub async fn set(&self, node: &str, values: &[(String, i64)]) -> Result<()> {
        let list: Vec<String> = values.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let arg = format!("--set-ctrl={}", list.join(","));
        self.v4l2(node, &[&arg]).await.map(drop)
    }
}

// ---------------------------------------------------------------------------------------------
// Formats

/// One mode: a pixel format at a size and frame rate.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Format {
    /// desk's name: `mjpeg`, `yuyv`; other formats their FourCC in lowercase.
    pub pixelformat: String,
    /// V4L2's FourCC, e.g. `MJPG`.
    pub fourcc: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

fn pixel_name(fourcc: &str) -> String {
    match fourcc {
        "MJPG" => "mjpeg".into(),
        "YUYV" => "yuyv".into(),
        other => other.trim().to_ascii_lowercase(),
    }
}

/// `v4l2-ctl --list-formats-ext` (discrete sizes and intervals; others are skipped).
pub fn parse_formats(text: &str) -> Vec<Format> {
    let mut out = Vec::new();
    let mut fourcc: Option<String> = None;
    let mut size: Option<(u32, u32)> = None;
    for line in text.lines() {
        let t = line.trim();
        // `[1]: 'MJPG' (Motion-JPEG, compressed)`
        if t.starts_with('[')
            && let Some(start) = t.find('\'')
            && let Some(len) = t[start + 1..].find('\'')
        {
            fourcc = Some(t[start + 1..start + 1 + len].to_string());
            size = None;
            continue;
        }
        if let Some(rest) = t.strip_prefix("Size: Discrete ") {
            size = rest.trim().split_once('x').and_then(|(w, h)| {
                Some((
                    w.trim().parse().ok()?,
                    h.split_whitespace().next()?.parse().ok()?,
                ))
            });
            continue;
        }
        if let Some(rest) = t.strip_prefix("Interval: Discrete ")
            && let (Some(fc), Some((w, h))) = (&fourcc, size)
            && let Some(open) = rest.find('(')
            && let Some(fps) = rest[open + 1..]
                .split_whitespace()
                .next()
                .and_then(|f| f.parse::<f64>().ok())
        {
            out.push(Format {
                pixelformat: pixel_name(fc),
                fourcc: fc.clone(),
                width: w,
                height: h,
                fps,
            });
        }
    }
    out
}

impl Backend {
    pub async fn formats(&self, node: &str) -> Result<Vec<Format>> {
        Ok(parse_formats(
            &self.v4l2(node, &["--list-formats-ext"]).await?,
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// Requests

/// The pixel formats desk asks the camera for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pixel {
    Mjpeg,
    Yuyv,
}

impl Pixel {
    pub fn parse(s: &str) -> std::result::Result<Pixel, String> {
        match s {
            "mjpeg" => Ok(Pixel::Mjpeg),
            "yuyv" => Ok(Pixel::Yuyv),
            other => Err(format!(
                "`pixelformat` must be \"mjpeg\" or \"yuyv\", not \"{}\"",
                other.escape_debug()
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Pixel::Mjpeg => "mjpeg",
            Pixel::Yuyv => "yuyv",
        }
    }

    /// ffmpeg's `-input_format`.
    fn input_format(self) -> &'static str {
        match self {
            Pixel::Mjpeg => "mjpeg",
            Pixel::Yuyv => "yuyv422",
        }
    }
}

/// A still image's file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Image {
    Jpeg,
    Png,
}

impl Image {
    pub fn parse(s: &str) -> std::result::Result<Image, String> {
        match s {
            "jpeg" | "jpg" => Ok(Image::Jpeg),
            "png" => Ok(Image::Png),
            other => Err(format!(
                "`format` must be \"jpeg\" or \"png\", not \"{}\"",
                other.escape_debug()
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Image::Jpeg => "jpeg",
            Image::Png => "png",
        }
    }
}

/// A recording's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mkv,
    Mp4,
}

impl Container {
    pub fn parse(s: &str) -> std::result::Result<Container, String> {
        match s {
            "mkv" => Ok(Container::Mkv),
            "mp4" => Ok(Container::Mp4),
            other => Err(format!(
                "`container` must be \"mkv\" or \"mp4\", not \"{}\"",
                other.escape_debug()
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Mp4 => "mp4",
        }
    }

    fn muxer(self) -> &'static str {
        match self {
            Container::Mkv => "matroska",
            Container::Mp4 => "mp4",
        }
    }
}

/// How a recording stores the camera's frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encode {
    /// As the camera sent them (MJPEG stays MJPEG: no re-encoding, cheap at 4K60).
    Copy,
    /// H.264 (libx264): small files, costs CPU.
    H264,
}

impl Encode {
    pub fn parse(s: &str) -> std::result::Result<Encode, String> {
        match s {
            "copy" => Ok(Encode::Copy),
            "h264" => Ok(Encode::H264),
            other => Err(format!(
                "`encode` must be \"copy\" or \"h264\", not \"{}\"",
                other.escape_debug()
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Encode::Copy => "copy",
            Encode::H264 => "h264",
        }
    }
}

/// A camera mode desk opens: checked against the camera's formats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mode {
    pub pixel: Pixel,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Pick the mode: the pixel format at the given size (default: its largest) and frame rate
/// (default: the highest at that size). Only what the camera lists.
pub fn choose_mode(
    formats: &[Format],
    pixel: Pixel,
    size: Option<(u32, u32)>,
    fps: Option<f64>,
) -> std::result::Result<Mode, String> {
    let of_pixel: Vec<&Format> = formats
        .iter()
        .filter(|f| f.pixelformat == pixel.name())
        .collect();
    if of_pixel.is_empty() {
        let have: Vec<String> = dedup(formats.iter().map(|f| f.pixelformat.clone()));
        return Err(format!(
            "the camera has no {} mode (it has: {})",
            pixel.name(),
            if have.is_empty() {
                "none listed".into()
            } else {
                have.join(", ")
            }
        ));
    }
    let (w, h) = match size {
        Some(s) => s,
        None => of_pixel
            .iter()
            .map(|f| (f.width, f.height))
            .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
            .unwrap_or_default(),
    };
    let at_size: Vec<&&Format> = of_pixel
        .iter()
        .filter(|f| f.width == w && f.height == h)
        .collect();
    if at_size.is_empty() {
        let sizes = dedup(of_pixel.iter().map(|f| format!("{}x{}", f.width, f.height)));
        return Err(format!(
            "the camera has no {} mode at {w}x{h} (it has: {})",
            pixel.name(),
            sizes.join(", ")
        ));
    }
    let rates: Vec<f64> = at_size.iter().map(|f| f.fps).collect();
    let fps = match fps {
        Some(want) => match rates.iter().find(|r| (**r - want).abs() < 0.01) {
            Some(r) => *r,
            None => {
                return Err(format!(
                    "the camera has no {} mode at {w}x{h} and {} fps (it has: {} fps)",
                    pixel.name(),
                    fps_text(want),
                    rates
                        .iter()
                        .map(|r| fps_text(*r))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        },
        None => rates.iter().copied().fold(0.0, f64::max),
    };
    Ok(Mode {
        pixel,
        width: w,
        height: h,
        fps,
    })
}

fn dedup(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for i in items {
        if !v.contains(&i) {
            v.push(i);
        }
    }
    v
}

/// `60`, `7.5`.
pub fn fps_text(f: f64) -> String {
    let s = format!("{f:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// What `ctx.video.grab{ … }` asked for, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Grab {
    pub pixel: Pixel,
    pub size: Option<(u32, u32)>,
    pub image: Image,
    /// Frames dropped before the one kept.
    pub skip: u32,
    pub timeout: Duration,
}

/// What `ctx.video.record{ … }` asked for, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub pixel: Pixel,
    pub size: Option<(u32, u32)>,
    pub fps: Option<f64>,
    pub duration: Duration,
    pub container: Container,
    pub encode: Encode,
    /// Frames dropped first (from the camera only; a running stream has settled).
    pub skip: u64,
    pub timeout: Duration,
}

impl Record {
    /// Combinations ffmpeg can't write (checked before anything runs).
    pub fn check(&self) -> std::result::Result<(), String> {
        if self.container == Container::Mp4 && self.encode == Encode::Copy {
            return Err(
                "`encode = \"copy\"` keeps the camera's frames, which go into `container = \
                 \"mkv\"`; use `encode = \"h264\"` for mp4"
                    .into(),
            );
        }
        Ok(())
    }

    /// The default timeout: the duration plus time to open the camera and finish the file.
    pub fn default_timeout(duration: Duration) -> Duration {
        duration.saturating_add(RECORD_SLACK)
    }
}

/// What `ctx.video.stream{ … }` asked for, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub pixel: Pixel,
    pub size: Option<(u32, u32)>,
    pub fps: Option<f64>,
}

/// `-f v4l2 -input_format … -video_size WxH -framerate F -i <node>`, after the common options.
fn camera_input(node: &str, mode: &Mode) -> Vec<OsString> {
    let mut a = common();
    for s in [
        "-f",
        "v4l2",
        "-input_format",
        mode.pixel.input_format(),
        "-video_size",
    ] {
        a.push(s.into());
    }
    a.push(format!("{}x{}", mode.width, mode.height).into());
    a.push("-framerate".into());
    a.push(fps_text(mode.fps).into());
    a.push("-i".into());
    a.push(node.into());
    a
}

/// Quiet ffmpeg: errors only, no banner, no progress.
fn common() -> Vec<OsString> {
    ["-hide_banner", "-nostats", "-loglevel", "error"]
        .iter()
        .map(OsString::from)
        .collect()
}

fn push_all(a: &mut Vec<OsString>, items: &[&str]) {
    a.extend(items.iter().map(OsString::from));
}

/// The camera's frames as concatenated JPEGs on stdout: MJPEG copied (never re-encoded), YUYV
/// encoded to JPEG.
pub fn jpeg_pipe_args(node: &str, mode: &Mode) -> Vec<OsString> {
    let mut a = camera_input(node, mode);
    push_all(&mut a, &["-map", "0:v"]);
    match mode.pixel {
        Pixel::Mjpeg => push_all(&mut a, &["-c:v", "copy"]),
        Pixel::Yuyv => push_all(&mut a, &["-c:v", "mjpeg", "-q:v", "2"]),
    }
    push_all(&mut a, &["-f", "mjpeg", "pipe:1"]);
    a
}

/// One still image into `path`, encoded by ffmpeg (PNG, or JPEG from YUYV), after `skip` frames.
pub fn grab_file_args(
    node: &str,
    mode: &Mode,
    image: Image,
    skip: u32,
    path: &Path,
) -> Vec<OsString> {
    let mut a = camera_input(node, mode);
    push_all(&mut a, &["-map", "0:v"]);
    if skip > 0 {
        a.push("-vf".into());
        a.push(format!("select=gte(n\\,{skip})").into());
    }
    push_all(&mut a, &["-frames:v", "1"]);
    match image {
        Image::Png => push_all(&mut a, &["-c:v", "png"]),
        Image::Jpeg => push_all(&mut a, &["-c:v", "mjpeg", "-q:v", "2"]),
    }
    push_all(&mut a, &["-f", "image2", "-update", "1", "-y"]);
    a.push(path.as_os_str().to_owned());
    a
}

/// The output options of a recording.
fn record_output(a: &mut Vec<OsString>, encode: Encode, container: Container, skip: u64) {
    push_all(a, &["-map", "0:v"]);
    // The first frames dropped: before the copy as packets (the `noise` bitstream filter; the
    // container's size then comes from the first kept frame), before the encoder as frames.
    if skip > 0 {
        match encode {
            Encode::Copy => {
                a.push("-bsf:v".into());
                a.push(format!("noise=drop=lt(n\\,{skip})").into());
            }
            Encode::H264 => {
                a.push("-vf".into());
                a.push(format!("select=gte(n\\,{skip})").into());
            }
        }
    }
    match encode {
        Encode::Copy => push_all(a, &["-c:v", "copy"]),
        Encode::H264 => push_all(
            a,
            &[
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p",
            ],
        ),
    }
    if container == Container::Mp4 {
        push_all(a, &["-movflags", "+faststart"]);
    }
    push_all(a, &["-f", container.muxer(), "-y"]);
}

/// A recording from the camera into `path`, ended by ffmpeg itself after the duration (or `q`
/// on its stdin).
pub fn record_args(node: &str, mode: &Mode, req: &Record, path: &Path) -> Vec<OsString> {
    let mut a = camera_input(node, mode);
    a.push("-t".into());
    a.push(format!("{:.3}", req.duration.as_secs_f64()).into());
    record_output(&mut a, req.encode, req.container, req.skip);
    a.push(path.as_os_str().to_owned());
    a
}

/// A recording of JPEG frames desk writes to ffmpeg's stdin (from a running stream), each
/// stamped with the time it arrived; it ends with its input.
pub fn record_piped_args(req: &Record, path: &Path) -> Vec<OsString> {
    let mut a = common();
    push_all(
        &mut a,
        &[
            "-f",
            "mjpeg",
            "-use_wallclock_as_timestamps",
            "1",
            "-i",
            "pipe:0",
        ],
    );
    record_output(&mut a, req.encode, req.container, 0);
    a.push(path.as_os_str().to_owned());
    a
}

/// A JPEG on stdin as a PNG file.
pub fn png_from_jpeg_args(path: &Path) -> Vec<OsString> {
    let mut a = common();
    push_all(
        &mut a,
        &[
            "-f",
            "mjpeg",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "png",
            "-f",
            "image2",
            "-update",
            "1",
            "-y",
        ],
    );
    a.push(path.as_os_str().to_owned());
    a
}

// ---------------------------------------------------------------------------------------------
// Cutting JPEGs out of a byte stream

/// Cuts whole JPEG images (SOI … EOI) out of a byte stream, following the segment structure so
/// that a thumbnail inside an APP segment doesn't end an image early. Bytes before an SOI are
/// skipped.
#[derive(Debug, Default)]
pub struct JpegCutter {
    buf: Vec<u8>,
    /// Where parsing goes on (inside the image that starts at 0), and whether that is
    /// entropy-coded data.
    pos: usize,
    entropy: bool,
    /// Bytes skipped because they weren't part of an image.
    pub skipped: u64,
}

/// The largest image the cutter keeps (bigger ones are dropped as garbage).
const JPEG_MAX: usize = crate::stream::FRAME_MAX;

impl JpegCutter {
    /// Add bytes; returns the images they completed.
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            if self.pos == 0 && !self.align() {
                break;
            }
            match self.scan() {
                Scan::Image(end) => {
                    let rest = self.buf.split_off(end);
                    out.push(std::mem::replace(&mut self.buf, rest));
                    self.pos = 0;
                    self.entropy = false;
                }
                Scan::More => {
                    if self.buf.len() > JPEG_MAX {
                        self.resync();
                        continue;
                    }
                    break;
                }
                Scan::Bad => self.resync(),
            }
        }
        out
    }

    /// Drop bytes up to the next SOI (`FF D8`); `false` when there is none yet.
    fn align(&mut self) -> bool {
        match self.buf.windows(2).position(|w| w == [0xFF, 0xD8]) {
            Some(0) => {
                self.pos = 2;
                true
            }
            Some(i) => {
                self.skipped += i as u64;
                self.buf.drain(..i);
                self.pos = 2;
                true
            }
            None => {
                // Keep a last `FF`: it may be the start of an SOI.
                let keep = usize::from(self.buf.last() == Some(&0xFF));
                let drop = self.buf.len() - keep;
                self.skipped += drop as u64;
                self.buf.drain(..drop);
                false
            }
        }
    }

    /// Not an image after all: skip its SOI and look for the next.
    fn resync(&mut self) {
        let n = 2.min(self.buf.len());
        self.skipped += n as u64;
        self.buf.drain(..n);
        self.pos = 0;
        self.entropy = false;
    }

    fn scan(&mut self) -> Scan {
        let b = &self.buf;
        loop {
            if self.entropy {
                // Entropy-coded data ends at a marker: `FF` followed by neither `00` (a stuffed
                // byte) nor a restart marker (`D0`..`D7`).
                let mut i = self.pos;
                loop {
                    let Some(off) = b[i..].iter().position(|&x| x == 0xFF) else {
                        self.pos = b.len().saturating_sub(1).max(self.pos);
                        return Scan::More;
                    };
                    let at = i + off;
                    let Some(&next) = b.get(at + 1) else {
                        self.pos = at;
                        return Scan::More;
                    };
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) || next == 0xFF {
                        i = at + 1;
                        continue;
                    }
                    self.pos = at;
                    self.entropy = false;
                    break;
                }
            }
            let p = self.pos;
            let Some(&ff) = b.get(p) else {
                return Scan::More;
            };
            if ff != 0xFF {
                return Scan::Bad;
            }
            let Some(&m) = b.get(p + 1) else {
                return Scan::More;
            };
            match m {
                // Fill bytes before a marker.
                0xFF => self.pos = p + 1,
                0xD9 => return Scan::Image(p + 2),
                0xD8 => return Scan::Bad,
                0x01 | 0xD0..=0xD7 => self.pos = p + 2,
                _ => {
                    let (Some(&hi), Some(&lo)) = (b.get(p + 2), b.get(p + 3)) else {
                        return Scan::More;
                    };
                    let len = usize::from(u16::from_be_bytes([hi, lo]));
                    if len < 2 {
                        return Scan::Bad;
                    }
                    if b.len() < p + 2 + len {
                        return Scan::More;
                    }
                    self.pos = p + 2 + len;
                    if m == 0xDA {
                        self.entropy = true;
                    }
                }
            }
        }
    }
}

enum Scan {
    /// A whole image ends at this index.
    Image(usize),
    More,
    Bad,
}

// ---------------------------------------------------------------------------------------------
// Running grabs, recordings and streams

/// Where frames come from: the camera itself, or the running stream of its device.
pub enum Source<'a> {
    Camera(&'a Camera),
    Stream(&'a Tap),
}

/// What a grab or a recording reports.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Done {
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    pub pixelformat: &'static str,
    /// `camera` or `stream`.
    pub from: &'static str,
    /// Frames a recording from a stream wrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
}

/// The running stream's size, or what a request asked for that it can't give.
fn tap_mode(
    tap: &Tap,
    device: &str,
    pixel: Pixel,
    size: Option<(u32, u32)>,
) -> Result<(u32, u32, Option<f64>)> {
    let d = &tap.description;
    let (Some(w), Some(h)) = (d.width, d.height) else {
        return Err(busy_streaming(
            device,
            "it streams something that isn't images".into(),
        ));
    };
    if tap.content != MJPEG {
        return Err(busy_streaming(
            device,
            format!("its stream is `{}`, not `{MJPEG}`", tap.content),
        ));
    }
    if pixel != Pixel::Mjpeg {
        return Err(busy_streaming(
            device,
            format!(
                "its live stream delivers JPEG images, so `pixelformat = \"{}\"` isn't possible \
                 meanwhile; leave it out or use \"mjpeg\"",
                pixel.name()
            ),
        ));
    }
    if let Some((rw, rh)) = size
        && (rw, rh) != (w, h)
    {
        return Err(busy_streaming(
            device,
            format!(
                "its live stream runs at {w}x{h}, so {rw}x{rh} isn't possible meanwhile; leave \
                 the size out or ask for {w}x{h}, or stop the stream first"
            ),
        ));
    }
    Ok((w, h, d.fps))
}

fn busy_streaming(device: &str, why: String) -> DeskError {
    DeskError::EndpointUnavailable {
        endpoint: device.to_string(),
        message: format!("busy: it is streaming and the camera serves one stream at a time; {why}"),
    }
}

/// The next whole image of a running stream, after skipping `skip`; while it is frozen, the
/// image it holds (what every viewer sees), at once.
async fn next_image(tap: &Tap, device: &str, skip: u32, timeout: Duration) -> Result<Vec<u8>> {
    let sub = tap.subscribe();
    // Subscribed first: an unfreeze meanwhile still leaves the next live image to take.
    if let Some(img) = tap.frozen_unit() {
        return Ok(img);
    }
    let mut left = skip;
    let take = async {
        loop {
            match sub.next().await {
                Item::Block(..) if left > 0 => left -= 1,
                Item::Block(b, _) => return Ok(b.data.clone()),
                Item::End(..) => {
                    return Err(DeskError::EndpointUnavailable {
                        endpoint: device.to_string(),
                        message: "its live stream ended while waiting for an image; try again"
                            .into(),
                    });
                }
            }
        }
    };
    tokio::time::timeout(timeout, take)
        .await
        .unwrap_or_else(|_| {
            Err(DeskError::Timeout {
                what: format!("an image from the live stream of `{device}`"),
                after: timeout,
            })
        })
}

/// Read JPEGs from a child's stdout and hand each to `each` until it returns `false`, the pipe
/// ends or reading fails. Returns how many images went to `each`.
async fn read_images<R, F>(mut pipe: R, mut each: F) -> std::io::Result<u64>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(Vec<u8>) -> Result<bool>,
{
    let mut cutter = JpegCutter::default();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut n_images = 0u64;
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(n_images);
        }
        for img in cutter.push(&buf[..n]) {
            n_images += 1;
            match each(img) {
                Ok(true) => {}
                Ok(false) => return Ok(n_images),
                Err(e) => return Err(std::io::Error::other(e)),
            }
        }
    }
}

/// The error of a camera run that ended badly: its stderr classified.
async fn failure(
    mut child: tokio::process::Child,
    stderr: impl std::future::Future<Output = String>,
    backend: &Backend,
    node: &str,
    what: &str,
) -> DeskError {
    let _ = child.start_kill();
    let text = tokio::time::timeout(Duration::from_secs(2), stderr)
        .await
        .unwrap_or_default();
    let status = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let code = match status {
        Ok(Ok(s)) => s.code(),
        _ => None,
    };
    let ran = Ran {
        ok: false,
        code,
        stdout: String::new(),
        stderr: text,
    };
    classify(
        node,
        &format!("ffmpeg ({}) {what}: {}", backend.id, ran.error_text()),
        &backend.id,
    )
}

/// Grab one still image into `out`.
pub async fn grab(
    backend: &Backend,
    device: &str,
    source: Source<'_>,
    req: &Grab,
    out: &Output,
) -> Result<Done> {
    let camera = match source {
        Source::Stream(tap) => return grab_from_stream(backend, device, tap, req, out).await,
        Source::Camera(c) => c,
    };
    let node = camera.node.node.as_str();
    let formats = backend.formats(node).await?;
    let mode = choose_mode(&formats, req.pixel, req.size, None)
        .map_err(|m| DeskError::ScriptFailed(format!("ctx.video.grab: {m}")))?;
    let done = |bytes| Done {
        bytes,
        width: mode.width,
        height: mode.height,
        fps: Some(mode.fps),
        pixelformat: mode.pixel.name(),
        from: "camera",
        frames: None,
    };
    if req.pixel == Pixel::Mjpeg && req.image == Image::Jpeg {
        // The camera's own JPEG, unchanged: cut from ffmpeg's copy of the stream.
        let mut child = backend.spawn(&backend.ffmpeg, &jpeg_pipe_args(node, &mode))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = read_bounded(child.stderr.take(), MAX_STDERR, true);
        tokio::pin!(stderr);
        let Some(stdout) = stdout else {
            return Err(DeskError::Internal("ffmpeg has no stdout".into()));
        };
        let mut left = req.skip;
        let mut image: Option<Vec<u8>> = None;
        let reading = read_images(stdout, |img| {
            if left > 0 {
                left -= 1;
                return Ok(true);
            }
            image = Some(img);
            Ok(false)
        });
        let r = tokio::time::timeout(req.timeout, reading).await;
        drop(stdin);
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return match (r, image) {
            (Ok(_), Some(img)) => {
                out.write(&img)?;
                Ok(done(img.len() as u64))
            }
            (Ok(_), None) => Err(failure(child, stderr, backend, node, "sent no image").await),
            (Err(_), _) => Err(DeskError::Timeout {
                what: format!("an image from the camera of `{device}`"),
                after: req.timeout,
            }),
        };
    }
    let args = grab_file_args(node, &mode, req.image, req.skip, out.temp_path());
    run_into(
        backend,
        &args,
        None,
        node,
        device,
        req.timeout,
        out,
        "the image",
    )
    .await?;
    let bytes = out.check_size()?;
    if bytes == 0 {
        return Err(DeskError::ScriptFailed(format!(
            "ffmpeg ({}) wrote no image for `{device}`",
            backend.id
        )));
    }
    Ok(done(bytes))
}

async fn grab_from_stream(
    backend: &Backend,
    device: &str,
    tap: &Tap,
    req: &Grab,
    out: &Output,
) -> Result<Done> {
    let (w, h, fps) = tap_mode(tap, device, req.pixel, req.size)?;
    let img = next_image(tap, device, req.skip, req.timeout).await?;
    let bytes = match req.image {
        Image::Jpeg => {
            out.write(&img)?;
            img.len() as u64
        }
        Image::Png => {
            let args = png_from_jpeg_args(out.temp_path());
            run_into(
                backend,
                &args,
                Some(img),
                "",
                device,
                req.timeout,
                out,
                "the image",
            )
            .await?;
            out.check_size()?
        }
    };
    Ok(Done {
        bytes,
        width: w,
        height: h,
        fps,
        pixelformat: Pixel::Mjpeg.name(),
        from: "stream",
        frames: None,
    })
}

/// Run ffmpeg writing into `out`'s file (optionally fed `input` on stdin) to its end, under
/// `timeout` and the size cap.
#[allow(clippy::too_many_arguments)]
async fn run_into(
    backend: &Backend,
    args: &[OsString],
    input: Option<Vec<u8>>,
    node: &str,
    device: &str,
    timeout: Duration,
    out: &Output,
    what: &str,
) -> Result<()> {
    let mut child = backend.spawn(&backend.ffmpeg, args)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Without input, stdin stays open while it runs (ffmpeg reads `q` from it).
    let held = match (stdin, input) {
        (Some(mut s), Some(data)) => {
            let _ = s.write_all(&data).await;
            let _ = s.shutdown().await;
            None
        }
        (s, _) => s,
    };
    let work = async {
        let (_, err) = tokio::join!(
            read_bounded(stdout, MAX_STDOUT, false),
            read_bounded(stderr, MAX_STDERR, true)
        );
        (err, child.wait().await)
    };
    let r = tokio::select! {
        (err, status) = work => Ok((err, status)),
        _ = tokio::time::sleep(timeout) => Err(DeskError::Timeout {
            what: format!("ffmpeg writing {what} of `{device}`"),
            after: timeout,
        }),
        e = out.guard() => Err(e),
    };
    drop(held);
    let (err, status) = match r {
        Ok(v) => v,
        Err(e) => {
            let _ = child.kill().await;
            return Err(e);
        }
    };
    let status = status.map_err(|e| DeskError::Internal(format!("waiting for ffmpeg: {e}")))?;
    if status.success() {
        return Ok(());
    }
    let ran = Ran {
        ok: false,
        code: status.code(),
        stdout: String::new(),
        stderr: err,
    };
    Err(classify(
        node,
        &format!(
            "ffmpeg ({}) failed for `{device}`: {}",
            backend.id,
            ran.error_text()
        ),
        &backend.id,
    ))
}

/// Record into `out`.
pub async fn record(
    backend: &Backend,
    device: &str,
    source: Source<'_>,
    req: &Record,
    out: &Output,
) -> Result<Done> {
    req.check()
        .map_err(|m| DeskError::ScriptFailed(format!("ctx.video.record: {m}")))?;
    let camera = match source {
        Source::Stream(tap) => return record_from_stream(backend, device, tap, req, out).await,
        Source::Camera(c) => c,
    };
    let node = camera.node.node.as_str();
    let formats = backend.formats(node).await?;
    let mode = choose_mode(&formats, req.pixel, req.size, req.fps)
        .map_err(|m| DeskError::ScriptFailed(format!("ctx.video.record: {m}")))?;
    let args = record_args(node, &mode, req, out.temp_path());
    let mut child = backend.spawn(&backend.ffmpeg, &args)?;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut work = Box::pin(async {
        let (_, err) = tokio::join!(
            read_bounded(stdout, MAX_STDOUT, false),
            read_bounded(stderr, MAX_STDERR, true)
        );
        (err, child.wait().await)
    });
    let stopped = tokio::select! {
        r = &mut work => Ok(r),
        _ = tokio::time::sleep(req.timeout) => Err(DeskError::Timeout {
            what: format!("recording `{device}`"),
            after: req.timeout,
        }),
        e = out.guard() => Err(e),
    };
    let (err, status) = match stopped {
        Ok(v) => v,
        Err(e) => {
            // Ask ffmpeg to stop (`q`), then make sure.
            if let Some(s) = stdin.as_mut() {
                let _ = s.write_all(b"q").await;
            }
            let ended = tokio::time::timeout(FINISH, &mut work).await.is_ok();
            drop(work);
            drop(stdin);
            if !ended {
                let _ = child.kill().await;
            }
            return Err(e);
        }
    };
    drop(work);
    drop(stdin);
    let status = status.map_err(|e| DeskError::Internal(format!("waiting for ffmpeg: {e}")))?;
    if !status.success() {
        let ran = Ran {
            ok: false,
            code: status.code(),
            stdout: String::new(),
            stderr: err,
        };
        return Err(classify(
            node,
            &format!(
                "ffmpeg ({}) failed recording `{device}`: {}",
                backend.id,
                ran.error_text()
            ),
            &backend.id,
        ));
    }
    let bytes = out.check_size()?;
    if bytes == 0 {
        return Err(DeskError::ScriptFailed(format!(
            "ffmpeg ({}) recorded nothing for `{device}`",
            backend.id
        )));
    }
    Ok(Done {
        bytes,
        width: mode.width,
        height: mode.height,
        fps: Some(mode.fps),
        pixelformat: mode.pixel.name(),
        from: "camera",
        frames: None,
    })
}

async fn record_from_stream(
    backend: &Backend,
    device: &str,
    tap: &Tap,
    req: &Record,
    out: &Output,
) -> Result<Done> {
    let (w, h, fps) = tap_mode(tap, device, req.pixel, req.size)?;
    if let (Some(want), Some(have)) = (req.fps, fps)
        && (want - have).abs() > 0.01
    {
        return Err(busy_streaming(
            device,
            format!(
                "its live stream runs at {} fps, so {} fps isn't possible meanwhile",
                fps_text(have),
                fps_text(want)
            ),
        ));
    }
    let sub = tap.subscribe();
    let args = record_piped_args(req, out.temp_path());
    let mut child = backend.spawn(&backend.ffmpeg, &args)?;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let started = Instant::now();
    let mut frames = 0u64;
    let feed = async {
        let Some(s) = stdin.as_mut() else {
            return Ok(());
        };
        let until = tokio::time::sleep(req.duration);
        tokio::pin!(until);
        loop {
            tokio::select! {
                _ = &mut until => return Ok(()),
                item = sub.next() => match item {
                    Item::Block(b, _) => {
                        if s.write_all(&b.data).await.is_err() {
                            // ffmpeg stopped reading: its exit says why.
                            return Ok(());
                        }
                        frames += 1;
                    }
                    Item::End(..) => {
                        return Err(DeskError::EndpointUnavailable {
                            endpoint: device.to_string(),
                            message: format!(
                                "its live stream ended {:.1} s into the recording; nothing was kept",
                                started.elapsed().as_secs_f64()
                            ),
                        });
                    }
                },
                e = out.guard() => return Err(e),
            }
        }
    };
    let fed = tokio::time::timeout(req.timeout, feed).await;
    // The end of its input finishes the file.
    drop(stdin);
    drop(sub);
    let fed = match fed {
        Ok(r) => r,
        Err(_) => Err(DeskError::Timeout {
            what: format!("recording the live stream of `{device}`"),
            after: req.timeout,
        }),
    };
    if let Err(e) = fed {
        let _ = child.kill().await;
        return Err(e);
    }
    let work = async {
        let (_, err) = tokio::join!(
            read_bounded(stdout, MAX_STDOUT, false),
            read_bounded(stderr, MAX_STDERR, true)
        );
        (err, child.wait().await)
    };
    let (err, status) = match tokio::time::timeout(FINISH * 2, work).await {
        Ok(v) => v,
        Err(_) => {
            let _ = child.kill().await;
            return Err(DeskError::Timeout {
                what: format!("ffmpeg finishing the recording of `{device}`"),
                after: FINISH * 2,
            });
        }
    };
    let status = status.map_err(|e| DeskError::Internal(format!("waiting for ffmpeg: {e}")))?;
    if !status.success() {
        let ran = Ran {
            ok: false,
            code: status.code(),
            stdout: String::new(),
            stderr: err,
        };
        return Err(DeskError::ScriptFailed(format!(
            "ffmpeg ({}) failed recording the live stream of `{device}`: {}",
            backend.id,
            ran.error_text()
        )));
    }
    if frames == 0 {
        return Err(DeskError::EndpointUnavailable {
            endpoint: device.to_string(),
            message: "its live stream sent no images during the recording".into(),
        });
    }
    let bytes = out.check_size()?;
    Ok(Done {
        bytes,
        width: w,
        height: h,
        fps,
        pixelformat: Pixel::Mjpeg.name(),
        from: "stream",
        frames: Some(frames),
    })
}

/// Fill an `mjpeg` stream from the camera until it is stopped: one JPEG per unit. Describes the
/// stream unless the driver did; returns the images it delivered.
pub async fn stream(
    backend: &Backend,
    device: &str,
    camera: &Camera,
    req: &Live,
    out: &StreamOutput,
) -> Result<u64> {
    if out.content() != MJPEG {
        return Err(DeskError::ScriptFailed(format!(
            "ctx.video.stream fills an `{MJPEG}` stream; this one is `{}` (content in the model)",
            out.content()
        )));
    }
    let node = camera.node.node.as_str();
    let formats = backend.formats(node).await?;
    let mode = choose_mode(&formats, req.pixel, req.size, req.fps)
        .map_err(|m| DeskError::ScriptFailed(format!("ctx.video.stream: {m}")))?;
    match out.description() {
        None => {
            let mut d = serde_json::Map::new();
            d.insert("width".into(), mode.width.into());
            d.insert("height".into(), mode.height.into());
            d.insert("fps".into(), mode.fps.into());
            d.insert("pixelformat".into(), mode.pixel.name().into());
            out.describe(d)?;
        }
        Some(d) if (d.width, d.height) != (Some(mode.width), Some(mode.height)) => {
            return Err(DeskError::ScriptFailed(format!(
                "ctx.video.stream: the stream was described as {}x{} but streams {}x{}",
                d.width.unwrap_or(0),
                d.height.unwrap_or(0),
                mode.width,
                mode.height
            )));
        }
        Some(_) => {}
    }
    let mut child = backend.spawn(&backend.ffmpeg, &jpeg_pipe_args(node, &mode))?;
    // stdin stays open while it runs.
    let stdin = child.stdin.take();
    let Some(stdout) = child.stdout.take() else {
        return Err(DeskError::Internal("ffmpeg has no stdout".into()));
    };
    let stderr = read_bounded(child.stderr.take(), MAX_STDERR, true);
    tokio::pin!(stderr);
    let mut written: Result<()> = Ok(());
    let want = (mode.width, mode.height);
    let pump = read_images(stdout, |img| {
        // A camera may hand out a stale image of an earlier mode first: never stream it.
        if jpeg_size(&img).is_some_and(|got| got != want) {
            return Ok(true);
        }
        match out.write(&img) {
            Ok(()) => Ok(true),
            Err(e) => {
                written = Err(e);
                Ok(false)
            }
        }
    });
    let pumped = tokio::select! {
        r = pump => Some(r),
        _ = out.cancelled() => None,
    };
    drop(stdin);
    match pumped {
        None => {
            let _ = child.kill().await;
            Err(DeskError::Cancelled(format!(
                "the stream of `{device}` was stopped"
            )))
        }
        Some(r) => {
            written?;
            match r {
                Ok(n) => {
                    // Its stdout ended: it exited (or failed to open the camera).
                    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                    match status {
                        Ok(Ok(s)) if s.success() => Ok(n),
                        _ => Err(failure(child, stderr, backend, node, "stopped").await),
                    }
                }
                Err(e) => {
                    let _ = child.kill().await;
                    Err(DeskError::Internal(format!("reading from ffmpeg: {e}")))
                }
            }
        }
    }
}

/// The width and height in a JPEG's frame header (SOF0–SOF15 except DHT, JPG and DAC), or
/// `None` when it has none before the scan.
fn jpeg_size(img: &[u8]) -> Option<(u32, u32)> {
    if img.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= img.len() {
        if img[i] != 0xFF {
            return None;
        }
        let marker = img[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xDA {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([img[i + 2], img[i + 3]]));
        if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
            let h = img.get(i + 5..i + 7)?;
            let w = img.get(i + 7..i + 9)?;
            return Some((
                u32::from(u16::from_be_bytes([w[0], w[1]])),
                u32::from(u16::from_be_bytes([h[0], h[1]])),
            ));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_size_reads_the_frame_header() {
        // SOI, an APP0 of 4 bytes, SOF0 with 1080 rows and 1920 columns, then SOS.
        let img = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x04,
            0x38, 0x07, 0x80, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA,
        ];
        assert_eq!(jpeg_size(&img), Some((1920, 1080)));
        assert_eq!(jpeg_size(&img[..12]), None);
        assert_eq!(jpeg_size(b"not a jpeg"), None);
    }

    const INFO: &str = "Driver Info:\n\tDriver name      : uvcvideo\n\tCard type        : Acme Cam: Acme Cam\n\tBus info         : usb-0000:00:14.0-5.4.1\n\tDriver version   : 7.2.15\n\tCapabilities     : 0x84a00001\n\t\tVideo Capture\n\t\tMetadata Capture\n\t\tStreaming\n\t\tExtended Pix Format\n\t\tDevice Capabilities\n\tDevice Caps      : 0x04200001\n\t\tVideo Capture\n\t\tStreaming\n\t\tExtended Pix Format\nMedia Driver Info:\n\tDriver name      : uvcvideo\n\tModel            : Acme Cam: Acme Cam\n";

    #[test]
    fn info_tells_a_capture_node_from_a_metadata_node() {
        let i = parse_info(INFO);
        assert_eq!(i.driver, "uvcvideo");
        assert_eq!(i.card, "Acme Cam: Acme Cam");
        assert_eq!(i.bus_info, "usb-0000:00:14.0-5.4.1");
        assert!(i.capture);
        let meta = INFO.replace(
            "Device Caps      : 0x04200001\n\t\tVideo Capture\n",
            "Device Caps      : 0x04a00000\n\t\tMetadata Capture\n",
        );
        assert!(!parse_info(&meta).capture);
    }

    const CTRLS: &str = "
User Controls

                     brightness 0x00980900 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
           power_line_frequency 0x00980918 (menu)   : min=0 max=2 default=2 value=2 (60 Hz)
				0: Disabled
				1: 50 Hz
				2: 60 Hz

Camera Controls

                  auto_exposure 0x009a0901 (menu)   : min=0 max=3 default=3 value=3
				1: Manual Mode
         exposure_time_absolute 0x009a0902 (int)    : min=1 max=10000 step=1 default=300 value=330 flags=inactive, has-min-max
     focus_automatic_continuous 0x009a090c (bool)   : default=1 value=0
";

    #[test]
    fn controls_are_parsed_with_menus_and_flags() {
        let c = parse_controls(CTRLS);
        let names: Vec<&str> = c.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "brightness",
                "power_line_frequency",
                "auto_exposure",
                "exposure_time_absolute",
                "focus_automatic_continuous"
            ]
        );
        assert_eq!(
            (c[0].min, c[0].max, c[0].step, c[0].default, c[0].value),
            (Some(0), Some(100), Some(1), Some(50), Some(50))
        );
        assert_eq!(c[1].kind, "menu");
        assert_eq!(c[1].menu.len(), 3);
        assert_eq!(c[1].value, Some(2));
        assert_eq!(c[2].menu, [(1, "Manual Mode".to_string())]);
        assert_eq!(c[3].flags, ["inactive", "has-min-max"]);
        assert_eq!(c[4].kind, "bool");
        // Checks.
        assert!(c[0].check(100).is_ok());
        assert!(c[0].check(101).unwrap_err().contains("at most 100"));
        assert!(c[2].check(3).unwrap_err().contains("no item 3"));
        assert!(c[2].check(1).is_ok());
        assert!(c[4].check(2).is_err());
        assert_eq!(c[1].menu_index("50 hz"), Some(1));
    }

    #[test]
    fn get_answers_are_in_the_order_asked() {
        let names = vec!["contrast".to_string(), "brightness".to_string()];
        let v = parse_get(&names, "brightness: 50\ncontrast: 40\n").unwrap();
        assert_eq!(v, [("contrast".into(), 40), ("brightness".into(), 50)]);
        assert!(parse_get(&names, "brightness: 50\n").is_err());
        let neg = parse_get(&["hue".to_string()], "hue: -1\n").unwrap();
        assert_eq!(neg[0].1, -1);
    }

    const FORMATS: &str = "ioctl: VIDIOC_ENUM_FMT
	Type: Video Capture

	[0]: 'YUYV' (YUYV 4:2:2)
		Size: Discrete 1920x1080
			Interval: Discrete 0.167s (6.000 fps)
		Size: Discrete 640x360
			Interval: Discrete 0.033s (30.000 fps)
	[1]: 'MJPG' (Motion-JPEG, compressed)
		Size: Discrete 1920x1080
			Interval: Discrete 0.017s (60.000 fps)
			Interval: Discrete 0.033s (30.000 fps)
		Size: Discrete 3840x2160
			Interval: Discrete 0.017s (60.000 fps)
";

    #[test]
    fn formats_and_modes() {
        let f = parse_formats(FORMATS);
        assert_eq!(f.len(), 5);
        assert_eq!(f[0].pixelformat, "yuyv");
        assert_eq!((f[0].width, f[0].height, f[0].fps), (1920, 1080, 6.0));
        assert_eq!(f[4].fourcc, "MJPG");
        let m = choose_mode(&f, Pixel::Mjpeg, None, None).unwrap();
        assert_eq!((m.width, m.height, m.fps), (3840, 2160, 60.0));
        let m = choose_mode(&f, Pixel::Mjpeg, Some((1920, 1080)), Some(30.0)).unwrap();
        assert_eq!(m.fps, 30.0);
        let e = choose_mode(&f, Pixel::Yuyv, Some((1920, 1080)), Some(30.0)).unwrap_err();
        assert!(e.contains("it has: 6 fps"), "{e}");
        let e = choose_mode(&f, Pixel::Yuyv, Some((1280, 720)), None).unwrap_err();
        assert!(e.contains("1920x1080, 640x360"), "{e}");
    }

    /// A small JPEG with an APP1 segment holding a thumbnail (its own SOI and EOI), stuffed
    /// bytes and a restart marker in the entropy data.
    fn jpeg(fill: u8) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8];
        let thumb = [0xFF, 0xD8, 0xFF, 0xD9];
        j.extend([0xFF, 0xE1, 0x00, (2 + thumb.len()) as u8]);
        j.extend(thumb);
        j.extend([0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02]);
        j.extend([0xFF, 0xDA, 0x00, 0x03, 0x01]);
        j.extend([fill, 0xFF, 0x00, fill, 0xFF, 0xD3, fill, fill]);
        j.extend([0xFF, 0xD9]);
        j
    }

    #[test]
    fn the_cutter_finds_whole_images_in_any_pieces() {
        let a = jpeg(0x11);
        let b = jpeg(0x22);
        let mut stream = b"garbage".to_vec();
        stream.extend(&a);
        stream.extend(&b);
        stream.extend(&a[..5]);
        for piece in [1, 3, 7, 1000] {
            let mut c = JpegCutter::default();
            let mut got = Vec::new();
            for chunk in stream.chunks(piece) {
                got.extend(c.push(chunk));
            }
            assert_eq!(got, vec![a.clone(), b.clone()], "pieces of {piece}");
            assert_eq!(c.skipped, 7);
            // The rest completes the third.
            let more = c.push(&a[5..]);
            assert_eq!(more, vec![a.clone()]);
        }
        // A broken image is skipped, the next one found.
        let mut c = JpegCutter::default();
        let mut bad = vec![0xFF, 0xD8, 0x12, 0x34];
        bad.extend(&b);
        assert_eq!(c.push(&bad), vec![b.clone()]);
    }

    #[test]
    fn command_lines() {
        let mode = Mode {
            pixel: Pixel::Mjpeg,
            width: 3840,
            height: 2160,
            fps: 60.0,
        };
        let text = |a: Vec<OsString>| args_text(&a);
        assert_eq!(
            text(jpeg_pipe_args("/dev/video2", &mode)),
            "-hide_banner -nostats -loglevel error -f v4l2 -input_format mjpeg -video_size \
             3840x2160 -framerate 60 -i /dev/video2 -map 0:v -c:v copy -f mjpeg pipe:1"
        );
        let rec = Record {
            pixel: Pixel::Mjpeg,
            size: None,
            fps: None,
            duration: Duration::from_millis(2500),
            container: Container::Mkv,
            encode: Encode::Copy,
            skip: 0,
            timeout: Duration::from_secs(30),
        };
        assert!(
            text(record_args(
                "/dev/video2",
                &mode,
                &rec,
                Path::new("/t/data")
            ))
            .ends_with("-i /dev/video2 -t 2.500 -map 0:v -c:v copy -f matroska -y /t/data")
        );
        let skipped = Record {
            skip: 3,
            ..rec.clone()
        };
        assert!(
            text(record_args(
                "/dev/video2",
                &mode,
                &skipped,
                Path::new("/t/data")
            ))
            .ends_with(
                "-t 2.500 -map 0:v -bsf:v noise=drop=lt(n\\,3) -c:v copy -f matroska -y /t/data"
            )
        );
        let encoded = Record {
            encode: Encode::H264,
            ..skipped
        };
        assert!(
            text(record_args(
                "/dev/video2",
                &mode,
                &encoded,
                Path::new("/t/data")
            ))
            .contains("-map 0:v -vf select=gte(n\\,3) -c:v libx264")
        );
        let mp4 = Record {
            container: Container::Mp4,
            ..rec.clone()
        };
        assert!(mp4.check().is_err());
        let h264 = Record {
            encode: Encode::H264,
            ..mp4
        };
        assert!(h264.check().is_ok());
        assert!(
            text(record_piped_args(&h264, Path::new("/t/data"))).contains(
                "-f mjpeg -use_wallclock_as_timestamps 1 -i pipe:0 -map 0:v -c:v libx264"
            )
        );
        assert!(
            text(grab_file_args(
                "/dev/video2",
                &mode,
                Image::Png,
                3,
                Path::new("/t/data")
            ))
            .ends_with("-vf select=gte(n\\,3) -frames:v 1 -c:v png -f image2 -update 1 -y /t/data")
        );
    }

    #[test]
    fn bindings() {
        let t = |s: &str| -> toml::Table { toml::from_str(s).unwrap() };
        let s = VideoSpec::try_from(t(
            "usb_vid = 0x1234\nusb_pid = 0x5678\nusb_path = \"3-2.1\"\nbackend = \"v\"",
        ))
        .unwrap();
        assert_eq!(s.usb_vid, Some(0x1234));
        assert_eq!(s.to_string(), "video usb 1234:5678, usb path 3-2.1 via v");
        assert!(VideoSpec::try_from(t("device = \"video2\"")).is_err());
        assert!(VideoSpec::try_from(t("usb_path = \"x\"")).is_err());
        assert!(VideoSpec::try_from(t("nope = 1")).is_err());
        assert_eq!(VideoSpec::try_from(t("")).unwrap(), VideoSpec::default());
        assert!(check_model_table(&toml::Value::Table(t("usb_vid = 1"))).is_ok());
        let e = check_model_table(&toml::Value::Table(t("device = \"/dev/video0\""))).unwrap_err();
        assert!(e.contains("per bench"), "{e}");
    }
}
