# brownout

brownout monitors a UPS and shuts down the hosts it powers before the battery runs out. It's a
replacement for [Network UPS Tools](https://networkupstools.org/) (NUT), written in Rust.

It's early. The USB HID driver reads a real UPS and sends it commands. The simulator, the
shutdown policy, gRPC, and MQTT work. Cutting power to the UPS's outlets at the end of a shutdown
is untested on hardware.

## What it does

- Reads USB HID UPSes through the kernel's hidraw device.
- Shuts hosts down in the order set by a policy in one TOML file, and can dry-run the policy
  against a simulated UPS.
- Streams UPS state to client hosts over gRPC with mutual TLS.
- Publishes UPS state to MQTT with Home Assistant discovery.
- Exports metrics over OpenTelemetry (OTLP) and writes logs to journald.

## Hardware

brownout supports only the USB UPS models listed in [Hardware](docs/hardware.md), which also gives
each model's quirk fixes and caveats. To add yours, follow
[Dumping a new UPS](docs/dumping-a-ups.md).

## Supported systems

brownout runs on Linux hosts with systemd, glibc 2.34 or later, and polkit 121 or later. The .deb
installs on Debian 12 and Ubuntu 24.04, and on later releases of both. The RPM installs on current
Fedora releases.

brownout needs polkit 121 because older versions can't read the JavaScript rule that lets the
`brownout` user power the host off.

## Design

[docs/design.md](docs/design.md) describes how brownout works: the UPS model, drivers, shutdown
policy, gRPC API, MQTT output, telemetry, and packaging.

## Building

The build needs:

- Rust
- `protoc`, the Protocol Buffers compiler
- `pkg-config`
- the libudev headers, which are in `libudev-dev` on Debian and Ubuntu, and in `systemd-devel` on
  Fedora

Install `pkg-config` and the headers with your distribution's package manager.
[mise](https://mise.jdx.dev) installs the versions of Rust and `protoc` that `mise.toml` pins:

```sh
mise install
cargo build --release
```

To build the .deb and the RPM, install [cargo-deb](https://github.com/kornelski/cargo-deb) and
[cargo-generate-rpm](https://github.com/cat-in-136/cargo-generate-rpm). Each tool packages the
release binary that `cargo build --release` produced:

```sh
cargo install cargo-deb cargo-generate-rpm
cargo deb --no-build
cargo generate-rpm
```

## License

brownout is licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option.
