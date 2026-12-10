//! Helpers for tests of video cameras against a fake `v4l2-ctl` and a fake `ffmpeg`
//! (`fake_v4l2_ctl.rs`, `fake_ffmpeg.rs`, Cargo examples) and a fake sysfs, so no test needs a
//! camera, v4l-utils or ffmpeg.
//!
//! A [`VideoBench`] is a temp folder with a `desk.toml`, a fake sysfs (`$DESK_SYSFS_ROOT`), the
//! fakes' scenario (`$FAKE_VIDEO_DIR`) and a `bin/` folder that is desk's whole PATH. The config
//! gets `[providers.video] kind = "video"` pointing at the fakes, unless it defines `video`
//! itself; without it ([`VideoBench::bare`]) the implicit backend looks on that empty PATH.
//!
//! ```ignore
//! #[path = "support/video.rs"]
//! mod video;
//! let b = video::VideoBench::new("[devices.cam]\nmodel = \"acme/cam\"\n");
//! b.camera(video::Cam::new(2, "Acme Cam: Acme Cam").usb(0x1234, 0x5678, "1-2"));
//! let out = b.run(&["--json", "do", "cam", "snapshot"]);
//! assert_eq!(b.ffmpeg_calls()[0], [...]);
//! ```
#![allow(dead_code)] // every test file uses only some of these

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value;
use tempfile::TempDir;

/// A fake program, built if needed (`cargo test` builds examples; `cargo test --test x` doesn't).
pub fn program(name: &str) -> PathBuf {
    static BUILD: Mutex<()> = Mutex::new(());
    let exe = std::env::current_exe().unwrap();
    // target/<profile>/deps/<test>, or (newer cargo) target/<profile>/build/<pkg>/<hash>/out/<test>
    // -> target/<profile>/examples/<name>
    let profile = exe
        .ancestors()
        .find(|a| a.join("examples").is_dir())
        .or_else(|| exe.parent().and_then(Path::parent))
        .unwrap();
    let path = profile
        .join("examples")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let _guard = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    if !path.is_file() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut c = Command::new(cargo);
        c.args(["build", "--example", name])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if profile.file_name().is_some_and(|n| n == "release") {
            c.arg("--release");
        }
        let ok = c.status().map(|s| s.success()).unwrap_or(false);
        assert!(ok && path.is_file(), "cannot build {name}");
    }
    path
}

/// `v4l2-ctl --info` of a node.
pub fn info(card: &str, bus: &str, capture: bool) -> String {
    let caps = if capture {
        "\tDevice Caps      : 0x04200001\n\t\tVideo Capture\n\t\tStreaming\n\t\tExtended Pix Format\n"
    } else {
        "\tDevice Caps      : 0x04a00000\n\t\tMetadata Capture\n\t\tStreaming\n\t\tExtended Pix Format\n"
    };
    format!(
        "Driver Info:\n\tDriver name      : uvcvideo\n\tCard type        : {card}\n\tBus info         : {bus}\n\tDriver version   : 7.2.15\n\tCapabilities     : 0x84a00001\n\t\tVideo Capture\n\t\tMetadata Capture\n\t\tStreaming\n\t\tExtended Pix Format\n\t\tDevice Capabilities\n{caps}Media Driver Info:\n\tDriver name      : uvcvideo\n"
    )
}

/// A generic camera's controls (`v4l2-ctl --list-ctrls-menus`).
pub const CTRLS: &str = "
User Controls

                     brightness 0x00980900 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
                      sharpness 0x0098091b (int)    : min=0 max=100 step=5 default=50 value=50 flags=has-min-max
           power_line_frequency 0x00980918 (menu)   : min=0 max=2 default=2 value=2 (60 Hz)
				0: Disabled
				1: 50 Hz
				2: 60 Hz

Camera Controls

                  auto_exposure 0x009a0901 (menu)   : min=0 max=3 default=3 value=3
				1: Manual Mode
				3: Aperture Priority Mode
         exposure_time_absolute 0x009a0902 (int)    : min=1 max=10000 step=1 default=300 value=330 flags=inactive, has-min-max
     focus_automatic_continuous 0x009a090c (bool)   : default=1 value=0
";

