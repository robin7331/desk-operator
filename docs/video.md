# Video cameras (V4L2)

USB cameras and microscope cameras that Linux drives (UVC, through V4L2) are a **connection
kind** to desk, like a serial port or sigrok: a model's binding says `video = { … }`, and its Lua
driver reaches the camera through `ctx.video` (see [`scripting.md`](scripting.md)): the camera's
controls, its formats, still images, recordings and a live stream.

desk runs two programs for that, with command lines it builds and checks itself (a driver never
passes arguments, paths or programs):

- `v4l2-ctl` (from v4l-utils) for the controls (`--list-ctrls-menus`, `--get-ctrl`, `--set-ctrl`),
  the formats (`--list-formats-ext`) and what a node is (`--info`);
- `ffmpeg` (5.1 or newer) for still images, recordings and the live stream.

```sh
desk do scope snapshot --output board.jpg             # one still image
desk do scope record duration=10s resolution=1920x1080
desk set scope brightness 60
desk stream scope live --latest | mpv --demuxer-lavf-format=mjpeg \
    --demuxer-lavf-o=framerate=60 --profile=low-latency --untimed --cache=no \
    --demuxer-readahead-secs=0 --demuxer-max-bytes=1MiB -
```

**Linux only.** On macOS and Windows a `video` binding fails with `provider_unreachable`.

## Getting the programs

Install `v4l-utils` and `ffmpeg` from your package manager. desk finds both on `PATH` as the
backend `video`, with no configuration. Other builds go in a provider of their own:

```toml
[providers.cams]
kind     = "video"
v4l2_ctl = "/opt/v4l/bin/v4l2-ctl"   # default: v4l2-ctl on PATH; relative to desk.toml, ~/ works
ffmpeg   = "~/ffmpeg/ffmpeg"         # default: ffmpeg on PATH
timeout  = "10s"                     # for the short queries (info, controls, formats)
```

A binding uses it with `backend = "cams"`.

Your user needs access to `/dev/video*`: on most distributions, membership in the `video` group.

## Which camera a device uses

A model names its USB ids; your `desk.toml` picks the unit if needed:

```toml
[devices.scope]
model  = "bresun/4k-max"
camera = { video = { usb_path = "3-2.1" } }   # optional, per bench
```

| Key | Who | Meaning |
|---|---|---|
| `usb_vid`, `usb_pid` | model | the product's USB ids |
| `serial_number` | you | the USB serial number (only where units have different ones) |
| `usb_path` | you | the USB port, as sysfs names it (`3-2.1`): stays the same while the camera stays plugged into the same port |
| `device` | you | a node such as `/dev/video2` or a `/dev/v4l/by-id/…` link. `/dev/videoN` numbers change between boots and replugs: prefer the others |
| `backend` | you | a `kind = "video"` provider (default `video`) |

desk looks through `/sys/class/video4linux`, keeps the nodes that capture video (a UVC camera also
has a metadata node, which it skips), and takes the one that matches everything given. None:
`endpoint_unavailable`. More than one: `config_invalid`, with the candidates.

`desk provider endpoints video` lists the cameras with their node, card name, bus, USB ids,
serial number and USB path, and what to put in a binding. `desk provider test video` shows the
programs' versions and how many cameras there are.

## Controls

`desk get` and `desk set` reach the camera's V4L2 controls through the driver. desk checks every
name against the camera's own list and every value against its range and step before it runs
`v4l2-ctl --set-ctrl`, and a menu control also takes an item's name. The driver reads the values
back after a `set`, so desk confirms them as for any device.

Controls work while a stream runs (V4L2 allows that).

## Still images and recordings

Actions that produce a file (`produces = "file"`) land like every capture: in the device's capture
folder or at `--output`, never overwriting, and nothing is left behind when they fail, time out,
are cancelled or exceed the size cap.

