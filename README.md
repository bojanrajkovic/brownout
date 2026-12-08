# brownout

brownout monitors a UPS and shuts down the hosts it powers before the battery runs out. It's a
replacement for [Network UPS Tools](https://networkupstools.org/) (NUT), written in Rust.

It's early. Nothing runs yet.

## What it does

- Reads USB HID UPSes through the kernel's hidraw device. A quirks table corrects values from
  UPSes that deviate from the HID Power Device spec.
- Shuts hosts down in the order set by a policy in one TOML file, and can dry-run the policy
  against a simulated UPS.
- Streams UPS state to client hosts over gRPC with mutual TLS.
- Publishes UPS state to MQTT with Home Assistant discovery.
- Exports traces, metrics, and logs over OpenTelemetry (OTLP).

## Hardware

brownout supports only the UPSes that its author owns. Today that's a CyberPower CP1500PFCLCD on
USB.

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

## License

brownout is licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option.
