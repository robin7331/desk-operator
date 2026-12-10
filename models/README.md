# Models

A **model** holds what's true for every unit of a product (driver, USB ids, ratings, what it can
do, sources). Nothing in here is about a particular bench: how *your* device gets mains power, your
names, your bench `limits` and which unit you have stay in your own `desk.toml`.

`build.rs` compiles this folder into `desk`, so a model added here reaches everyone with the
next build. The list of devices is in the [main README](../README.md#supported-devices).

## Using a model

```toml
[devices.psu]
model  = "fnirsi/ips3608"                                    # everything model-specific
power  = { provider = "ha", entity = "switch.desk_outlet_2" } # yours: how this unit gets mains
source = { port = { serial_number = "0123456789AB" } }        # yours: which unit (merged in)
limits = { source = { voltage = 12, current = 2 } }           # yours: bench safety
```

Your own values **merge** into the model's bindings key by key (tables like `port` and
`params` merge, other values replace). A binding of your own with `script` or `provider` replaces
the model's binding entirely. A device can tighten what the model states (lower `ratings` and
`max`, higher `min`) but not loosen it: that is `config_invalid`.

desk looks models up in this order, first match wins:

1. `models/` next to your `desk.toml`: your own models
2. directories in `$DESK_MODELS`: e.g. this folder in a clone, to test changes without rebuilding
3. the models bundled into desk

## Layout

```
models/
  <vendor>/
    README.md                  protocol notes, sources, known gaps, observed behavior
    shared/<protocol>.lua      drivers shared by several models (protocol families)
    <model>/model.toml        one folder per model
tests/
  model_<vendor>_<family>.rs  the driver against a fake device, one file per protocol family
```

The format is specified in [`docs/model-format.md`](../docs/model-format.md) (JSON Schema
for editors: [`schemas/model.schema.json`](../schemas/model.schema.json)),
the Lua host API in [`docs/scripting.md`](../docs/scripting.md). In short: `[model]` with `id`,
`name`, `requires`, `status` (`community` | `tested`), optional `tested` and `sources`; one table per
capability (`[source]` for power supplies, or a declared capability such as `[meter]` with its
`values`, `settings` and `actions`), each with a `script`, ratings or ranges (enforced by desk), and
`params` for the driver.

Rules:

- **Scripts only.** A model may not use `provider = …`: providers (Home Assistant, …) are
  set up per bench.
- **Model facts only.** No entity ids, no bench limits, no serial numbers.
- **Prefer data over code.** If two models differ only in numbers (byte offsets, timings), share
  one driver and put the numbers in each model's `params`.
- **Identify the model** before sending anything when the USB id isn't unique to it (many
  microcontroller vendors use one generic id for all their customers' products).
- **Honest status and ratings:** `tested` only after a real smoke test, with versions in `tested`.
  Leave a rating out rather than guess it. Drivers report only what the device really tells them.
- **No workarounds for missing desk features.** If a device needs something desk can't do (a new
  connection type, a host API function), that's a change to desk itself, not a driver hack.

### Devices that sigrok drives

A model can reach its device through sigrok instead of a serial port: `sigrok = { driver = "…" }`
on its binding, plus `build = "https://…"` when stock sigrok lacks the driver and a vendor build
has it. The driver script captures with `ctx.sigrok.acquire{ … }`, and a meter, supply or load
reads and changes values with `ctx.sigrok.measure`, `get` and `set` in its `read()` and `set()`
(see [`docs/scripting.md`](../docs/scripting.md) and [`docs/sigrok.md`](../docs/sigrok.md)).
Users add `conn` and `backend` in their own config. `desk sigrok drivers`, `desk sigrok show
<driver>` and `desk provider endpoints sigrok` help with finding the driver id, its channels,
channel groups and config keys, and the device.

