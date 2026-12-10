//! Video cameras (`video = { … }`, `ctx.video`) against a fake `v4l2-ctl`, a fake `ffmpeg` and
//! a fake sysfs: finding cameras (`desk provider endpoints video`, matching by USB ids, serial
//! number, USB path or node), controls through `desk get|set` (exact command lines, checks),
//! still images and recordings (exact command lines, files, timeouts, cancel, failures), a live
//! `mjpeg` stream with two subscribers, and a still image, a recording and a control change while
//! that stream runs; freezing that stream.
//!
//! Linux only: cameras are V4L2, and the fake sysfs uses symlinks.
#![cfg(target_os = "linux")]

#[path = "support/video.rs"]
mod video;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use video::{Cam, VideoBench, files, jpegs};

const CAM: &str = r#"
[devices.cam.camera]
script  = "cam.lua"
video   = { usb_vid = 0x1234, usb_pid = 0x5678 }
timeout = "5s"

[devices.cam.camera.values]
autofocus = { type = "boolean" }

[devices.cam.camera.settings]
brightness = { type = "number", min = 0, max = 200, switches = false }
sharpness  = { type = "number", min = 0, max = 100, switches = false }
bogus      = { type = "number", min = 0, max = 100, switches = false }
mains      = { type = "choice", choices = ["off", "50hz", "60hz"], switches = false }
freeze     = { type = "boolean", switches = false }

[devices.cam.camera.actions.snap]
switches = false
produces = "file"

[devices.cam.camera.actions.snap.args]
width       = { type = "number", optional = true }
height      = { type = "number", optional = true }
format      = { type = "choice", choices = ["jpeg", "png"], default = "jpeg" }
pixelformat = { type = "choice", choices = ["mjpeg", "yuyv"], default = "mjpeg" }
skip        = { type = "number", min = 0, default = 0 }
timeout     = { type = "number", unit = "s", optional = true }

[devices.cam.camera.actions.rec]
switches = false
produces = "file"

[devices.cam.camera.actions.rec.args]
duration  = { type = "number", unit = "s", default = 0.3 }
width     = { type = "number", optional = true }
height    = { type = "number", optional = true }
container = { type = "choice", choices = ["mkv", "mp4"], default = "mkv" }
encode    = { type = "choice", choices = ["copy", "h264"], default = "copy" }

[devices.cam.camera.actions.dump]
switches = false
produces = "file"

[devices.cam.camera.streams.live]
content = "mjpeg"

[devices.cam.camera.streams.live.args]
width  = { type = "number", optional = true }
height = { type = "number", optional = true }
"#;

const CAM_LUA: &str = r#"
PARAMS = {}

local CONTROL = { brightness = "brightness", sharpness = "sharpness", bogus = "nosuch",
                  mains = "power_line_frequency" }
local MAINS = { [0] = "off", [1] = "50hz", [2] = "60hz" }
local MAINS_INDEX = { off = 0, ["50hz"] = 1, ["60hz"] = 2 }

function open(ctx)
  local i = ctx.video.info()
  if i.card ~= "Acme Cam: Acme Cam" then
    error("not an Acme cam: " .. i.card)
  end
end

function read(ctx)
  local v = ctx.video.get{ "brightness", "sharpness", "focus_automatic_continuous",
                           "power_line_frequency" }
  return { brightness = v.brightness, sharpness = v.sharpness,
           autofocus = v.focus_automatic_continuous, mains = MAINS[v.power_line_frequency],
           freeze = ctx.video.frozen() }
end

function set(ctx, name, value)
  if name == "freeze" then return ctx.video.freeze(value) end
  if name == "mains" then value = MAINS_INDEX[value] end
  ctx.video.set{ [CONTROL[name]] = value }
end