/// A generic camera's formats (`v4l2-ctl --list-formats-ext`).
pub const FORMATS: &str = "ioctl: VIDIOC_ENUM_FMT
	Type: Video Capture

	[0]: 'YUYV' (YUYV 4:2:2)
		Size: Discrete 1920x1080
			Interval: Discrete 0.167s (6.000 fps)
		Size: Discrete 640x360
			Interval: Discrete 0.033s (30.000 fps)
	[1]: 'MJPG' (Motion-JPEG, compressed)
		Size: Discrete 1920x1080
			Interval: Discrete 0.017s (60.000 fps)
		Size: Discrete 1280x720
			Interval: Discrete 0.017s (60.000 fps)
		Size: Discrete 3840x2160
			Interval: Discrete 0.017s (60.000 fps)
";

/// A camera to put into the fake sysfs: its capture node `/dev/video<n>` and a metadata node
/// `/dev/video<n+1>` on the same USB interface.
#[derive(Clone)]
pub struct Cam {
    pub n: u32,
    pub card: String,
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    pub usb_path: String,
    pub ctrls: String,
    pub formats: String,
}

impl Cam {
    pub fn new(n: u32, card: &str) -> Cam {
        Cam {
            n,
            card: card.into(),
            vid: 0x1234,
            pid: 0x5678,
            serial: None,
            usb_path: format!("1-{n}"),
            ctrls: CTRLS.into(),
            formats: FORMATS.into(),
        }
    }

    pub fn usb(mut self, vid: u16, pid: u16, usb_path: &str) -> Cam {
        self.vid = vid;
        self.pid = pid;
        self.usb_path = usb_path.into();
        self
    }

    pub fn serial(mut self, s: &str) -> Cam {
        self.serial = Some(s.into());
        self
    }

    pub fn ctrls(mut self, c: &str) -> Cam {
        self.ctrls = c.into();
        self
    }

    pub fn formats(mut self, f: &str) -> Cam {
        self.formats = f.into();
        self
    }
}

