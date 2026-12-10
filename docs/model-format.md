# Model format

A **model** describes what's true for every unit of a product. It lives at
`<vendor>/<model>/model.toml` in a `models/` folder and is used by devices with
`model = "<vendor>/<model>"`. A **device** (in the user's `desk.toml`) adds what's specific to one
bench: how it gets mains power, names, bench limits, which unit.

Machine-readable: [`schemas/model.schema.json`](../schemas/model.schema.json)
(for editors: `#:schema ../../../schemas/model.schema.json` as the first line). desk
validates more than the schema can express: `desk model check`.

## Example

```toml
[model]
id       = "fnirsi/ips3608"
name     = "FNIRSI IPS3608"
requires = "desk-operator >= 0.1"
status   = "tested"
tested   = ["hardware V1.1 / firmware V1.2 (Nov 2026)"]
sources  = ["https://github.com/hamsternz/fnirsi_psu"]

[source]
script  = "../shared/dps150_protocol.lua"
port    = { usb_vid = 0x2e3c, usb_pid = 0x5740 }
ratings = { max_voltage = 36.0, max_current = 8.0, max_power = 285.0 }

[source.params]
name        = "IPS3608"
settle_ms   = 1000
input_query = true
status = { voltage_set = 4, current_set = 8, voltage = 12, current = 16, power = 20, temperature = 24, charge = 99, energy = 103, output = 107, protection = 108, mode = 109 }
```

## `[model]`

| Field | Required | Type | Meaning |
|---|---|---|---|
| `id` | **yes** | `"vendor/model"` | lowercase letters, digits, `-`, `_`; must match the folder |
| `name` | **yes** | string | human-readable model name; default name of devices using it |
| `requires` | **yes** | `"desk-operator >= x.y"` | oldest desk the driver works with (checked) |
| `status` | **yes** | `"community"` \| `"tested"` | `tested` only after a smoke test on real hardware |
| `tested` | if `tested` | list of strings | hardware/firmware versions it was tested with |
| `sources` | no | list of strings | manuals, protocol docs, community work it's based on |

No other fields. What kind of device it is follows from its capabilities.

## Capabilities

Every top-level table other than `[model]` is a capability; the table's name is its key. Each is
a **script binding**: models never use `provider = …` (providers such as Home Assistant are set
up per bench).

| Table | Capability | Driver functions (see [`docs/scripting.md`](scripting.md)) | Required |
|---|---|---|---|
| `[power]` | `power_switch` (mains), well-known | `on`, `off`; optional `state` | nothing |
| `[source]` | `voltage_source` (a bench power supply), well-known | `set_voltage`, `set_current`, `set_output`, `read`; optional `open`, `close`, `info` | `ratings` with `max_voltage`, `max_current` |
| any other name (`[meter]`, `[heater]`, …) | a **declared** capability | `read`, `set`, `action`, `stream` as its declarations need; optional `open`, `close` | at least one of `values`, `settings`, `actions`, `streams` |

Names: lowercase letters, digits, `_`; not `mains` and not a device key (`name`, `model`, `aliases`,
`limits`). A table without declarations (e.g. a typo like `[sorce]`) is an error, not a new
capability.

The well-known capabilities have names fixed by the core, so every power supply looks the same:
`source` has the settings `voltage`, `current`, `output` and the values `measured_voltage`,
`measured_current`, `measured_power`, `mode`, `protection`, `temperature`, `input_voltage`,
`charge`, `energy` (whatever the driver's `read()` reports), and the core's stricter rules
(setpoints before switching on, switching off first, protection handling). `source` may declare
`channels`, but no extra values, settings or actions yet.

### Declarations (declared capabilities)

```toml
[heater]
script = "iron.lua"
port   = { usb_vid = 0x1234, usb_pid = 0x5678 }

[heater.values]                    # what the device reports
temperature = { type = "number", unit = "°C", doc = "tip temperature" }

[heater.settings]                  # what it reports and you can change, applied in this order
setpoint = { type = "number", unit = "°C", min = 50, max = 450, tolerance = 2 }
mode     = { type = "choice", choices = ["normal", "boost"] }

[heater.actions]                   # what it does on request
standby = { switches = true, doc = "heater to standby temperature" }
boost   = { switches = true, args = { seconds = { type = "number", unit = "s", min = 1, max = 60 } } }
```

| Field | For | Meaning |
|---|---|---|
| `type` | all | `number`, `boolean`, `choice`, `string` (required) |
| `unit` | numbers | the unit (see *Units*); a number without one is unitless |
| `units` | number **values** | the possible units of a value whose unit changes (a multimeter's reading); the driver returns `{ value = 4.98, unit = "V" }` |
| `min`, `max` | numbers | the device's range, **enforced by desk** before anything is sent |
| `tolerance` | numbers | how far a read-back may differ and still count as confirmed (default 0.5 % or 0.011) |
| `choices` | choices | the allowed strings |
| `doc` | all | what it means |
| `switches` | settings, actions | a physical effect (heats, outputs, moves). Settings default to `true`; actions must say it; values can't switch |
| `args` | actions | the action's arguments, declared like settings; required unless they have a `default` or are `optional` |
| `default` | arguments | the value used when the argument is left out: a number in the declared unit, `true`/`false`, a choice or a string. It must pass the argument's own type and range |
| `optional` | arguments | `true`: may be left out, and the driver then doesn't get it. Not together with `default` |
| `produces` | actions | `"file"`: the action writes a file (see *Actions that produce a file*) |

`channels = 2` (or `channels = ["ch1", "ch2"]`) on a capability gives every value, setting and
action once per channel: the driver gets `ctx.channel`, users address `<device>:<channel>`.

Names are unique within a capability (values, settings, actions and streams together); where two
capabilities of a device use the same name, users write `<capability>.<name>` (`heater.setpoint`).

### Actions that produce a file

```toml
[capture.actions.capture]
switches = false
produces = "file"
doc      = "capture a bounded window"

[capture.actions.capture.args]
duration   = { type = "number", unit = "s", min = 0.000001, max = 600 }   # required
samplerate = { type = "number", unit = "Hz", default = 10e6 }             # may be left out
trigger    = { type = "string", optional = true }                         # may be absent (nil)
```

The driver's `action(ctx, name, args)` gets `ctx.output`, a handle to the file desk owns. It
passes it to a host function that fills it (`into = ctx.output`) and returns `{ format = "…" }`
plus anything it wants to report (see [`scripting.md`](scripting.md)). desk decides where the file
goes, caps its size and removes it when the action fails. `desk do <device>` without arguments
lists the arguments while a required one is missing, with defaults and which are optional.

`default`, `optional` and `produces` came with desk 0.4: a model that uses them needs
`requires = "desk-operator >= 0.4"`.

### Streams

A stream is live data the device delivers until it is stopped, for other programs
(`desk stream`, see [`streaming.md`](streaming.md)):

```toml
[capture.streams.samples]
content = "logic"
doc     = "live samples"

[capture.streams.samples.args]
samplerate = { type = "number", unit = "Hz", default = 10e6 }
channels   = { type = "string", default = "D0,D1,D2,D3,D4,D5,D6,D7" }
```

| Field | Meaning |
|---|---|
| `content` | what the bytes are (required; lowercase letters, digits, `_`). `logic` is well-known: the driver's description must give `unit_size` (bytes per sample, 1 to 8), `samplerate` and `channels`, the names in **bit order** (the first is bit 0 of a sample). `mjpeg` is well-known too: every unit is one whole JPEG image (units differ in size, `unit_size` is 0), and the description gives `width` and `height` (`fps` optional); `ctx.video.stream` fills it. Any other name is the model's own, and its bytes are opaque to desk |
| `doc` | what it delivers |
| `args` | its arguments, declared like an action's (required unless they have a `default` or are `optional`) |

A capability may have only streams. The driver's `stream(ctx, name, args)` describes the data
once with `ctx.describe{ into = ctx.output, … }`, then fills `ctx.output` until the source ends
(see [`scripting.md`](scripting.md)). A user's config can't change a stream's `content`. Streams
came with desk 0.4, like `produces`; `mjpeg` with 0.6.

### Connections: `port`, `sigrok` and `video`

A binding says how its driver reaches the device, and the driver can reach nothing else:

| Key | What | In the model | Per bench (desk.toml) |
|---|---|---|---|
| `port` | a serial port (`ctx.serial`) | `usb_vid`, `usb_pid` | `serial_number`, `path` |
| `sigrok` | a device that sigrok drives (`ctx.sigrok`, see [`sigrok.md`](sigrok.md)) | `driver` (required), `build` | `conn`, `backend` |
| `video` | a V4L2 camera (`ctx.video`, see [`video.md`](video.md); Linux) | `usb_vid`, `usb_pid` | `serial_number`, `usb_path`, `device`, `backend` |

```toml
[capture]
script = "driver.lua"
sigrok = { driver = "vendor-driver-name", build = "https://…/releases" }
```

`driver` is sigrok's driver id (`desk sigrok drivers`). `build` is optional: where a sigrok build
with this driver comes from when stock sigrok has none. It only appears in hints. `desk model
check` rejects `conn` and `backend` in a model. `sigrok` came with desk 0.4, like `produces`.

```toml
[camera]
script = "driver.lua"
video  = { usb_vid = 0x0ac8, usb_pid = 0x3420 }
```

A camera's USB ids are often a chip vendor's generic ones: its driver checks `ctx.video.info().card`
first and refuses other cameras. A model can't name the unit (`desk model check` rejects the
per-bench keys). A camera binding (with no `port` or `sigrok` next to it) shares the device with a
running stream: its commands run while the stream does, and its still images and recordings come
from that stream ([`video.md`](video.md)). `video` came with desk 0.6.

### Units

Models use these symbols (`desk model check` rejects `"C"` for `"°C"`); users may type the
spellings in the middle column, with SI prefixes where allowed. Prefixes are case-sensitive (`m`
milli, `M` mega), unit letters are not.

| Unit | Typed as | Prefixes |
|---|---|---|
| `V`, `A`, `W` | `v`, `a`, `w` | yes |
| `Ω` | `ohm`, `r`, `Ω` | yes |
| `Hz`, `F`, `H`, `g`, `Pa`, `Ah`, `Wh` | lowercase | yes |
| `s` | `s`, also `min`, `h` | yes |
| `°C` | `c`, `°c`, `degc` | no |
| `K` | `k` | yes |
| `%` | `%` | no |

Other units (`ppm`, `%RH`, `dBm`) are allowed: typed exactly as declared (any case), no prefixes.
Values always come out in the declared unit, without prefixes.

Fields of a capability table:

| Field | Required | Meaning |
|---|---|---|
| `script` | **yes** | Lua driver, relative to this file (often `../shared/<protocol>.lua`) |
| `ratings` | per capability (above) | the device's maximums in the capability's standard form. **Enforced by desk**, not by the driver |
| `params` | no | data for the driver, **validated against the driver's `PARAMS`** (see below) |
| `port` | no | `usb_vid`, `usb_pid` of the model. Per-unit values (`serial_number`, `path`) belong in the user's config |
| `timeout` | no | per command, e.g. `"10s"` (defaults: 30 s power, 10 s source) |

### Ratings (`voltage_source`)

| Field | Required | Unit |
|---|---|---|
| `max_voltage` | **yes** | V, > 0 |
| `max_current` | **yes** | A, > 0 |
| `max_power` | no | W, > 0 (informational) |
| `voltage_tolerance` | no | V, > 0: how far a read-back voltage setpoint may differ and still count as confirmed |
| `current_tolerance` | no | A, > 0: the same for the current setpoint |

desk refuses anything above the ratings before the driver is called (`limit_exceeded`). If a driver
also reports maximums from the device (`info()`), the stricter value wins. Only state what you
know: leave `max_power` out rather than guess.

Without a tolerance, a setpoint counts as confirmed within 0.5 % or 0.011, whichever is larger.
That is generous for small setpoints (5 mA is "confirmed" at 15 mA), so state the tolerance when
the device's documentation gives its resolution or accuracy: for a supply that resolves 1 mA,
`current_tolerance = 0.001`. A driver may report both from `info()` as well; the stricter wins.

### Driver params (`PARAMS`)

Every driver in `models/` declares what it accepts (may be empty):

```lua
PARAMS = {
  name      = { type = "string", doc = "expected model name" },
  settle_ms = { type = "number", default = 300, doc = "wait before measuring after a command" },
  address   = { type = "integer", required = true, doc = "bus address" },
}
```

`type`: `string`, `number`, `integer`, `boolean`, `table`, `array`. desk rejects unknown params
(typos), wrong types and missing required ones, and fills in defaults, so drivers can rely on
`ctx.params.settle_ms` being set. `desk model show <id>` lists a model's driver params.

## On the user's side

```toml
[devices.psu]
model  = "fnirsi/ips3608"
power  = { provider = "ha", entity = "switch.desk_outlet_2" }  # how this unit gets mains
source = { port = { serial_number = "0123456789AB" } }         # which unit (merged into [source])
limits = { source = { voltage = 12, current = 2 } }            # bench safety, per capability

[devices.iron]
model  = "acme/iron-t12"
heater = { port = { serial_number = "…" } }
limits = { heater = { setpoint = 380, ch2 = { setpoint = 300 } } }   # a number = maximum, or
                                                                       # { min, max }; per channel

[devices.la]
model   = "acme/la-8"
capture = { sigrok = { conn = "1.23", backend = "acme" } }   # which unit, which sigrok build

[devices.scope]
model  = "acme/cam-4k"
camera = { video = { usb_path = "3-2.1" } }                # which camera: the USB port it's in
```

Limits are per capability and setting: a number is the maximum, `{ min = …, max = … }` both. A
table named like a channel overrides them for that channel, bound by bound: a channel that only
gives a `min` keeps the general `max`. A `min` above the `max` is an error. `source` limits are
maximums.

The device's tables **merge** into the model's key by key (tables merge, values replace). A
device table with its own `script` or `provider` replaces the model's binding entirely.

A device can tighten what its model states (lower `ratings` and `max`, higher `min`) but not
loosen it or change a declared name's `type`, `unit`, `choices` or `switches`: that is
`config_invalid`.

## Tooling

```sh
desk model new vendor/model --capability voltage_source --name "Vendor Model" \
    --max-voltage 30 --max-current 5 [--driver ../shared/x.lua] [--dir ./models]
desk model new vendor/model --capability heater --name "Vendor Model"   # a declared capability
desk model check [vendor/model | path/to/model.toml]
desk model show vendor/model
```

`new` creates `model.toml`, a driver skeleton with every required function and an empty `PARAMS`,
and a vendor `README.md` if there's none. It then runs `check`, which names whatever is still
missing (e.g. ratings left at `0.0`).