function action(ctx, name, args)
  if name == "snap" then
    local r = ctx.video.grab{ into = ctx.output, width = args.width, height = args.height,
                              format = args.format, pixelformat = args.pixelformat,
                              skip = args.skip,
                              timeout = args.timeout and args.timeout * 1000 }
    return { format = r.format, extension = r.extension, from = r.from, width = r.width,
             height = r.height, bytes = r.bytes }
  elseif name == "rec" then
    local r = ctx.video.record{ into = ctx.output, duration = args.duration * 1000,
                                width = args.width, height = args.height,
                                container = args.container, encode = args.encode }
    return { format = r.format, extension = r.extension, from = r.from, frames = r.frames,
             fps = r.fps }
  elseif name == "dump" then
    local lines = {}
    local i = ctx.video.info()
    lines[#lines + 1] = string.format("info %s %s %s %04x:%04x %s streaming=%s", i.node,
      i.card, i.usb_path, i.usb_vid, i.usb_pid, tostring(i.serial_number), tostring(i.streaming))
    for _, c in ipairs(ctx.video.controls()) do
      local items = {}
      for _, m in ipairs(c.menu) do items[#items + 1] = m.index .. "=" .. m.name end
      lines[#lines + 1] = string.format("control %s %s %s %s %s inactive=%s [%s]", c.name,
        c.type, tostring(c.min), tostring(c.max), tostring(c.value), tostring(c.inactive),
        table.concat(items, ","))
    end
    for _, f in ipairs(ctx.video.formats()) do
      lines[#lines + 1] = string.format("format %s %dx%d %g", f.pixelformat, f.width, f.height,
        f.fps)
    end
    ctx.append{ into = ctx.output, data = table.concat(lines, "\n") .. "\n" }
    return { format = "text", extension = "txt" }
  end
end

function stream(ctx, name, args)
  ctx.video.stream{ into = ctx.output, width = args.width, height = args.height }
end
"#;

const CARD: &str = "Acme Cam: Acme Cam";

fn bench() -> VideoBench {
    let b = VideoBench::new(CAM);
    std::fs::write(b.path("cam.lua"), CAM_LUA).unwrap();
    b.camera(Cam::new(2, CARD).serial("A1"));
    b
}

fn ok(out: &video::Out) {
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// The calls that opened the camera (`-i /dev/…`).
fn camera_runs(b: &VideoBench) -> Vec<Vec<String>> {
    b.ffmpeg_calls()
        .into_iter()
        .filter(|c| c.iter().any(|a| a.starts_with("/dev/video")))
        .collect()
}

fn alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .contains(") Z ")
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn endpoints_list_the_capture_nodes_with_what_picks_them() {
    let b = bench();
    b.camera(Cam::new(4, "Other Cam").usb(0x046d, 0x0825, "3-1.4"));
    let out = b.run(&["--json", "provider", "endpoints", "video"]);
    ok(&out);
    let eps = out.data()["endpoints"].clone();
    let eps = eps.as_array().unwrap();
    // Only the capture nodes (2 and 4), not the metadata nodes (3 and 5).
    let ids: Vec<&str> = eps.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["/dev/video2", "/dev/video4"]);
    assert_eq!(eps[0]["params"]["serial_number"], "A1");
    assert_eq!(
        eps[1]["params"]["usb_path"], "3-1.4",
        "no serial: the USB port"
    );
    let name = eps[0]["name"].as_str().unwrap();
    assert!(
        name.contains(CARD) && name.contains("usb 1234:5678"),
        "{name}"
    );
    assert!(name.contains("bus usb-0000:00:14.0-2"), "{name}");

    let human = b.run(&["provider", "endpoints", "video"]);
    ok(&human);
    assert!(
        human.stdout.contains("video = { serial_number = \"A1\" }"),
        "{}",
        human.stdout
    );
    let test = b.run(&["--json", "provider", "test", "video"]);
    ok(&test);
    assert!(
        test.data()["detail"]
            .as_str()
            .unwrap()
            .contains("2 cameras"),
        "{}",
        test.stdout
    );
}

#[test]
fn controls_are_read_and_set_with_exact_command_lines_and_checks() {
    let b = bench();
    let out = b.run(&["--json", "get", "cam"]);
    ok(&out);
    let v = &out.data()["values"];
    assert_eq!(v["brightness"], 50.0);
    assert_eq!(v["autofocus"], false);
    assert_eq!(v["mains"], "60hz");
    let calls = b.v4l2_calls();
    assert_eq!(calls[0], ["-d", "/dev/video2", "--info"]);
    assert!(calls.contains(&vec![
        "-d".into(),
        "/dev/video2".into(),
        "--list-ctrls-menus".into()
    ]));
    assert_eq!(
        calls.last().unwrap(),
        &[
            "-d",
            "/dev/video2",
            "--get-ctrl=brightness,sharpness,focus_automatic_continuous,power_line_frequency"
        ]
    );
    // The metadata node is asked what it is, never used.
    assert!(
        calls
            .iter()
            .all(|c| c[1] != "/dev/video3" || c[2] == "--info")
    );

    let out = b.run(&["--json", "set", "cam", "brightness", "60", "mains", "50hz"]);
    ok(&out);
    assert_eq!(out.data()["values"]["brightness"], 60.0);
    assert_eq!(out.data()["verified"]["brightness"], true);
    let sets: Vec<Vec<String>> = b
        .v4l2_calls()
        .into_iter()
        .filter(|c| c.iter().any(|a| a.starts_with("--set-ctrl")))
        .collect();
    assert_eq!(
        sets,
        [
            ["-d", "/dev/video2", "--set-ctrl=brightness=60"],
            ["-d", "/dev/video2", "--set-ctrl=power_line_frequency=1"]
        ]
    );
    assert_eq!(b.kept("video2"), "brightness=60\npower_line_frequency=1\n");

    // The device's own range, below the declared one: refused before anything is sent.
    let before = b.v4l2_calls().len();
    let out = b.run(&["--json", "set", "cam", "brightness", "150"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(out.message().contains("at most 100"), "{}", out.message());
    // A step the camera doesn't have.
    let out = b.run(&["--json", "set", "cam", "sharpness", "52"]);
    assert!(out.message().contains("steps of 5"), "{}", out.message());
    // A control the camera doesn't have.
    let out = b.run(&["--json", "set", "cam", "bogus", "1"]);
    assert!(
        out.message().contains("no control `nosuch`"),
        "{}",
        out.message()
    );
    let sets_after = b
        .v4l2_calls()
        .iter()
        .skip(before)
        .filter(|c| c.iter().any(|a| a.starts_with("--set-ctrl")))
        .count();
    assert_eq!(sets_after, 0, "nothing was set");

    // The device refuses a value: its message.
    b.behaviour("set=fail");
    let out = b.run(&["--json", "set", "cam", "brightness", "10"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("Input/output error"),
        "{}",
        out.message()
    );
}

#[test]
fn controls_formats_and_info_reach_the_driver() {
    let b = bench();
    let out = b.run(&["--json", "do", "cam", "dump"]);
    ok(&out);
    let text = std::fs::read_to_string(out.data()["file"].as_str().unwrap()).unwrap();
    assert!(
        text.contains("info /dev/video2 Acme Cam: Acme Cam 1-2 1234:5678 A1 streaming=false"),
        "{text}"
    );
    assert!(
        text.contains(
            "control power_line_frequency menu 0 2 2 inactive=false [0=Disabled,1=50 Hz,2=60 Hz]"
        ),
        "{text}"
    );
    assert!(
        text.contains("control exposure_time_absolute int 1 10000 330 inactive=true []"),
        "{text}"
    );
    assert!(text.contains("format mjpeg 3840x2160 60"), "{text}");
    assert!(text.contains("format yuyv 1920x1080 6"), "{text}");
}

#[test]
fn cameras_are_found_by_usb_ids_serial_usb_path_or_node() {
    let b = bench();
    b.camera(Cam::new(4, CARD).serial("B2").usb(0x1234, 0x5678, "1-4"));
    // Two match the model's ids.
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "config_invalid", "{}", out.stdout);
    assert!(
        out.message().contains("several cameras match")
            && out.message().contains("/dev/video2")
            && out.message().contains("/dev/video4"),
        "{}",
        out.message()
    );
    let pick = |key: &str| {
        b.config(&CAM.replace(
            "video   = { usb_vid = 0x1234, usb_pid = 0x5678 }",
            &format!("video   = {{ usb_vid = 0x1234, usb_pid = 0x5678, {key} }}"),
        ));
        let out = b.run(&["--json", "do", "cam", "dump"]);
        ok(&out);
        std::fs::read_to_string(out.data()["file"].as_str().unwrap()).unwrap()
    };
    assert!(pick("serial_number = \"B2\"").contains("info /dev/video4 "));
    assert!(pick("usb_path = \"1-2\"").contains("info /dev/video2 "));
    assert!(pick("device = \"/dev/video4\"").contains("info /dev/video4 "));

    // The metadata node isn't a camera.
    b.config(&CAM.replace(
        "video   = { usb_vid = 0x1234, usb_pid = 0x5678 }",
        "video   = { device = \"/dev/video3\" }",
    ));
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(
        out.message().contains("doesn't capture video"),
        "{}",
        out.message()
    );

    // A node whose camera isn't the one the model names.
    b.config(&CAM.replace(
        "video   = { usb_vid = 0x1234, usb_pid = 0x5678 }",
        "video   = { usb_vid = 0x9999, device = \"/dev/video2\" }",
    ));
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(out.message().contains("expects video"), "{}", out.message());

    // Unplugged: nothing matches.
    b.config(CAM);
    b.unplug(2);
    b.unplug(4);
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(
        out.message().contains("no camera matches"),
        "{}",
        out.message()
    );

    // A per-bench key in a binding is fine; a bad one isn't.
    b.config(&CAM.replace("usb_vid = 0x1234", "usb_vid = 0x1234, nope = 1"));
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "config_invalid", "{}", out.stdout);
}

#[test]
fn a_grab_keeps_the_cameras_jpeg_and_skips_frames() {
    let b = bench();
    let out = b.run(&["--json", "do", "cam", "snap", "skip=2"]);
    ok(&out);
    let d = out.data();
    let file = PathBuf::from(d["file"].as_str().unwrap());
    assert!(file.to_string_lossy().ends_with(".jpg"), "{file:?}");
    assert_eq!(file.parent().unwrap(), b.captures().join("cam"));
    assert_eq!(d["format"], "jpeg");
    assert_eq!(d["meta"]["from"], "camera");
    assert_eq!(
        (d["meta"]["width"].clone(), d["meta"]["height"].clone()),
        (3840.into(), 2160.into())
    );
    // The third image of the fake's stream, byte for byte.
    let data = std::fs::read(&file).unwrap();
    let third = jpegs(&data);
    assert_eq!(third.len(), 1);
    assert_eq!(&data[data.len() - 4..data.len() - 2], &[0x55, 0xAA]);
    assert_eq!(&data[data.len() - 10..data.len() - 6], &2u32.to_be_bytes());
    assert_eq!(
        camera_runs(&b)[0],
        [
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "error",
            "-f",
            "v4l2",
            "-input_format",
            "mjpeg",
            "-video_size",
            "3840x2160",
            "-framerate",
            "60",
            "-i",
            "/dev/video2",
            "-map",
            "0:v",
            "-c:v",
            "copy",
            "-f",
            "mjpeg",
            "pipe:1"
        ]
    );
    // ffmpeg doesn't outlive the grab.
    for pid in b.ffmpeg_pids() {
        wait_until("ffmpeg to exit", || !alive(pid));
    }
}

#[test]
fn a_png_or_a_yuyv_grab_is_encoded_by_ffmpeg_into_the_file() {
    let b = bench();
    let out = b.run(&[
        "--json",
        "do",
        "cam",
        "snap",
        "format=png",
        "pixelformat=yuyv",
        "width=640",
        "height=360",
        "skip=3",
    ]);
    ok(&out);
    let file = PathBuf::from(out.data()["file"].as_str().unwrap());
    assert!(file.to_string_lossy().ends_with(".png"));
    assert!(std::fs::read(&file).unwrap().starts_with(b"\x89PNG"));
    let call = camera_runs(&b)[0].clone();
    let tail: Vec<&str> = call[6..].iter().map(String::as_str).collect();
    assert_eq!(
        &tail[..tail.len() - 1],
        [
            "-input_format",
            "yuyv422",
            "-video_size",
            "640x360",
            "-framerate",
            "30",
            "-i",
            "/dev/video2",
            "-map",
            "0:v",
            "-vf",
            "select=gte(n\\,3)",
            "-frames:v",
            "1",
            "-c:v",
            "png",
            "-f",
            "image2",
            "-update",
            "1",
            "-y"
        ]
    );
    // ffmpeg wrote into desk's private folder, which is gone now.
    let tmp = PathBuf::from(call.last().unwrap());
    assert!(tmp.to_string_lossy().contains(".partial"), "{tmp:?}");
    assert!(!tmp.parent().unwrap().exists());

    // A size the camera doesn't have: refused before ffmpeg runs.
    let runs = camera_runs(&b).len();
    let out = b.run(&["--json", "do", "cam", "snap", "width=800", "height=600"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("no mjpeg mode at 800x600") && out.message().contains("3840x2160"),
        "{}",
        out.message()
    );
    assert_eq!(camera_runs(&b).len(), runs);
    assert_eq!(files(&b.captures()).len(), 1, "only the PNG");
}

#[test]
fn a_recording_copies_mjpeg_into_matroska_for_its_duration() {
    let b = bench();
    let out = b.run(&[
        "--json",
        "do",
        "cam",
        "rec",
        "duration=300ms",
        "width=1280",
        "height=720",
    ]);
    ok(&out);
    let d = out.data();
    let file = PathBuf::from(d["file"].as_str().unwrap());
    assert!(file.to_string_lossy().ends_with(".mkv"));
    let data = std::fs::read(&file).unwrap();
    assert!(data.starts_with(b"FAKEVIDEO matroska\n") && data.ends_with(b"END\n"));
    assert_eq!(d["meta"]["from"], "camera");
    let call = camera_runs(&b)[0].clone();
    let tail: Vec<&str> = call[8..call.len() - 1].iter().map(String::as_str).collect();
    assert_eq!(
        tail,
        [
            "-video_size",
            "1280x720",
            "-framerate",
            "60",
            "-i",
            "/dev/video2",
            "-t",
            "0.300",
            "-map",
            "0:v",
            "-c:v",
            "copy",
            "-f",
            "matroska",
            "-y"
        ]
    );

    let out = b.run(&["--json", "do", "cam", "rec", "container=mp4", "encode=h264"]);
    ok(&out);
    let call = camera_runs(&b)[1].clone();
    assert!(
        call.join(" ").contains(
            "-c:v libx264 -preset veryfast -crf 23 -pix_fmt yuv420p -movflags +faststart -f mp4 -y"
        ),
        "{call:?}"
    );
    // MJPEG copies don't go into mp4.
    let out = b.run(&["--json", "do", "cam", "rec", "container=mp4"]);
    assert_eq!(out.code_str(), "script_failed", "{}", out.stdout);
    assert!(
        out.message().contains("use `encode = \"h264\"` for mp4"),
        "{}",
        out.message()
    );
}

#[test]
fn the_size_cap_stops_a_recording_and_keeps_nothing() {
    let b = bench();
    b.behaviour("rate=2000000");
    let out = b.run(&[
        "--json",
        "do",
        "cam",
        "rec",
        "duration=5s",
        "--max-size",
        "100kB",
    ]);
    assert_eq!(out.code_str(), "limit_exceeded", "{}", out.stdout);
    assert!(files(&b.captures()).is_empty());
    for pid in b.ffmpeg_pids() {
        wait_until("ffmpeg to exit", || !alive(pid));
    }
}

#[test]
fn a_camera_that_sends_nothing_times_out() {
    let b = bench();
    b.behaviour("stall=1");
    let t = Instant::now();
    let out = b.run(&["--json", "do", "cam", "snap", "timeout=500ms"]);
    assert_eq!(out.code_str(), "timeout", "{}", out.stdout);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(files(&b.captures()).is_empty());
    for pid in b.ffmpeg_pids() {
        wait_until("ffmpeg to exit", || !alive(pid));
    }
}

#[test]
fn busy_missing_and_refusing_cameras_say_so() {
    let b = bench();
    for (open, code, text) in [
        ("busy", "endpoint_unavailable", "busy"),
        ("missing", "endpoint_unavailable", "gone"),
        ("denied", "endpoint_unavailable", "`video` group"),
    ] {
        b.behaviour(&format!("open={open}"));
        let out = b.run(&["--json", "do", "cam", "snap"]);
        assert_eq!(out.code_str(), code, "{open}: {}", out.stdout);
        assert!(out.message().contains(text), "{open}: {}", out.message());
        let out = b.run(&["--json", "do", "cam", "rec"]);
        assert_eq!(out.code_str(), code, "{open}: {}", out.stdout);
    }
    assert!(files(&b.captures()).is_empty());
}

#[test]
fn missing_programs_are_provider_unreachable() {
    let b = VideoBench::bare(CAM);
    std::fs::write(b.path("cam.lua"), CAM_LUA).unwrap();
    b.camera(Cam::new(2, CARD));
    let out = b.run(&["--json", "get", "cam"]);
    assert_eq!(out.code_str(), "provider_unreachable", "{}", out.stdout);
    assert!(
        out.message().contains("v4l2-ctl not found on PATH"),
        "{}",
        out.message()
    );
    assert!(
        out.json()["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("v4l-utils")
    );
    // Not listed while it isn't there.
    let out = b.run(&["--json", "provider", "list"]);
    ok(&out);
    assert!(!out.stdout.contains("\"video\""), "{}", out.stdout);
    // A configured backend whose ffmpeg is missing.
    let mut text = CAM.to_string();
    text.push_str(&format!(
        "\n[providers.video]\nkind = \"video\"\nv4l2_ctl = {:?}\nffmpeg = \"nope/ffmpeg\"\n",
        video::program("fake-v4l2-ctl").display().to_string()
    ));
    b.config(&text);
    let out = b.run(&["--json", "do", "cam", "snap"]);
    assert_eq!(out.code_str(), "provider_unreachable", "{}", out.stdout);
    assert!(
        out.message().contains("ffmpeg not found at"),
        "{}",
        out.message()
    );
}

#[test]
fn cancel_stops_a_recording_and_keeps_nothing() {
    let b = bench();
    let mut child = b
        .cmd(&["--json", "do", "cam", "rec", "duration=30s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("ffmpeg to record", || !camera_runs(&b).is_empty());
    std::thread::sleep(Duration::from_millis(200));
    let st = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    let status = child.wait().unwrap();
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(!status.success());
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "cancelled", "{out}");
    for pid in b.ffmpeg_pids() {
        wait_until("ffmpeg to exit", || !alive(pid));
    }
    assert!(
        files(&b.captures()).is_empty(),
        "{:?}",
        files(&b.captures())
    );
}

/// A `desk stream` reading its stdout.
struct Viewer {
    child: Child,
    data: Arc<Mutex<Vec<u8>>>,
}

impl Viewer {
    fn start(mut c: Command) -> Viewer {
        let mut child = c
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let data = Arc::new(Mutex::new(Vec::new()));
        let sink = data.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    return;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Viewer { child, data }
    }

    fn images(&self) -> Vec<Vec<u8>> {
        jpegs(&self.data.lock().unwrap())
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_live_stream_is_whole_jpegs_and_a_grab_takes_one_while_it_runs() {
    let b = bench();
    b.behaviour("fps=50");
    let header = b.run(&[
        "stream",
        "cam",
        "live",
        "width=1920",
        "height=1080",
        "--header",
        "--duration",
        "0.3s",
    ]);
    ok(&header);
    let line = header.stdout.lines().next().unwrap();
    let h: Value = serde_json::from_str(line).unwrap();
    let d = &h["data"];
    assert_eq!(d["content"], "mjpeg");
    assert_eq!(d["unit_size"], 0);
    assert_eq!(
        (d["width"].clone(), d["height"].clone(), d["fps"].clone()),
        (1920.into(), 1080.into(), 60.0.into())
    );
    assert_eq!(d["meta"]["pixelformat"], "mjpeg");
    assert_eq!(
        camera_runs(&b).last().unwrap()[9..],
        [
            "1920x1080",
            "-framerate",
            "60",
            "-i",
            "/dev/video2",
            "-map",
            "0:v",
            "-c:v",
            "copy",
            "-f",
            "mjpeg",
            "pipe:1"
        ]
    );

    // Two viewers share one camera.
    let args = ["stream", "cam", "live", "width=1920", "height=1080"];
    let one = Viewer::start(b.cmd(&args));
    wait_until("images", || one.images().len() >= 3);
    let two = Viewer::start(b.cmd(&args));
    wait_until("images for the second", || two.images().len() >= 3);
    let runs = camera_runs(&b).len();
    // Every image is a whole JPEG, numbered in order.
    let imgs = one.images();
    let numbers: Vec<u32> = imgs
        .iter()
        .map(|j| u32::from_be_bytes(j[j.len() - 10..j.len() - 6].try_into().unwrap()))
        .collect();
    assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1), "{numbers:?}");

    // A still image while it runs: from the stream, the camera isn't opened again.
    let out = b.run(&["--json", "do", "cam", "snap"]);
    ok(&out);
    let d = out.data();
    assert_eq!(d["meta"]["from"], "stream");
    assert_eq!(
        (d["meta"]["width"].clone(), d["meta"]["height"].clone()),
        (1920.into(), 1080.into())
    );
    let img = std::fs::read(d["file"].as_str().unwrap()).unwrap();
    assert_eq!(jpegs(&img), vec![img.clone()]);
    // A PNG of it, through ffmpeg's stdin.
    let out = b.run(&["--json", "do", "cam", "snap", "format=png"]);
    ok(&out);
    assert!(
        std::fs::read(out.data()["file"].as_str().unwrap())
            .unwrap()
            .starts_with(b"\x89PNG")
    );
    // Another size can't be had meanwhile.
    let out = b.run(&["--json", "do", "cam", "snap", "width=3840", "height=2160"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(
        out.message().contains("runs at 1920x1080"),
        "{}",
        out.message()
    );
    // A recording from the stream.
    let out = b.run(&["--json", "do", "cam", "rec", "duration=400ms"]);
    ok(&out);
    assert_eq!(out.data()["meta"]["from"], "stream");
    let frames = out.data()["meta"]["frames"].as_u64().unwrap();
    assert!(frames >= 5, "{frames}");
    let rec = std::fs::read_to_string(out.data()["file"].as_str().unwrap()).unwrap();
    assert_eq!(rec, format!("FAKEVIDEO matroska frames={frames}\n"));
    let piped = b.ffmpeg_calls().last().unwrap().clone();
    assert_eq!(
        piped[4..12],
        [
            "-f",
            "mjpeg",
            "-use_wallclock_as_timestamps",
            "1",
            "-i",
            "pipe:0",
            "-map",
            "0:v"
        ]
    );
    // Controls still work.
    let out = b.run(&["--json", "set", "cam", "brightness", "70"]);
    ok(&out);
    assert_eq!(b.kept("video2"), "brightness=70\n");
    let out = b.run(&["--json", "do", "cam", "dump"]);
    ok(&out);
    let text = std::fs::read_to_string(out.data()["file"].as_str().unwrap()).unwrap();
    assert!(text.contains("streaming=true"), "{text}");
    assert_eq!(
        camera_runs(&b).len(),
        runs,
        "nobody opened the camera again"
    );
    // Its reader may not have the next image yet on a busy machine: wait for it.
    wait_until("the viewers to keep getting images", || {
        one.images().len() > imgs.len()
    });

    one.stop();
    two.stop();
    // The last one leaving stops ffmpeg.
    wait_until("every ffmpeg to exit", || {
        b.ffmpeg_pids().into_iter().all(|p| !alive(p))
    });
    // Afterwards a grab opens the camera itself again.
    let out = b.run(&["--json", "do", "cam", "snap"]);
    ok(&out);
    assert_eq!(out.data()["meta"]["from"], "camera");
}

/// The number the fake put into an image.
fn number(j: &[u8]) -> u32 {
    u32::from_be_bytes(j[j.len() - 10..j.len() - 6].try_into().unwrap())
}

#[test]
fn a_frozen_stream_holds_its_image_while_the_camera_keeps_streaming() {
    let b = bench();
    b.behaviour("fps=50");
    // Without a stream there is nothing to freeze, and nothing is frozen.
    let out = b.run(&["--json", "set", "cam", "freeze", "on"]);
    assert_eq!(out.code_str(), "endpoint_unavailable", "{}", out.stdout);
    assert!(
        out.message().contains("no live stream runs"),
        "{}",
        out.message()
    );
    let out = b.run(&["--json", "get", "cam", "freeze"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], false);
    ok(&b.run(&["--json", "set", "cam", "freeze", "off"]));

    // A short stall timeout: a freeze must not end the stream by it.
    let args = ["stream", "cam", "live", "--latest"];
    let mut first = b.cmd(&args);
    first.env("DESK_STREAM_STALL", "500ms");
    let view = Viewer::start(first);
    wait_until("images", || view.images().len() >= 5);
    let out = b.run(&["--json", "set", "cam", "freeze", "on"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], true, "{}", out.stdout);
    let out = b.run(&["--json", "get", "cam", "freeze"]);
    assert_eq!(out.data()["values"]["freeze"], true, "{}", out.stdout);

    // A snapshot is the held image, at once (no frames skipped)...
    let t = Instant::now();
    let snap = b.run(&["--json", "do", "cam", "snap", "skip=20"]);
    ok(&snap);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let held = std::fs::read(snap.data()["file"].as_str().unwrap()).unwrap();
    // ...while the camera goes on, longer than the stall timeout.
    // From the held image on (images sent before the freeze may still have been on their
    // way), every image is the held one, repeated, for longer than the stall timeout.
    let ffmpeg = b.ffmpeg_pids()[0];
    let held_count = || view.images().iter().filter(|j| **j == held).count();
    wait_until("the held image, repeated", || {
        t.elapsed() >= Duration::from_millis(1200) && held_count() >= 6
    });
    assert!(alive(ffmpeg), "the camera keeps streaming");
    let imgs = view.images();
    let from = imgs.iter().position(|j| *j == held).unwrap();
    let frozen: Vec<u32> = imgs[from..].iter().map(|j| number(j)).collect();
    assert!(
        imgs[from..].iter().all(|j| *j == held),
        "every image is the held one: {frozen:?}"
    );
    let per_s = frozen.len() as f64 / t.elapsed().as_secs_f64();
    assert!(
        per_s < 15.0,
        "at a low rate, not the camera's 50/s: {per_s:.1}/s {frozen:?}"
    );
    // A second viewer joining now sees the same picture.
    let late = Viewer::start(b.cmd(&args));
    wait_until("an image for the late viewer", || !late.images().is_empty());
    assert_eq!(late.images()[0], held);
    // A recording meanwhile has the held image, repeated.
    let out = b.run(&["--json", "do", "cam", "rec", "duration=400ms"]);
    ok(&out);
    assert!(
        out.data()["meta"]["frames"].as_u64().unwrap() >= 2,
        "{}",
        out.stdout
    );

    // Live again: new images at once, numbered far beyond the held one (no backlog).
    let out = b.run(&["--json", "set", "cam", "freeze", "off"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], false);
    let n = view.images().len();
    wait_until("live images", || {
        view.images()[n..].iter().any(|j| *j != held)
    });
    let fresh = view.images()[n..]
        .iter()
        .map(|j| number(j))
        .filter(|&x| x != number(&held))
        .collect::<Vec<_>>();
    assert!(
        fresh[0] > number(&held) + 40,
        "the camera's current image, not a backlog: {} then {fresh:?}",
        number(&held)
    );
    let snap = b.run(&["--json", "do", "cam", "snap"]);
    ok(&snap);
    assert_ne!(
        std::fs::read(snap.data()["file"].as_str().unwrap()).unwrap(),
        held
    );

    // The freeze ends with the stream.
    ok(&b.run(&["--json", "set", "cam", "freeze", "on"]));
    view.stop();
    late.stop();
    wait_until("every ffmpeg to exit", || {
        b.ffmpeg_pids().into_iter().all(|p| !alive(p))
    });
    let out = b.run(&["--json", "get", "cam", "freeze"]);
    ok(&out);
    assert_eq!(out.data()["values"]["freeze"], false);
    let view = Viewer::start(b.cmd(&args));
    wait_until("images of the new stream", || view.images().len() >= 3);
    let out = b.run(&["--json", "get", "cam", "freeze"]);
    assert_eq!(out.data()["values"]["freeze"], false, "{}", out.stdout);
    view.stop();
}