/// A finished `desk` run.
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}):\n{}\n{}",
                self.stdout, self.stderr
            )
        })
    }
    pub fn data(&self) -> Value {
        self.json()["data"].clone()
    }
    pub fn code_str(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
    pub fn message(&self) -> String {
        self.json()["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
}

pub struct VideoBench {
    pub dir: TempDir,
}

impl VideoBench {
    /// A bench whose `video` backend is the fakes.
    pub fn new(config: &str) -> VideoBench {
        let b = VideoBench::empty();
        b.config(config);
        b
    }

    /// A bench without a configured backend: the implicit `video` looks on an empty PATH.
    pub fn bare(config: &str) -> VideoBench {
        let b = VideoBench::empty();
        std::fs::write(b.path("desk.toml"), config).unwrap();
        b
    }

    fn empty() -> VideoBench {
        let dir = TempDir::new().unwrap();
        for d in ["bin", "fake/nodes", "sys/class/video4linux", "sys/devices"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        VideoBench { dir }
    }

    /// Replace `desk.toml` (the `video` backend is added unless it defines one).
    pub fn config(&self, config: &str) {
        let mut text = config.to_string();
        if !config.contains("[providers.video]") {
            text.push_str(&format!(
                "\n[providers.video]\nkind = \"video\"\nv4l2_ctl = {:?}\nffmpeg = {:?}\n",
                program("fake-v4l2-ctl").display().to_string(),
                program("fake-ffmpeg").display().to_string()
            ));
        }
        std::fs::write(self.path("desk.toml"), text).unwrap();
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    /// The fakes' scenario folder.
    pub fn fake(&self) -> PathBuf {
        self.path("fake")
    }

    /// Where `DESK_CAPTURE_DIR` points.
    pub fn captures(&self) -> PathBuf {
        self.path("captures")
    }

    /// `key=value` lines for the fakes.
    pub fn behaviour(&self, lines: &str) {
        std::fs::write(self.fake().join("behaviour"), format!("{}\n", lines.trim())).unwrap();
    }

    /// Plug a camera in: sysfs entries for its two nodes and the fake's answers for them.
    pub fn camera(&self, c: Cam) {
        let usb = self.path("sys/devices/usb1").join(&c.usb_path);
        let iface = usb.join(format!("{}:1.0", c.usb_path));
        std::fs::create_dir_all(&iface).unwrap();
        std::fs::write(usb.join("idVendor"), format!("{:04x}\n", c.vid)).unwrap();
        std::fs::write(usb.join("idProduct"), format!("{:04x}\n", c.pid)).unwrap();
        if let Some(s) = &c.serial {
            std::fs::write(usb.join("serial"), format!("{s}\n")).unwrap();
        }
        std::fs::write(usb.join("product"), "Fake Cam\n").unwrap();
        for (i, capture) in [(c.n, true), (c.n + 1, false)] {
            let name = format!("video{i}");
            let class = self.path("sys/class/video4linux").join(&name);
            std::fs::create_dir_all(&class).unwrap();
            std::fs::write(class.join("name"), format!("{}\n", c.card)).unwrap();
            std::fs::write(class.join("index"), if capture { "0\n" } else { "1\n" }).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&iface, class.join("device")).unwrap();
            let node = self.fake().join("nodes").join(&name);
            std::fs::create_dir_all(&node).unwrap();
            let bus = format!("usb-0000:00:14.0-{}", c.usb_path.trim_start_matches("1-"));
            std::fs::write(node.join("info"), info(&c.card, &bus, capture)).unwrap();
            if capture {
                std::fs::write(node.join("ctrls"), &c.ctrls).unwrap();
                std::fs::write(node.join("formats"), &c.formats).unwrap();
            }
        }
    }

    /// Unplug camera `n` (both nodes).
    pub fn unplug(&self, n: u32) {
        for i in [n, n + 1] {
            let _ = std::fs::remove_dir_all(
                self.path("sys/class/video4linux").join(format!("video{i}")),
            );
            let _ = std::fs::remove_dir_all(self.fake().join("nodes").join(format!("video{i}")));
        }
    }

    /// What `--set-ctrl` kept on a node (`name=value` lines).
    pub fn kept(&self, node: &str) -> String {
        std::fs::read_to_string(self.fake().join("nodes").join(node).join("kept"))
            .unwrap_or_default()
    }

    fn calls(&self, log: &str) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.fake().join(log))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split('\u{1f}').map(String::from).collect())
            .collect()
    }

    pub fn v4l2_calls(&self) -> Vec<Vec<String>> {
        self.calls("v4l2.log")
    }

    pub fn ffmpeg_calls(&self) -> Vec<Vec<String>> {
        self.calls("ffmpeg.log")
    }

    /// The pids of every ffmpeg run so far.
    pub fn ffmpeg_pids(&self) -> Vec<u32> {
        std::fs::read_to_string(self.fake().join("ffmpeg.pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    pub fn cmd(&self, args: &[&str]) -> Command {
        let dir = self.dir.path();
        let mut c = Command::new(env!("CARGO_BIN_EXE_desk"));
        c.env_remove("DESK_CONFIG")
            .env(
                "DESK_MODELS",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("models"),
            )
            .env("PATH", dir.join("bin"))
            .env("FAKE_VIDEO_DIR", self.fake())
            .env("DESK_SYSFS_ROOT", dir.join("sys"))
            .env("DESK_MOCK_STATE", dir.join("mock-state.json"))
            .env("DESK_RUNTIME_DIR", dir.join("run"))
            .env("DESK_DAEMON_IDLE", "1s")
            .env("DESK_CAPTURE_DIR", self.captures())
            .arg("--config")
            .arg(dir.join("desk.toml"))
            .args(args);
        c
    }

    pub fn run(&self, args: &[&str]) -> Out {
        let out = self.cmd(args).output().unwrap();
        Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

/// Every file below `dir` (relative paths, sorted); empty if it doesn't exist.
pub fn files(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.push(p.strip_prefix(base).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Cut concatenated JPEGs at their EOI (the fake's images have no thumbnails).
pub fn jpegs(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = None;
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] == 0xFF && data[i + 1] == 0xD8 && start.is_none() {
            start = Some(i);
        }
        if data[i] == 0xFF
            && data[i + 1] == 0xD9
            && let Some(s) = start.take()
        {
            out.push(data[s..i + 2].to_vec());
        }
        i += 1;
    }
    out
}
