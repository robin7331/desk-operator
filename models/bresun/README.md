# Bresun

| Model | Name | Status |
|---|---|---|
| `bresun/4k-max` | 4K Max | community: controls read, snapshots, recordings and the live view tried on firmware V107 under Linux; control writes and the h264 path at 4K only on the fakes |

# 4K Max microscope camera

Sold as "BRESUN MC01 4K-MAX" ([product page](https://bresun.net/products/bresun-mc01-4k-max-high-definition-industrial-camera-hdmi-usb-4k-60-30fps-for-mobile-phone-repair-microscope-hd-camera-tools),
[English manual](https://drive.google.com/file/d/1Sb0UVMAFFwiIstk-l6Tl9d-7yxiBz079/view)). It has
HDMI out and a USB-C port; desk uses only the USB side: a standard UVC camera, reached through
V4L2 (`video` connection, `ctx.video`, [`docs/video.md`](../../docs/video.md)). Linux only, like
every `video` device.

## Setup

Install `v4l-utils` (for `v4l2-ctl`) and `ffmpeg` (5.1 or newer), and be in the `video` group.

```toml
[devices.scope]
model = "bresun/4k-max"
```

That finds the camera by its USB id. With two of them (or another camera on the same generic USB
id), pick the unit by the USB port it's plugged into: `desk provider endpoints video` lists the
cameras with their `usb_path`.

```toml
[devices.scope]
model  = "bresun/4k-max"
camera = { video = { usb_path = "3-2.1" } }
```

The serial number can't tell units apart: every unit reports "HH-4K MAX_000000".

## Use

```sh
desk do scope snapshot --output board.jpg            # the camera's own 4K JPEG, unchanged
desk do scope snapshot resolution=1920x1080 format=png
desk do scope record duration=30s                    # MJPEG copied into .mkv (about 20 MB/s at 4K)
desk do scope record duration=30s container=mp4 encode=h264 resolution=1920x1080
desk stream scope live --latest | mpv --demuxer-lavf-format=mjpeg \
    --demuxer-lavf-o=framerate=60 --profile=low-latency --untimed --cache=no \
    --demuxer-readahead-secs=0 --demuxer-max-bytes=1MiB -
desk set scope brightness 60 flicker 50hz
desk set scope freeze on                             # hold the live view (off: live again)
```

While `live` streams, `snapshot` and `record` take their frames from it (same size; `from` says
`stream`), so an agent can look while the live view is open. Without a stream they open the
camera themselves.

`freeze` holds the live view's picture in desk: every viewer, snapshot and recording gets the
same still image (sent again every 100 ms) while the camera keeps streaming, so `off` is live
again at once. It only works while `live` runs (`endpoint_unavailable` otherwise), reads `false`
without a stream and ends with it ([`docs/video.md`](../../docs/video.md)).

## Protocol

A UVC camera over USB 2.0, enumerated as `0ac8:3420`, manufacturer "YW", product "HH-4K MAX",
serial "HH-4K MAX_000000", V4L2 card name "HH-4K MAX: HH-4K MAX". The USB id is Z-Star's (no
Z-Star chip inside: the firmware sets ids and strings itself, and other cheap cameras use the same
id), so the driver checks the card name before anything else and refuses other cameras.

Formats (`v4l2-ctl --list-formats-ext`, firmware V107):

| Pixel format | Sizes and rates |
|---|---|
| MJPEG | 3840x2160, 1920x1080, 1280x720, 640x360, all at 60 fps |
| YUYV | 1920x1080 at 6, 1280x720 at 12, 640x360 at 30 fps |

There is no 1080p30 mode. The camera's controls and what desk calls them:

| Setting | V4L2 control | Range |
|---|---|---|
| `brightness`, `contrast`, `saturation`, `gain`, `sharpness` | same names | 0–100, default 50 |
| `flicker` | `power_line_frequency` | menu 0 off, 1 50 Hz, 2 60 Hz |
| `auto_exposure` | `auto_exposure` | menu: 1 manual, 3 aperture priority (auto) |
| `exposure` | `exposure_time_absolute` | 1–10000 in steps of 100 µs (330 = 33 ms) |
| `focus` | `focus_absolute` | 0–1280 |
| `autofocus` | `focus_automatic_continuous` | bool |
| `freeze` | none: desk holds its live stream (`ctx.video.freeze`) | bool |

## Observed behavior

On the tested unit (firmware V107, read over USB as `HICAM  SoftWare:V107`), Linux 7.2, uvcvideo:

- The first frame after opening the camera is often broken or black, and sometimes the size of
  the previous mode (ffmpeg then probes 1920x2160 for a 4K stream). `snapshot` and `record` drop
  3 frames by default (`skip`); a recording drops them before the copy, so the file says 3840x2160.
- 4K MJPEG at "60 fps" delivers about 45–50 frames a second: the JPEGs are 0.6–0.9 MB and USB 2.0
  can't carry more. 1080p delivers the full 60.
- `auto_exposure` reads 3 (auto), but its menu lists only "1: Manual Mode". A switch to manual
  could likely not be undone through V4L2 (uvcvideo refuses menu values the camera doesn't list),
  so the driver refuses both changes as long as the menu lacks either, and `exposure` (inactive
  while in auto) is only reported.
- Focus and autofocus writes are accepted but showed no visible optical change: the firmware has
  a lens-motor driver, but no motorized lens seems to be fitted. They are declared for
  completeness.
- `hue` once read back -1 and reads 3 on the tested unit (default 50): it isn't an image control
  on this firmware (next section).
- Smoke test: every setting reads back what was set. brightness, contrast, saturation and
  sharpness visibly change the picture; gain shows no change while auto exposure is on (the
  camera compensates); flicker can only show under flickering light; focus as above.
- **Settings made over USB are not kept**: after a mains cycle the camera starts with its own
  settings (those of its on-screen menu) again. Until something is written over USB, readback
  shows the defaults (50) whatever the camera really uses: on the tested unit the picture's
  saturation matched a USB value of about 39 while `saturation` read 50. Writing a value makes
  readback true from then on.
- From mains on, the camera shows up over USB after about 10 s.
- The live view: `freeze` and snapshots during a live stream were tested; two snapshots 1.5 s
  apart while frozen were identical.

## Known gaps

- **Left out on purpose:** `hue`, `gamma` and `backlight_compensation`. The firmware repurposes
  the UVC processing unit's selector 9 (gamma) to select a private image register and selector 6
  (hue) to carry its value; writes to these registers had no effect on V107. Selector 1
  (backlight compensation) carries the firmware's flashing protocol. A private system channel (an
  extension unit) can reboot the camera and rewrite its USB ids. None of this is exposed, and none
  of it should be written.
- **Firmware version:** only readable through that private channel (raw USB, uvcvideo unbound),
  so desk doesn't report it.
- **Nothing of the on-screen menu over USB:** the camera's own snap, record, freeze, playback,
  split views, measuring, grid, HDMI resolution and file naming are on the HDMI side only. Changing
  the USB resolution doesn't change the HDMI output. desk's snapshots and recordings are made on
  the computer. desk's own `freeze` setting holds desk's live stream (every viewer and
  snapshot), not the camera's HDMI picture.
- Control writes were not tried on the real camera (the smoke test was read-only); the command
  lines are covered by tests against fakes.
