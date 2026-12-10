//! The Bresun 4K Max microscope camera (`models/bresun/4k-max`) against the fake `v4l2-ctl` and
//! `ffmpeg` with what the real camera reports: settings and their controls (exact command lines),
//! what the driver refuses (another camera, controls it leaves out, an exposure switch it couldn't
//! undo), snapshots, recordings, the live view and its freeze.
//!
//! Linux only: cameras are V4L2.
#![cfg(target_os = "linux")]

#[path = "support/video.rs"]
mod video;

use video::{Cam, VideoBench};

/// `v4l2-ctl --list-ctrls-menus` of the tested unit (firmware V107). auto_exposure is 3 but its
/// menu lists only 1.
const CTRLS: &str = r"
User Controls

                     brightness 0x00980900 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
                       contrast 0x00980901 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
                     saturation 0x00980902 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
                            hue 0x00980903 (int)    : min=0 max=100 step=1 default=50 value=3 flags=has-min-max
                          gamma 0x00980910 (int)    : min=0 max=100 step=1 default=50 value=65 flags=has-min-max
                           gain 0x00980913 (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
           power_line_frequency 0x00980918 (menu)   : min=0 max=2 default=2 value=2 (60 Hz)
				0: Disabled
				1: 50 Hz
				2: 60 Hz
                      sharpness 0x0098091b (int)    : min=0 max=100 step=1 default=50 value=50 flags=has-min-max
         backlight_compensation 0x0098091c (int)    : min=0 max=1 step=1 default=1 value=0 flags=has-min-max

Camera Controls

                  auto_exposure 0x009a0901 (menu)   : min=0 max=3 default=3 value=3
				1: Manual Mode
         exposure_time_absolute 0x009a0902 (int)    : min=1 max=10000 step=1 default=300 value=330 flags=inactive, has-min-max
                 focus_absolute 0x009a090a (int)    : min=0 max=1280 step=1 default=200 value=139 flags=has-min-max
     focus_automatic_continuous 0x009a090c (bool)   : default=1 value=0
";

/// `v4l2-ctl --list-formats-ext` of the tested unit.
const FORMATS: &str = r"ioctl: VIDIOC_ENUM_FMT
	Type: Video Capture

	[0]: 'YUYV' (YUYV 4:2:2)
		Size: Discrete 1920x1080
			Interval: Discrete 0.167s (6.000 fps)
		Size: Discrete 1280x720
			Interval: Discrete 0.083s (12.000 fps)
		Size: Discrete 640x360
			Interval: Discrete 0.033s (30.000 fps)
	[1]: 'MJPG' (Motion-JPEG, compressed)
		Size: Discrete 1920x1080
			Interval: Discrete 0.017s (60.000 fps)
		Size: Discrete 1280x720
			Interval: Discrete 0.017s (60.000 fps)
		Size: Discrete 640x360
			Interval: Discrete 0.017s (60.000 fps)
		Size: Discrete 3840x2160
			Interval: Discrete 0.017s (60.000 fps)
";

const CARD: &str = "HH-4K MAX: HH-4K MAX";

fn cam(card: &str) -> Cam {
    Cam::new(2, card)
        .usb(0x0ac8, 0x3420, "3-2.1")
        .serial("HH-4K MAX_000000")
        .ctrls(CTRLS)
        .formats(FORMATS)
}

fn bench() -> VideoBench {
    let b = VideoBench::new("[devices.scope]\nmodel = \"bresun/4k-max\"\n");
    b.camera(cam(CARD));
    b
}

fn ok(out: &video::Out) {
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

fn sets(b: &VideoBench) -> Vec<String> {
    b.v4l2_calls()
        .into_iter()
        .filter_map(|c| c.last().filter(|a| a.starts_with("--set-ctrl=")).cloned())
        .collect()
}

#[test]
fn settings_read_from_the_cameras_controls() {
    let b = bench();
    let out = b.run(&["--json", "get", "scope"]);
    ok(&out);
    let v = &out.data()["values"];
    assert_eq!(v["brightness"], 50.0);
    assert_eq!(v["focus"], 139.0);
    assert_eq!(v["autofocus"], false);
    assert_eq!(v["flicker"], "60hz");
    assert_eq!(v["auto_exposure"], "auto");
    assert!(
        (v["exposure"].as_f64().unwrap() - 0.033).abs() < 1e-9,
        "{v}"
    );
    // Never asked for, never shown: the private mailbox and the flashing channel.
    let calls = b.v4l2_calls().concat().join(" ");
    for hidden in ["hue", "gamma", "backlight"] {
        assert!(!calls.contains(hidden), "{hidden}: {calls}");
        assert!(v.get(hidden).is_none());
    }
}

#[test]
fn settings_become_exact_control_writes() {
    let b = bench();
    ok(&b.run(&[
        "--json",
        "set",
        "scope",
        "brightness",
        "60",
        "flicker",
        "50hz",
        "focus",
        "300",
    ]));
    ok(&b.run(&["--json", "set", "scope", "autofocus", "on"]));
    assert_eq!(
        sets(&b),
        [
            "--set-ctrl=brightness=60",
            "--set-ctrl=power_line_frequency=1",
            "--set-ctrl=focus_absolute=300",
            "--set-ctrl=focus_automatic_continuous=1",
        ]
    );
    // Out of the declared range: refused by the core.
    let out = b.run(&["--json", "set", "scope", "brightness", "101"]);
    assert_eq!(out.code_str(), "limit_exceeded", "{}", out.stdout);
    assert_eq!(sets(&b).len(), 4);
}

#[test]
fn exposure_stays_with_the_camera_while_it_cant_switch_back() {
    let b = bench();
    // Only "Manual Mode" is in the menu: a switch to manual couldn't be undone.
    let out = b.run(&["--json", "set", "scope", "auto_exposure", "manual"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("could not be undone"),
        "{}",
        out.message()
    );
    // The exposure time is the camera's while in auto.
    let out = b.run(&["--json", "set", "scope", "exposure", "20ms"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("sets the exposure itself"),
        "{}",
        out.message()
    );
    assert!(sets(&b).is_empty());

    // A camera whose menu has both (and is in manual): 20 ms = 200 steps of 100 µs.
    let b = VideoBench::new("[devices.scope]\nmodel = \"bresun/4k-max\"\n");
    let both = CTRLS
        .replace(
            "value=3\n\t\t\t\t1: Manual Mode",
            "value=1\n\t\t\t\t1: Manual Mode\n\t\t\t\t3: Aperture Priority Mode",
        )
        .replace("flags=inactive, has-min-max", "flags=has-min-max");
    b.camera(cam(CARD).ctrls(&both));
    ok(&b.run(&["--json", "set", "scope", "exposure", "20ms"]));
    ok(&b.run(&["--json", "set", "scope", "auto_exposure", "auto"]));
    assert_eq!(
        sets(&b),
        [
            "--set-ctrl=exposure_time_absolute=200",
            "--set-ctrl=auto_exposure=3"
        ]
    );
}

#[test]
fn another_camera_on_the_same_usb_id_is_refused() {
    let b = VideoBench::new("[devices.scope]\nmodel = \"bresun/4k-max\"\n");
    b.camera(cam("USB Camera: USB Camera"));
    let out = b.run(&["--json", "get", "scope"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("not a Bresun 4K Max"),
        "{}",
        out.message()
    );
    assert!(
        b.v4l2_calls().iter().all(|c| c[2] == "--info"),
        "{:?}",
        b.v4l2_calls()
    );
    assert!(b.ffmpeg_calls().is_empty());
}

#[test]
fn a_snapshot_is_the_cameras_4k_jpeg_after_three_frames() {
    let b = bench();
    let out = b.run(&["--json", "do", "scope", "snapshot"]);
    ok(&out);
    let d = out.data();
    assert!(d["file"].as_str().unwrap().ends_with(".jpg"), "{d}");
    assert_eq!(d["meta"]["resolution"], "3840x2160");
    assert_eq!(d["meta"]["from"], "camera");
    let img = std::fs::read(d["file"].as_str().unwrap()).unwrap();
    assert_eq!(
        &img[img.len() - 10..img.len() - 6],
        &3u32.to_be_bytes(),
        "the fourth frame"
    );
    let call = b.ffmpeg_calls()[0].join(" ");
    assert!(
        call.contains("-input_format mjpeg -video_size 3840x2160 -framerate 60 -i /dev/video2"),
        "{call}"
    );

    let out = b.run(&[
        "--json",
        "do",
        "scope",
        "snapshot",
        "resolution=640x360",
        "pixelformat=yuyv",
        "format=png",
    ]);
    ok(&out);
    let call = b.ffmpeg_calls()[1].join(" ");
    assert!(
        call.contains("-input_format yuyv422 -video_size 640x360 -framerate 30 -i /dev/video2"),
        "{call}"
    );
    // YUYV has no 4K mode.
    let out = b.run(&["--json", "do", "scope", "snapshot", "pixelformat=yuyv"]);
    ok(&out);
    assert!(
        b.ffmpeg_calls()[2]
            .join(" ")
            .contains("-video_size 1920x1080 -framerate 6 ")
    );
    let out = b.run(&[
        "--json",
        "do",
        "scope",
        "snapshot",
        "resolution=3840x2160",
        "pixelformat=yuyv",
    ]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
}

#[test]
fn a_recording_copies_mjpeg_or_encodes_h264() {
    let b = bench();
    let out = b.run(&[
        "--json",
        "do",
        "scope",
        "record",
        "duration=300ms",
        "resolution=1920x1080",
    ]);
    ok(&out);
    let d = out.data();
    assert!(d["file"].as_str().unwrap().ends_with(".mkv"), "{d}");
    assert_eq!(d["meta"]["fps"], 60.0);
    let call = b.ffmpeg_calls()[0].join(" ");
    assert!(call.contains("-video_size 1920x1080 -framerate 60 -i /dev/video2 -t 0.300 -map 0:v -bsf:v noise=drop=lt(n\\,3) -c:v copy -f matroska"), "{call}");

    let out = b.run(&[
        "--json",
        "do",
        "scope",
        "record",
        "duration=300ms",
        "container=mp4",
        "encode=h264",
        "resolution=1280x720",
        "pixelformat=yuyv",
    ]);
    ok(&out);
    let call = b.ffmpeg_calls()[1].join(" ");
    assert!(
        call.contains("-input_format yuyv422 -video_size 1280x720 -framerate 12 "),
        "{call}"
    );
    assert!(
        call.contains("-vf select=gte(n\\,3) -c:v libx264"),
        "{call}"
    );
    // No 30 fps at 1080p MJPEG.
    let out = b.run(&[
        "--json",
        "do",
        "scope",
        "record",
        "duration=1s",
        "resolution=1920x1080",
        "fps=30hz",
    ]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(out.message().contains("60"), "{}", out.message());
}

#[test]
fn the_live_view_is_mjpeg_and_a_snapshot_shares_it() {
    let b = bench();
    let header = b.run(&["stream", "scope", "live", "--header", "--duration", "300ms"]);
    ok(&header);
    let h: serde_json::Value = serde_json::from_str(header.stdout.lines().next().unwrap()).unwrap();
    assert_eq!(h["data"]["content"], "mjpeg");
    assert_eq!(h["data"]["width"], 1920);
    assert_eq!(h["data"]["height"], 1080);
    assert_eq!(h["data"]["fps"], 60.0);

    let mut viewer = b
        .cmd(&["stream", "scope", "live", "resolution=1280x720"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let snap = loop {
        let out = b.run(&["--json", "do", "scope", "snapshot"]);
        if out.code == 0 && out.data()["meta"]["from"] == "stream" {
            break out;
        }
        assert!(start.elapsed().as_secs() < 10, "{}", out.stdout);
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(snap.data()["meta"]["resolution"], "1280x720");
    let _ = viewer.kill();
    let _ = viewer.wait();
}

#[test]
fn freeze_holds_the_live_view_and_only_while_it_runs() {
    let b = bench();
    // No stream: nothing frozen, and nothing to freeze.
    let out = b.run(&["--json", "get", "scope"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], false);
    let out = b.run(&["--json", "set", "scope", "freeze", "on"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(
        out.message().contains("no live stream runs"),
        "{}",
        out.message()
    );

    let mut viewer = b
        .cmd(&["stream", "scope", "live", "--latest"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        let out = b.run(&["--json", "set", "scope", "freeze", "on"]);
        if out.code == 0 {
            assert_eq!(out.data()["values"]["freeze"], true, "{}", out.stdout);
            break;
        }
        assert!(start.elapsed().as_secs() < 10, "{}", out.stdout);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Every snapshot is the held image, however long apart.
    let snap = || {
        let out = b.run(&["--json", "do", "scope", "snapshot"]);
        ok(&out);
        assert_eq!(out.data()["meta"]["from"], "stream");
        std::fs::read(out.data()["file"].as_str().unwrap()).unwrap()
    };
    let one = snap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(snap(), one);
    let out = b.run(&["--json", "get", "scope", "freeze"]);
    assert_eq!(out.data()["values"]["freeze"], true, "{}", out.stdout);
    // Live again.
    let out = b.run(&["--json", "set", "scope", "freeze", "off"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], false);
    assert_ne!(snap(), one);
    let _ = viewer.kill();
    let _ = viewer.wait();
}