```lua
function read(ctx)
  local v = ctx.sigrok.get{ keys = { "voltage_target", "enabled" }, group = "CH1" }
  local m = ctx.sigrok.measure{ channels = { "CH1" } }[1]
  return { voltage = v.voltage_target, output = v.enabled, measured = m and m.value }
end
function set(ctx, name, value)
  local key = ({ voltage = "voltage_target", output = "enabled" })[name]
  ctx.sigrok.set{ config = { [key] = value }, group = "CH1" }
end
```

Declare settings only when the device keeps them between runs of `sigrok-cli` and `get` reads
them back: desk confirms a setting by reading it again. A device that forgets them declares
values only.

Its test uses a fake `sigrok-cli` (`tests/support/fake_sigrok_cli.rs`, built by `cargo test`),
so neither CI nor contributors need sigrok or the device. `tests/support/sigrok.rs` sets up a
bench whose backend `fake` is the fake program, and the test asserts the exact command line desk
built:

```rust
#[path = "support/sigrok.rs"]
mod sigrok;

let b = sigrok::SigrokBench::new(
    "[devices.la]\nmodel = \"acme/la-8\"\ncapture = { sigrok = { backend = \"fake\" } }\n",
);
b.fake.drivers("acme-la ACME LA").devices("acme-la - ACME LA with 8 channels: D0 D1 D2 D3 D4 D5 D6 D7");
let out = b.run(&["--json", "do", "la", "capture", "duration=10ms"]);
assert_eq!(b.fake.captures()[0][..4], ["-d", "acme-la", "--config", "samplerate=1000000"]);
```

The fake's scenario (its drivers, devices, and behaviour such as a busy or missing device, a slow
capture or a failure with a given message) is described at the top of `fake_sigrok_cli.rs`. For
values and settings, give it the device's config (`b.fake.device_config("CH1/voltage_target=0.0")`,
which `--get` answers and `--set` keeps), its channel groups (`b.fake.groups(…)`) and the lines
a measurement prints (`b.fake.readings("P1: 4.98 V DC")`), and assert `b.fake.gets()`,
`b.fake.sets()` and `b.fake.measures()`. `tests/sigrok_values.rs` has examples.

A logic analyzer can also declare a **stream** for live samples (`desk stream`, see
[`docs/model-format.md`](../docs/model-format.md)). Its driver describes the data once, then
lets sigrok fill it until the stream is stopped:

```toml
[capture.streams.samples]
content = "logic"
args    = { samplerate = { type = "number", unit = "Hz", default = 1e6 }, channels = { type = "string", default = "D0,D1,D2,D3" } }
```

```lua
function stream(ctx, name, args)
  local channels = {}
  for c in string.gmatch(args.channels, "[^,]+") do channels[#channels + 1] = c end
  -- One byte per sample for up to 8 channels (check what your device's output gives for more).
  ctx.describe{ into = ctx.output, unit_size = 1, samplerate = args.samplerate,
                channels = channels }
  ctx.sigrok.acquire{ config = { samplerate = args.samplerate }, channels = channels,
                      continuous = true, format = "binary", into = ctx.output }
end
```

`channels` is in **bit order**: the first is bit 0 of each sample. sigrok's `binary` output packs
the enabled channels in the order they are given, so describe them in the order you pass them.
Test it with the fake: with `-O` and no `-o` it writes its pattern (byte `i` is `i % 251`) to
stdout, endlessly with `--continuous`; `b.fake.streams()` are those calls and
`b.fake.stream_pids()` their processes. `tests/sigrok_streams.rs` has examples.

### Cameras (V4L2)

A USB camera or microscope camera that Linux drives (UVC) is reached through V4L2:
`video = { usb_vid = 0x…, usb_pid = 0x… }` on its binding, and `ctx.video` in its driver (see
[`docs/scripting.md`](../docs/scripting.md) and [`docs/video.md`](../docs/video.md)). desk runs
`v4l2-ctl` and `ffmpeg` with command lines it builds; users pick the unit with `usb_path`,
`serial_number` or `device` in their config. `desk provider endpoints video` lists the cameras,
and `v4l2-ctl -d /dev/videoN --list-ctrls-menus --list-formats-ext` shows what one has.