- **Still images:** `ctx.video.grab`. An MJPEG frame saved as JPEG is the camera's own image,
  byte for byte (cut out of ffmpeg's `-c:v copy` output); PNG, and anything from YUYV, is
  converted by ffmpeg. `skip` drops the first frames: auto exposure settles, and the first frame
  after opening a camera is often broken.
- **Recordings:** `ctx.video.record`, for a set duration. By default the camera's MJPEG frames are
  copied into Matroska (`.mkv`) without re-encoding: cheap even at 4K, large (about 20 MB/s for
  4K MJPEG). `encode = "h264"` (libx264) gives smaller files and allows `.mp4`, at a CPU cost that
  4K60 may not keep up with. ffmpeg ends a recording itself after the duration; a size cap stops
  it with `q`. **A cancelled recording (Ctrl-C) keeps nothing**, like every cancelled capture.

## The live stream

A model declares a stream with `content = "mjpeg"`, and its driver's `stream()` calls
`ctx.video.stream{ into = ctx.output, … }`. desk runs one ffmpeg that copies the camera's MJPEG
to its stdout, cuts it into whole JPEG images and passes each image as one unit to everyone who
runs `desk stream` (see [`streaming.md`](streaming.md)). The header gives `width`, `height` and
`fps`; `unit_size` is 0, since images differ in size.

The payload of `desk stream` is the images back to back: a standard MJPEG elementary stream.

```sh
desk stream scope live --latest | mpv --demuxer-lavf-format=mjpeg \
    --demuxer-lavf-o=framerate=60 --profile=low-latency --untimed --cache=no \
    --demuxer-readahead-secs=0 --demuxer-max-bytes=1MiB -
desk stream scope live | ffplay -f mjpeg -fflags nobuffer -framerate 60 -
desk stream scope live --duration 5s | ffmpeg -f mjpeg -i - -c copy clip.mkv
```

mpv needs `--demuxer-lavf-format=mjpeg`: without it, it detects the stream as a single image and
shows only the first one. `--untimed` shows each image when it arrives.

**Keep a live view live.** A viewer shows at most one image per refresh of the display, about as
fast as a 60 fps camera sends them, so a backlog that builds up once (at the start, or when the
machine is busy) never drains: the picture stays a second or two behind. `--latest` makes `desk
stream` skip whole images while its reader is still busy with an earlier one, instead of queueing
them, and the mpv options above keep mpv from building its own backlog (`framerate=60`: the raw
stream has no timestamps, and mpv would assume 25 fps). Leave `--latest` off when every image
matters (piping into ffmpeg to record).

### Looking while the live view runs

A camera streams to one program at a time. While a device's stream runs in desk's daemon,
commands whose connections can share it run beside the stream instead of waiting (or failing
`busy`): for a camera, every command does. Then:

- `grab` takes the next whole image of the running stream (a PNG is converted from it);
- `record` writes the stream's images for the duration (stamped with their arrival time);
- controls are read and changed as usual;
- a size, pixel format or rate other than the stream's fails with `endpoint_unavailable`
  (`busy: it is streaming …`): leave them out, or stop the stream first.

The result's `from` says `camera` or `stream`.

### Freezing the live view

A driver may offer a setting that holds the picture of its running stream (`ctx.video.freeze`;
the `bresun/4k-max` calls it `freeze`):

```sh
desk set scope freeze on     # every viewer now shows the same still image
desk get scope freeze        # true while frozen
desk set scope freeze off    # live again at once
```

- **Held in desk, per running stream.** The camera keeps streaming into desk while frozen: desk
  goes on reading ffmpeg and drops its images, so `off` passes on the camera's very next image,
  with no backlog to catch up on. The camera's own picture (its HDMI output) is not touched.
- **What everyone gets meanwhile.** The held image goes out again every 100 ms (10 images per
  second; at the stream's own `fps` when that is lower), as ordinary blocks with their own `seq`
  and `offset`: every viewer, `--latest` or not, and one that joins later shows the same still
  picture.
- **Snapshots** taken meanwhile are that held image, at once (`skip` doesn't apply): what the
  user sees is what an agent sees. **Recordings** meanwhile contain the held image, repeated at
  that rate; their frames are stamped with their arrival time, so the still lasts as long in the
  file as it did on screen.
- **Only while the stream runs.** `freeze on` without a running stream is refused
  (`endpoint_unavailable`: "no live stream runs"), as is a freeze before the stream's first image;
  `off` always works. Without a stream, `freeze` reads `false`. When the stream ends, the freeze
  ends with it: the next stream starts live.
- **The stall timeout still applies.** It looks at the camera, not at what desk sends: a camera
  that keeps streaming keeps a frozen stream alive however long it stays frozen, and a camera that
  stops sending ends it after 10 s as usual.

A viewer that wants to show a "FROZEN" label asks `desk get scope freeze --json`
(`data.values.freeze`); the stream itself carries no flag (repeated images look like any other).

## Troubleshooting

| Error | Meaning | What to do |
|---|---|---|
| `provider_unreachable`: v4l2-ctl (or ffmpeg) not found | Not on PATH, or not at the provider's path | Install v4l-utils and ffmpeg, or set `v4l2_ctl`/`ffmpeg` |
| `provider_unreachable`: work on Linux only | macOS or Windows | — |
| `endpoint_unavailable`: no camera matches | Nothing in sysfs fits the binding | Plugged in? `desk provider endpoints video` |
| `config_invalid`: several cameras match | Two cameras fit | Add `usb_path` (or `serial_number`) to the binding |
| `endpoint_unavailable`: the camera is busy | Another program streams from it (a viewer, a video call) | Close it, or watch through `desk stream` instead |
| `endpoint_unavailable`: no permission | No access to `/dev/video*` | Join the `video` group, log in again |
| `endpoint_unavailable`: busy: it is streaming | A size or rate that differs from the running stream | Use the stream's, or stop the stream |
| `endpoint_unavailable`: no live stream runs | `freeze on` without a running stream | Start the live view first (`desk stream scope live …`) |
| `timeout` | The camera sent nothing in time | Replug it; try a smaller size |
| `limit_exceeded` | A recording grew over the size cap | A shorter recording, `encode=h264`, or `--max-size` |
| `script_failed` with ffmpeg's or v4l2-ctl's text | Anything else they refused | Usually a mode the camera doesn't have: `ctx.video.formats()` lists them |

## Trying it without hardware

The tests run against a fake `v4l2-ctl`, a fake `ffmpeg` and a fake sysfs
(`tests/support/video.rs`; `DESK_SYSFS_ROOT` points desk at it, for tests only).
