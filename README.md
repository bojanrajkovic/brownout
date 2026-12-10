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

brownout supports only the USB UPS models that it has a dump of:

- CyberPower CP1500PFCLCD.
- Goldenmate UPS-1500VA-10BKW01-UG, with caveats. We returned ours because it can't cut power to
  its outlets.
  - The UPS ignores the outlet command, so its outlets stay on after the hosts shut down. Because
    the hosts never lose power, they stay off when mains returns.
  - It reports its battery voltage as a fixed 13.20 V, whatever the charge.
  - It reports a runtime of zero for a few seconds when it switches between mains and battery.
    brownout treats that zero as unknown.
  - It reports low battery at about 30% charge.

To add yours, follow [Dumping a new UPS](docs/dumping-a-ups.md).

## Design

[docs/design.md](docs/design.md) describes how brownout works: the UPS model, drivers, shutdown
policy, gRPC API, MQTT output, telemetry, and packaging.

## Building

The build needs Rust and `protoc`, the Protocol Buffers compiler. [mise](https://mise.jdx.dev)
installs the versions that `mise.toml` pins:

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