- Check `ctx.video.info().card` in `open()`: cheap cameras share generic USB ids.
- Settings map to V4L2 controls (`ctx.video.get{ … }` in `read()`, `ctx.video.set{ … }` in
  `set()`). Leave out controls a firmware misuses, and say why in the vendor README.
- Still images and recordings are actions with `produces = "file"` (`ctx.video.grab`,
  `ctx.video.record`); the live picture is a stream with `content = "mjpeg"`
  (`ctx.video.stream`). While the stream runs, the actions take its images, so an agent can look
  while a viewer shows the stream.
- A `freeze` setting (boolean, `switches = false`) can hold the live picture: `ctx.video.freeze(value)`
  in `set()`, `ctx.video.frozen()` in `read()`. desk keeps that state with the running stream.

```lua
function open(ctx)
  if ctx.video.info().card ~= "Acme Cam: Acme Cam" then error("not an Acme Cam") end
end
function action(ctx, name, args)
  local r = ctx.video.grab{ into = ctx.output, width = 1920, height = 1080, skip = 3 }
  return { format = r.format, extension = r.extension, from = r.from }
end
function stream(ctx, name, args)
  ctx.video.stream{ into = ctx.output, width = 1920, height = 1080 }
end
```

Its test uses a fake `v4l2-ctl` and a fake `ffmpeg` (`tests/support/fake_v4l2_ctl.rs`,
`fake_ffmpeg.rs`, built by `cargo test`) and a fake sysfs. `tests/support/video.rs` sets up the
bench; give it the camera's real `--list-ctrls-menus` and `--list-formats-ext` output, and assert
the command lines:

```rust
#[path = "support/video.rs"]
mod video;

let b = video::VideoBench::new("[devices.scope]\nmodel = \"acme/cam\"\n");
b.camera(video::Cam::new(2, "Acme Cam: Acme Cam").usb(0x1234, 0x5678, "1-2").ctrls(CTRLS).formats(FORMATS));
let out = b.run(&["--json", "set", "scope", "brightness", "60"]);
assert_eq!(b.v4l2_calls().last().unwrap(), &["-d", "/dev/video2", "--get-ctrl=…"]);
```

The fakes' scenario (a busy, missing or silent camera, the frame rate, a refused `set`) is
described at the top of each fake. `tests/model_bresun_4k_max.rs` and `tests/video.rs` have
examples.

## Contributing a model

An agent can walk you through all of it: `desk skill install` installs the `desk-add-device` skill
(research, probing, fake-device test, smoke test, pull request). By hand, in a clone of this
repository:

1. Branch (`device/<vendor>-<model>`), then
   `desk model new <vendor>/<model> --capability <name> --name "…" --dir models`.
2. Find out how the device talks: manuals, community protocol work, a capture of the vendor's
   software. Note sources in the vendor `README.md`. `desk port probe` sends documented
   read-only queries and dumps the replies as hex (it checks no limits: never send unknown
   commands).
3. Reuse a family driver if one fits (`--driver ../shared/x.lua`); otherwise implement the skeleton.
4. Fill in ratings, declarations, params and sources; `desk model check models/<vendor>/<model>/model.toml`;
   add a fake-device test in `tests/model_<vendor>_<family>.rs` (`#[path = "support/models.rs"] mod harness;`
   gives it this checkout's `desk`; for a sigrok device, `support/sigrok.rs` and its fake
   `sigrok-cli`).
5. Smoke-test on real hardware with nothing connected to the outputs, at low values, using
   `DESK_MODELS=$PWD/models`. Record what you observed (boot time, ramps, quirks) in the vendor
   `README.md`, and set `status`/`tested`.
6. Add the device to *Supported devices* in the main README, sorted by vendor and model (a test
   checks it).
7. Run `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt`.
8. Open a pull request: what the model supports, tested versions, what the smoke test
   verified, sources, known gaps.
