### Desk Operator - One CLI for your whole electronics bench

![A power supply, multimeter, soldering station, DC load and mains strip, all cabled to one terminal running desk commands](docs/banner.png)

[![CI](https://github.com/robin7331/desk-operator/actions/workflows/ci.yml/badge.svg)](https://github.com/robin7331/desk-operator/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/robin7331/desk-operator)](https://github.com/robin7331/desk-operator/releases/latest)
[![Downloads](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Frobin7331%2Fdesk-operator%2Fbadges%2Fdownloads.json)](https://github.com/robin7331/desk-operator/releases)
[![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-informational)](#install)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](https://rustup.rs)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Last commit](https://img.shields.io/github/last-commit/robin7331/desk-operator)](https://github.com/robin7331/desk-operator/commits/main)
[![Stars](https://img.shields.io/github/stars/robin7331/desk-operator?style=flat)](https://github.com/robin7331/desk-operator/stargazers)

One interface for the equipment on an electronics bench: power supplies, multimeters, DC loads,
soldering irons and switched mains outlets. `desk` is a single command-line tool, and every command
also works for scripts and agents with `--json`.

```sh
desk power on psu
desk set psu voltage 5v current 500ma output on
desk get dmm
desk watch dmm
```

## Install

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/robin7331/desk-operator/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/robin7331/desk-operator/main/install.ps1 | iex
```

Both verify the download and offer to install the agent skills. To update later, run
`desk update` (`desk update --check` only looks), or the install command again.

To build from source instead, you need [Rust](https://rustup.rs) (stable, 1.89 or newer). On Linux
the build also needs the libudev development files and `pkg-config` (Debian and Ubuntu:
`sudo apt install libudev-dev pkg-config`; other distributions name the package differently):

```sh
git clone https://github.com/robin7331/desk-operator
cd desk-operator
cargo install --locked --path .
```

Models are compiled into `desk`, so a new device arrives with the next build.

## Let an agent set up your bench

`desk` ships with agent skills, so your coding agent can guide you through bringing in your devices.
Install them once (the install command above offers this too):

```sh
desk skill install --global   # Claude Code; for another agent: --dir <its skills folder>
```

Then tell your agent what's on your bench, for example:

> Set up my bench with desk. I have a FNIRSI IPS3608 and a multimeter that may not be supported yet.
> Ask me what you need.

- **A supported device:** the agent adds it to your `desk.toml` and asks for your limits.
- **A device desk doesn't know yet:** the agent researches its protocol, writes and tests a driver
  against a fake device, smoke-tests it with you, and can open a pull request to share it.
- **Your hardware stays in your hands:** the skills tell the agent to change things only when you
  ask, and to wait for your OK before each step that switches something while adding a device.

## Set up your bench by hand

Your devices go in `desk.toml`. `desk schema --json` shows where it's expected (`data.config.path`),
and [`examples/desk.toml`](examples/desk.toml) is a sample that runs without any hardware:

```sh
desk --config examples/desk.toml power status
```

A device from the list below only needs its model, plus anything specific to your bench:

```toml
[devices.dmm]
model = "owon/xdm1041"
power = { provider = "ha", entity = "switch.desk_outlet_1" }   # optional: how it gets mains power
```

`desk device show <device>` lists what a device can do, and leaving out arguments
(`desk set <device>`) lists the options. `desk completions <shell>` adds Tab completion.

Logic analyzers and other devices that [sigrok](https://sigrok.org) drives work through
`sigrok-cli`, installed separately: `desk do la capture duration=2s` writes a capture file, and a
meter or supply that sigrok drives works with `desk get|set|watch`. See
[`docs/sigrok.md`](docs/sigrok.md), and try it with sigrok's demo device:
`desk --config examples/sigrok/desk.toml do la capture duration=200ms` or `… get dmm`.

USB cameras and microscopes (V4L2, Linux) work through `v4l2-ctl` and `ffmpeg`: `desk do scope
snapshot` saves a still image, `desk do scope record duration=10s` a video, `desk get|set` reach
the camera's controls, and `desk stream scope live` is the live picture as JPEGs, which a viewer
shows while snapshots keep working. See [`docs/video.md`](docs/video.md).

Other programs get a device's live data from desk at full bandwidth with `desk stream`, for
example a logic analyzer's samples for your own analyzer: `desk stream la samples | my-tool`. desk
keeps owning the device and shares the stream with every program that asks. See
[`docs/streaming.md`](docs/streaming.md).

## Supported devices

| Device | Type | Status |
|---|---|---|
| [Bresun 4K Max](models/bresun/README.md) | Microscope camera (USB, V4L2; Linux) | community |
| [FNIRSI DPS-150](models/fnirsi/README.md) | Power supply | community |
| [FNIRSI IPS3608](models/fnirsi/README.md) | Power supply | tested |
| [OWON OEL1515](models/owon/README.md) | DC load | community |
| [OWON XDM1041](models/owon/README.md) | Multimeter | community |
| [Sipeed SLogic32U3](models/sipeed/README.md) | Logic analyzer | community |

`tested`: smoke-tested on real hardware. `community`: not fully verified on hardware, see the vendor
README. `desk model list` shows what your build includes.

> [!WARNING]
> **Use at your own risk.** Device models and drivers may be community-provided, and even `tested`
> only means a smoke test on one unit. `desk` switches real mains power, outputs and heaters, so a
> bug or a wrong setting can damage your equipment or whatever is connected to it. Set your own
> `limits`, try new devices with nothing connected, and check the results. desk comes without any
> warranty (see [License](#license)).

## Add a device

```sh
desk model new acme/psu-3000 --capability voltage_source --name "ACME PSU 3000" \
    --max-voltage 30 --max-current 5
```

This creates a working folder next to your `desk.toml`, and desk uses it right away. To contribute
it, see [`models/README.md`](models/README.md). An agent can walk you through all of it:
`desk skill install` installs the `desk-add-device` skill.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your
option. You can use desk for anything, also commercially.

Unless you state otherwise, any contribution you submit for inclusion in this project is licensed
under the same two licenses, without any additional terms or conditions.
