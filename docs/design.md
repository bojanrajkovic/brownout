# brownout design

brownout watches a UPS, decides when the hosts that the UPS powers must shut down, and shuts them
down in a safe order. One binary runs in two modes:

- **Server mode** runs on the host the UPS is plugged into. It reads the UPS over USB, runs the
  shutdown policy, and serves UPS state to clients and to MQTT.
- **Client mode** runs on every other host the UPS powers. It subscribes to the server's gRPC stream
  and powers its host off when the server sends a shutdown order.

```mermaid
flowchart LR
  ups[(UPS)] -- USB HID --> drv
  subgraph server [server host: brownout server]
    drv[driver thread] -- snapshots --> core[policy state machine]
    core --> grpc[gRPC server]
    core --> mqtt[MQTT publisher]
    core --> otel[OTLP metrics]
  end
  grpc <-- gRPC over mTLS --> client[client host: brownout client]
  mqtt --> broker[(MQTT broker)] --> ha[Home Assistant]
  otel --> collector[(OTLP collector)]
```

The rest of this document covers each part, in the order that data flows through them.

## Configuration

Each host has one TOML file, `/etc/brownout/brownout.toml`. brownout validates the file at startup.
If a key is invalid or unknown, brownout exits with an error that includes the key. Durations use
`humantime` syntax, such as `"120s"`.

A file with a `[ups.<key>]` table selects server mode, and a file with a `[client]` table selects
client mode. A file with both, or with neither, is invalid.

A server's file has one `[ups.<key>]` table, because brownout reads one UPS:

```toml
[ups.rack]
name = "Rack UPS" # display name
driver = "hid"    # or "sim", which also needs a `scenario` path
```

The key, `rack` here, identifies the UPS in MQTT topics and Home Assistant unique IDs. It may
contain lowercase letters, digits, `-`, and `_`. Changing `name` changes only what people see. A
blank `name` is invalid.

brownout reads each secret from a separate file. A key that ends in `_file`, such as
`password_file`, sets the path to that file.

## UPS model

brownout describes a UPS with its own typed model. The model replaces the flag strings, such as
`OL CHRG LB`, that Network UPS Tools (NUT) uses.

```rust
pub struct Snapshot {
    pub at: SystemTime,
    pub identity: DeviceIdentity, // vendor ID, product ID, model, serial number
    pub state: UpsState,
}

pub struct UpsState {
    pub power_source: PowerSource, // Mains | Battery | Bypass
    pub charge_state: ChargeState, // Charging | Discharging | Resting
    pub ups_low_battery: bool,     // what the UPS reports; the policy decides what it means
    pub alarms: Alarms,            // ReplaceBattery, Overload, ... as bitflags
    pub battery_charge: Option<Percent>,
    pub runtime: Option<Duration>,
    pub load: Option<Load>,
    pub real_power: Option<RealPower>,
    pub input_voltage: Option<Volts>,
    // ...
}

pub struct RealPower {
    pub watts: Watts,
    pub source: RealPowerSource, // Measured | Estimated
}
```

Readings are `Option` because UPS models differ in what they report. `Percent`, `Load`, `Volts`, and
`Watts` are newtypes that check their range when they're built. `Percent` accepts 0 to 100. `Load`
accepts any value of zero or greater, because an overloaded UPS reports more than 100%.

When the UPS doesn't report real power, brownout estimates it as load × nominal real power and
marks it `Estimated`. Consumers then read one value instead of each computing their own. Every
output includes the real power source: a `source` attribute on the metric, a `real_power_source`
field in the MQTT state, and an enum field in the gRPC snapshot.

Commands are an enum, so code can only send commands that brownout supports:

```rust
pub enum Command {
    BatteryTest(BatteryTest), // Quick | Deep
    ShutdownReturn { delay: Duration },
    Beeper(bool),
}
```

## Drivers

A driver reads a UPS and sends it commands:

```rust
pub trait Driver: Send {
    fn identity(&self) -> &DeviceIdentity;
    fn read(&mut self) -> Result<UpsState, DriverError>;
    fn command(&mut self, cmd: Command) -> Result<(), DriverError>;
    fn capabilities(&self) -> Capabilities; // whether the UPS can cut its outlets and reports its runtime
}
```

`capabilities` returns whether the UPS can cut its outlets and whether it reports its runtime.
The server checks the capabilities instead of a reading, because a UPS that reports its runtime
can still omit it from one reading. The driver thread publishes the capabilities once, before its
first snapshot.

The trait is synchronous because USB HID calls block. Each driver runs on its own thread. At
startup, brownout starts that thread with a function that opens a `HidDriver` or a `SimDriver`,
depending on the `driver` key. The thread calls the function again to reopen the UPS after a
failed read.

```mermaid
flowchart LR
  subgraph thread [driver thread]
    poll[read every 2 s] -->|error| reopen[reopen at every poll]
    reopen --> poll
  end
  udev[udevd] -- "hidraw events (poll now)" --> thread
  poll -- "watch channel (latest reading)" --> tokio[policy, gRPC, MQTT, metrics]
  tokio -- "mpsc channel (commands)" --> thread
```

The driver thread publishes each reading to a `watch` channel:

```rust
pub enum Reading {
    Live(Snapshot),
    Lost { since: SystemTime, last: Option<Snapshot> },
}
```

Consumers always see the latest reading, and a slow consumer can't block the driver or the
policy. When a UPS stops responding, the driver publishes `Lost`, so consumers can tell an old
snapshot from a current one.

When a read fails, the driver thread publishes `Lost` and closes the UPS. It then tries to reopen
the UPS at every poll, without backing off, because the `lost_on_battery_for` trigger counts the
time that the UPS is lost. The thread accepts a reopened UPS only if its vendor ID, product ID,
model, and serial number match the UPS that the thread read first. brownout logs each failed read
at `WARN` with the error and the number of consecutive failures.

With the `hid` driver, the thread also polls early when udev reports an event for a hidraw device.
A task listens for these events with `tokio-udev`, logs each one at `INFO` with the action and the
device, and asks the thread to poll at once. If the UPS was unplugged, the early poll fails and
brownout publishes `Lost`. If the UPS was plugged in again, the early poll reopens it.

The task requests a poll for every hidraw event, including events for other HID devices, because
one extra poll is harmless.

The task listens to udevd's events instead of the kernel's, because the kernel sends its event
before udevd gives the `brownout` group access to the device. If the task can't listen, it logs a
warning, and the thread detects an unplugged or reconnected UPS at the next regular poll.

### USB HID driver

`HidDriver` reads UPSes that implement the USB HID Power Device Class. Most consumer UPSes
implement this class.

- `hidapi` opens the kernel's hidraw device. The kernel's USB HID driver stays bound, so the
  kernel handles USB resets and re-enumeration. NUT detaches the kernel driver and drives the
  device through libusb instead.
- `hidreport` parses the report descriptor, and `hut` defines the Power Device (0x84) and Battery
  System (0x85) usage pages.
- The driver polls feature reports every 2 seconds.

The driver finds each value in the report descriptor by its usage. For `Voltage`, the driver also
checks the collection that contains the field, because a UPS uses that one usage for its input,
its output, and its battery. A UPS reports only some values, and the driver reads only the reports
that contain at least one value. Some UPSes describe a report and then return an error for it, so
a poll skips a report that it can't read and sets that report's values to `None`.

| State | Usage |
|---|---|
| Power source | `ACPresent`, or `Discharging` when the UPS has no `ACPresent` |
| Charge state | `Charging`, `Discharging` |
| UPS low-battery flag | `BelowRemainingCapacityLimit`, `RemainingTimeLimitExpired` |
| Alarms | `NeedReplacement`, `Overload` |
| Battery charge, runtime | `RemainingCapacity`, `RunTimeToEmpty` |
| Battery voltage | `Voltage` in `PowerSummary`, or else in `Battery` or `BatterySystem` |
| Input and output voltage | `Voltage` in `Input` and in `Output` |
| Load, real power | `PercentLoad`, `ActivePower`, `ConfigActivePower` |
| Transfer voltages | `LowVoltageTransfer`, `HighVoltageTransfer` |
| Self-test result, beeper | `Test`, `AudibleAlarmControl` |

A UPS that boosts a low input voltage reports `ACPresent` and `Discharging` together, so
`ACPresent` decides the power source. The driver rejects a device that has neither usage. A read
fails when the driver can't read the report that contains the deciding flag, because the policy
can't work without the power source.

The driver scales each quantity from its logical range to its physical range, and then applies
the unit exponent. It reads flags and codes, such as `Test`, as the report stores them, because a
descriptor often leaves the range of an earlier field in effect for them. A value outside its
type's range, such as a charge of 101%, becomes `None`.

HID expresses volts and watts in centimeters, grams, seconds, and amperes. Those units are 10⁷
times smaller than the SI volt and watt, so a unit exponent of 7 means whole volts or watts.

Some UPSes set the constant flag on the fields that the host can only read, such as the status
flags and the voltages. The driver reads every feature field that has a usage, whether or not the
flag is set. A constant field without a usage is padding. The driver sends a command only to a
field with the flag clear. When a UPS has a constant field and a writable field for the same
usage, the driver uses the writable field.

brownout can't control what a UPS sends, so the driver returns an error for a malformed report
descriptor and keeps running. The parser allocates memory for every bit and every usage that a
field declares. Before the driver parses a descriptor, it rejects a field that is larger than a
HID report can be, and a usage range with more usages than a report has bits. It also turns a
panic in the parser into an error. These checks stop a damaged descriptor. A descriptor that is
built to exhaust memory can still pass them.

For a command, the driver reads the report that contains the command's field, changes that field,
and sends the report back. The field is `Test` for a battery test, `AudibleAlarmControl` for the
beeper, and `DelayBeforeShutdown` for the outlet command. The driver rejects a command when the
UPS doesn't have its field.

The shutdown delay only sets when the UPS cuts the outlets. A UPS restores them on its own when
mains power returns after the cut. If mains power returns before the cut, some UPSes leave the
outlets off. So for a UPS with a writable `DelayBeforeStartup` field, the driver writes a startup
delay before the shutdown delay. The startup delay is one minute longer than the shutdown delay
after the UPS rounds it up to a whole step. A UPS with mains power then restores the outlets at
least a minute after it cuts them. A host's power supply drains within a minute without power, so
the host detects that power was lost and restored. If the UPS rejects the startup delay, the
driver logs a warning and still sends the shutdown delay. `kill-power` retries after a USB error
on either write.

The spec says that a UPS on battery waits for mains power before it restores the outlets, even if
the startup delay has ended. The `zero_startup_delay` [fix](#quirks) is for a UPS that doesn't
wait.

The UPS counts the outlet delay in steps, and the descriptor gives the length of one step. The
driver converts the delay to steps and rounds up. If it rounded to the nearest step, a UPS with a
one-minute step would read a 20-second delay as zero and cut the power at once.

### Quirks

Some UPSes report values or carry out commands in ways that don't follow the spec. A quirk lists
the fixes for the UPSes that it matches:

```toml
[[quirk]]
vendor_id = 0x0764
product_id = 0x0501    # optional
model = "CP1000PFCLCD" # optional, compared exactly with the model that the UPS reports
fixes = [{ fix = "scale", value = "battery_voltage", factor = 1.5 }]
```

A quirk matches a UPS by vendor ID and, optionally, by product ID and model. A vendor can use one
product ID for many models, so a quirk can also match on the model. CyberPower, for example, uses
0764:0501 for many of its UPSes.

brownout combines the fixes of every quirk that matches. For example, it can apply one fix from a
quirk for the whole vendor and another from a quirk for the model. When two quirks fix the same
value, the more specific quirk's fix applies. A quirk with a model is more specific than a quirk
with only a product ID, and a quirk with only a vendor ID is the least specific. A quirk has at most
one fix for each value. Quirks apply to the HID driver, and the simulator ignores them.

brownout has a built-in table of quirks. Each built-in quirk has a test that uses recorded reports
from a UPS that it matches. brownout adds the `[[quirk]]` entries in a server config file to the
table, so you can add a fix for a new UPS without waiting for a release. When a `[[quirk]]` entry
and a built-in quirk are equally specific, the `[[quirk]]` entry replaces the built-in quirk.

A built-in quirk can also match a UPS that it wasn't written for, because some vendors reuse
generic IDs and model strings. If a built-in quirk gives wrong results for your UPS, add a
`[[quirk]]` entry to replace it. Copy the built-in quirk's `vendor_id`, `product_id`, and `model`,
and omit any that it doesn't set. Then list the fixes that your UPS needs. To turn the built-in
quirk off, leave the list empty:

```toml
[[quirk]]
vendor_id = 0x06da
product_id = 0xffff
model = "Smart-Battery"
fixes = []
```

The `Fix` enum lists the fixes:

| `fix` | Keys | Effect |
| --- | --- | --- |
| `scale` | `value`, `factor` | Multiplies a voltage by `factor`, which must be above zero |
| `zero_runtime_is_unknown` | | Treats a runtime of zero as missing |
| `no_outlet_control` | | Drops the shutdown and startup delays, so the outlet command fails as unsupported |
| `zero_startup_delay` | | Sends a startup delay of zero with the outlet command |

Add a `Fix` variant when a real UPS needs a fix that the enum doesn't have. For `scale`, `value`
is `battery_voltage`, `input_voltage`, `output_voltage`, `low_transfer_voltage`, or
`high_transfer_voltage`.

`zero_runtime_is_unknown` is for a UPS that reports a runtime of zero for a few seconds while it
switches between mains and battery. Without the fix, a `runtime_below` trigger counts those
readings as low runtime and can start a shutdown. With the fix, brownout treats a zero as a
missing runtime, and a missing runtime leaves the trigger's count unchanged. The fix also hides a
real runtime of zero, so on that UPS, set `on_battery_for` as well as `runtime_below`.

`no_outlet_control` is for a UPS that accepts writes to the delays and then ignores them. That
UPS keeps powering the hosts after they shut down, until mains returns or the battery runs out.
Without the fix, `kill-power` reports that the UPS will cut its outlets, but the outlets stay on.
With the fix, the server logs a warning the first time it reads the UPS, and `kill-power` skips
the command. Either way, a host whose firmware powers it on after a power loss stays off if mains
returns before the battery runs out, because its power supply never lost power.

`zero_startup_delay` is for a UPS that restores its outlets when the startup delay ends, even while
it's on battery. Without the fix, the hosts boot during the power cut, and they can lose power when
the battery runs out. brownout applies the fix to every CyberPower UPS. With a startup delay of
zero, a CP1500PFCRM2U keeps its outlets off until mains returns. If mains returns before the cut,
the UPS still cuts the outlets and restores them about 12 seconds later.

Use `zero_startup_delay` only on a UPS that you've tested, both on battery and with mains power
present at the cut. The spec says that a startup delay of zero starts the output immediately, and
that command does nothing while the outlets are still on. A UPS that follows the spec can then leave
the outlets off if mains returns before the cut.

### Simulator

`SimDriver` replays a scenario file, which is a timeline of state changes:

```toml
[[step]]
at = "0s"
power_source = "battery"
runtime = "10m"

[[step]]
at = "30s"
runtime = "280s"

[[step]]
at = "60s"
lost = true # the UPS stops responding
```

A step changes only the readings that it sets. Tests use `SimDriver`, and you can run it by hand
to rehearse an outage:

```sh
brownout run --config brownout.toml --dry-run --scenario tests/scenarios/long-outage.toml
```

`--scenario` replaces the configured driver with the simulator. It requires `--dry-run`, so
that a simulated outage can't power the host off.

### Probe

`brownout probe` reads the UPS once, without the server, and prints the decoded state. `brownout
probe --dump <dir>` first writes the report descriptor to `<dir>/descriptor.bin` and each feature
report to `<dir>/feature-<id>.bin`, where `<id>` is the report ID as two hex digits. Those files are
the fixtures for the HID driver's tests, and [Dumping a new UPS](dumping-a-ups.md) explains how to
make them. `brownout probe --config <file>` applies the `[[quirk]]` entries of a server config
file, so you can check an entry before you restart the server.

The UPS is the HID device that has a collection with a usage from the Power Device page.
brownout reads one UPS, so it reports an error when the host has several. Stop any program that
claims the UPS's USB interface, such as NUT's `usbhid-ups`, before you run `brownout`. Claiming
the interface removes the hidraw device that brownout reads.

## Shutdown policy

The server's policy decides when to shut down:

```toml
[shutdown]
on_battery_for      = "120s" # trigger: on battery this long
runtime_below       = "300s" # trigger: reported runtime below this
lost_on_battery_for = "30s"  # trigger: UPS lost this long, and its last reading was on battery
client_grace        = "90s"  # longest wait for each group's clients to disconnect
outlet_off_after    = "60s"  # delay between the outlet command and the UPS cutting its outlets
```

At least one of `on_battery_for` and `runtime_below` is required. `lost_on_battery_for` defaults
to 30 seconds. `client_grace` and `outlet_off_after` are required. Only `client_grace` may be zero.
brownout protects the triggers against bad UPS data in three ways:

- `runtime_below` fires when a reading is below the threshold and the runtime first went below it at
  least 3 seconds earlier. One low reading isn't enough, because a UPS can report a single wrong
  value and a shutdown can't be cancelled. The timer restarts if the UPS reports a normal runtime or
  stops responding. Because the policy measures time, a burst of readings can't fire the trigger
  early.
- brownout exits at its first reading if the UPS can't report a value that a configured trigger
  needs, such as runtime for `runtime_below`. brownout checks whether the UPS returned the report
  that contains the value, not the value itself. A UPS whose quirk treats a zero runtime as
  missing still passes the check.
- The policy ignores the UPS's own low-battery flag, because some UPSes set it wrongly. brownout
  still reports the flag in its telemetry.

### Shutdown order

By default, all clients shut down at the same time, and the server powers itself off after them. To
make some hosts wait for others, put the clients into named groups and list the groups in `order`:

```toml
[shutdown]
order = ["apps", "databases"]

[shutdown.groups.apps]
clients = ["app-1.example.internal", "app-2.example.internal"]

[shutdown.groups.databases]
clients = ["db.example.internal"]
```

Identify each client by a DNS name from its certificate, as in `[grpc.clients]`. The server tells
the `apps` clients to shut down and waits until they all disconnect or `client_grace` runs out. It
then shuts down the `databases` clients, with a new `client_grace`, and powers itself off last.

- **`client_grace` applies to each group separately.** With two groups and a `client_grace` of 90
  seconds, the server can wait 3 minutes before it powers itself off. Set `runtime_below` high
  enough to cover every group's wait and the server's own shutdown.
- **A client that doesn't disconnect delays only its own group.** The server logs a warning when
  `client_grace` runs out, and doesn't wait for that client again.
- **The server skips a group that has no connected clients.**
- **A client in no group never shuts down early.** When a trigger starts the full
  shutdown, the client shuts down with the first group that hasn't shut down early.
- **A client whose certificate has names in several groups shuts down with the last of them.**
  Shutting a host down too late is safer than shutting it down while other hosts still depend on it.
  brownout treats a group without `on_battery_for` as shutting down after every group that has it.

#### Early shutdown

To save battery for the more important hosts, set `on_battery_for` on a group of less important
ones. The group shuts down after the UPS has been on battery that long, while the other hosts keep
running:

```toml
[shutdown.groups.lab]
clients = ["lab-1.example.internal"]
on_battery_for = "60s"
```

- **The server ignores `order` when it shuts groups down early.** You can set
  `on_battery_for` on any group, whatever its position in `order`. Don't set it on a group that the
  remaining hosts depend on.
- **Hosts that shut down early stay off.** A host boots by itself only when its power is cut and
  comes back. If mains returns before the full shutdown starts, the UPS doesn't cut its outlets, so
  you must turn those hosts on yourself.
- **If mains returns before a group's `on_battery_for` has passed, the timer starts from zero in the
  next outage.**
- **A trigger can fire before a group's `on_battery_for` has passed.** The group then shuts down
  during the full shutdown, in its `order` position.
- **The full shutdown skips a group that has already shut down early.** If the group is still
  shutting down when the server reaches it in `order`, the server waits for the rest of the group's
  `client_grace`. Only then does the server log a warning about a client that hasn't disconnected.

#### Validation

At startup, brownout rejects a config with any of these problems:

- `order` doesn't list each group exactly once.
- A client is in two groups.
- A client in a group lacks the `read` or `shutdown` permission in `[grpc.clients]`.

### State machine

```mermaid
stateDiagram-v2
  Online --> OnBattery: on battery
  OnBattery --> Online: mains returns
  OnBattery --> OnBattery: a group shuts down early
  OnBattery --> ShuttingDown: a trigger fires
  ShuttingDown --> ShuttingDown: the group finished, and a later group has clients
  ShuttingDown --> PoweringOff: the last group finished
```

A group finishes when all its clients have disconnected, or when `client_grace` runs out.

The policy is a pure state machine in the "sans-IO" style. It takes events and returns actions,
and the caller performs the I/O:

```rust
impl Machine {
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action>;
}
```

- Events: `Reading`, `Tick`, `ClientJoined`, and `ClientLeft`. A client joins when it connects and
  asks for shutdown orders. `ClientJoined` includes the client's group.
- Actions: `StateChanged`, `WriteKillPowerFlag`, `OrderShutdown`, `ClientTimedOut`, and
  `PowerOffSelf`.

The caller passes the current time, so tests drive the machine with plain `Instant` values.

Once the machine enters `ShuttingDown`, the shutdown runs to completion even if mains returns.
The UPS then cuts its outlets after the delay and restores them when mains returns, so every host
boots again. Cancelling partway would leave some hosts off and others running.

The machine stores the time that the UPS went on battery only in memory. If brownout restarts
while the UPS is on battery, the `on_battery_for` timer starts again from zero. `runtime_below`
still applies.

### Shutdown sequence

```mermaid
sequenceDiagram
  participant S as server
  participant C as client
  participant U as UPS
  loop each group in order
    S->>S: write /run/brownout/killpower
    S->>C: ShutdownOrder (gRPC stream)
    C->>C: logind PowerOff
    Note over C: systemd stops the host's other units
    C--xS: brownout stops last, and its stream closes
  end
  S->>S: logind PowerOff
  Note over S: systemd stops services, unmounts filesystems
  S->>U: shutdown hook: brownout kill-power
  Note over U: cuts outlets after outlet_off_after, restores them when mains returns
```

- **A client disconnects after its host's other units have stopped.** When systemd asks brownout to
  stop, the client reads systemd's job list over D-Bus twice a second. When no other unit is
  stopping, the client exits and its stream closes. The host's services therefore no longer need the
  server or the hosts in later groups. The network and D-Bus stay up while the client waits, because
  systemd stops them only after brownout. If the client can't read the job list, it exits
  immediately.
- **`client_grace` limits the wait.** A client whose services take longer than `client_grace` to
  stop is still shutting down when the server moves on. The outlet delay gives that client more
  time before the UPS cuts power. systemd kills brownout if it's still waiting after 10 minutes.
- **Powering off uses logind over D-Bus.** brownout calls
  `org.freedesktop.login1.Manager.PowerOffWithFlags` through `zbus` and `zbus_systemd`, with the
  flag that skips block inhibitors. logind emits `PrepareForShutdown` and still waits for delay
  inhibitors, such as the one that kubelet takes for graceful node shutdown. logind added the flag
  in systemd 257. An older logind rejects the call with `InvalidArgs` or `UnknownMethod`, and
  brownout then falls back to `PowerOff`. After any other error, brownout retries the call
  with the flag. A polkit rule lets the `brownout` user power off even while other users are
  logged in or a program holds a block inhibitor.
- **The flag file records that a shutdown has started.** When the shutdown reaches a group, the
  server writes these values to `/run/brownout/killpower`:

  - the device identity
  - the outlet delay
  - whether the UPS can cut its outlets
  - the group's name
  - the names of the groups that shut down early
  - the config file's `[[quirk]]` entries

  If brownout restarts and finds the file, it resumes `ShuttingDown`. `client_grace` restarts for
  the current group and, at the same time, for every group that shut down early.
  The group name in the file determines where the shutdown resumes:

  - If the config has the group, the shutdown resumes from that group.
  - If the file has no group name, the shutdown resumes after the last group, because brownout had
    already ordered every group to shut down. brownout orders each client again as soon as the
    client reconnects.
  - If brownout can't read the file, or the config no longer has the group, the shutdown starts again
    from the first group.

  Booting clears `/run`, so the file is gone when the hosts come back up.
- **Late clients still receive the order.** When a client connects, the server sends
  `ShutdownOrder` immediately if the full shutdown has reached the client's group or the group has
  shut down early. Otherwise, the server sends the order when the full shutdown reaches the group.
  If the full shutdown has already passed the group, the server waits for the client along with the
  current group. If the group shut down early and its turn hasn't come, its `client_grace` restarts.
- **brownout sends the outlet command last.** The packaged systemd shutdown hook runs after every
  service has stopped and most filesystems are unmounted. systemd keeps `/run` and the root
  filesystem available to hooks. If the flag file exists, the hook runs
  `brownout kill-power --flag /run/brownout/killpower`. That command needs only the flag file and
  the USB device, so it works without D-Bus or the TOML file. `kill-power` skips the command when
  the flag says that the UPS can't cut its outlets. Otherwise, it applies the built-in quirks and
  the flag's `[[quirk]]` entries, so it applies the same fixes as the server.
- **brownout retries failed steps.** It repeats the `PowerOff` call every few seconds until logind
  accepts it. `kill-power` sends the outlet command again 2 seconds after an attempt fails. It
  gives up after a minute, because systemd ends a shutdown hook after 90 seconds. It retries only
  when the UPS is disconnected, or when a USB read or write fails. It fails immediately on an
  error that another attempt can't fix, such as a UPS that doesn't support the shutdown delay.
- **`kill-power` sends the outlet command only to the UPS that the flag file identifies.** If the
  host's UPS differs from it, for example in its serial number, `kill-power` fails before it sends
  the command.
- **A client that loses the server shuts down on its own.** The client tries to reconnect for
  `server_lost_grace`, 60 seconds by default. If it can't reconnect in that time, and the last
  state it received was on battery or `ShuttingDown`, it powers off. Without this behavior, a dead
  server or network switch would leave the client running until the battery is empty. The grace
  period keeps a restart of the server process from shutting the client down. The grace period
  ends when the server reports its state again, not when it accepts the connection, so a server
  that restarts in a loop doesn't extend it.

### Dry-run

With `--dry-run`, brownout logs every action, such as the power-off, instead of performing it. It
exits after the power-off action. Run it with the real driver to test
the policy against a real power cut without shutting anything down.

A dry run skips both listeners. It skips the local socket because a real server on the host may
be using it, and the network listener because a shutdown order from a dry run would power the
clients off.

A dry run in client mode connects to the server and logs the power-off instead of performing it.

## gRPC API

The server and its clients communicate over gRPC, which the server provides with `tonic`. The
schema is in `proto/brownout/v1/brownout.proto`:

```proto
package brownout.v1;

service Ups {
  // Streams the current reading first, then every change, policy event, and shutdown order.
  rpc Watch(WatchRequest) returns (stream WatchEvent);
  // Sends a command to the UPS and returns when the UPS has accepted it.
  rpc RunCommand(RunCommandRequest) returns (RunCommandResponse);
}

message WatchRequest {
  // When this field is true, the server sends shutdown orders on the stream, and waits for the
  // stream to close before it powers off its own host. A client needs the `shutdown` permission
  // to set this field.
  bool receive_shutdown_orders = 1;
}

message WatchEvent {
  oneof event {
    Snapshot snapshot = 1;
    UpsLost lost = 2;
    PolicyEvent policy = 3;
    ShutdownOrder shutdown = 4;
  }
}
```

- The messages have the same fields as the UPS model. Optional readings use proto3 `optional`,
  and times use `google.protobuf.Duration` and `Timestamp`.
- The client sets `receive_shutdown_orders`, and the CLI leaves it unset. So a CLI session never
  delays a shutdown, even when its certificate has the `shutdown` permission.
- `RunCommand` runs battery tests and turns the beeper on or off. Only the shutdown hook sends the
  outlet command.
- The version is part of the package name, so a breaking change goes in a new `brownout.v2`
  package.
- Both sides send HTTP/2 keepalive pings every 10 seconds and drop a connection after 20 seconds
  without a reply. So the server stops waiting for a dead client, and a client detects a dead
  server.

### mTLS and permissions

The server requires a client certificate signed by the CA in its config. It reads the DNS
names from the certificate's subject alternative name extension and looks them up in a permission
map:

```toml
[grpc]
listen = "[::]:7000"
cert = "/etc/brownout/tls/server.crt"
key  = "/etc/brownout/tls/server.key"
ca   = "/etc/brownout/tls/ca.crt"

[grpc.clients]
"client.example.internal" = ["read", "shutdown"]
"admin.example.internal"  = ["read", "command"]
```

| Permission | Allows |
|---|---|
| `read` | `Watch` |
| `command` | `RunCommand` |
| `shutdown` | Setting `receive_shutdown_orders` on `Watch`. That call also needs `read` |

The server returns `PERMISSION_DENIED` for a call that the caller's permissions don't allow. A
certificate whose names aren't in the map has no permissions, so the server denies all its calls.

The `[grpc]` table is optional. Without it, the server listens only on the local socket.

brownout reads the three TLS files at startup. It exits if a file is unreadable or invalid, or if
it can't listen on the `listen` address.

#### Replacing a certificate

After you replace a TLS file, send the server SIGHUP, for example with
`systemctl reload brownout`. The server reads the three files again and uses them for connections
that start afterwards. Open connections continue with the certificate they started with, so a
reload doesn't disconnect clients or restart the shutdown policy's timers.

If a file is unreadable or invalid at a reload, the server logs an error, and new connections use
the TLS settings from the last successful read.

#### Key exchange

brownout's TLS library is rustls with the `aws-lc-rs` cryptography backend. Both the gRPC and the
MQTT clients offer the `X25519MLKEM768` key exchange group first. That group combines X25519
with ML-KEM-768, a post-quantum key encapsulation mechanism, so a recorded session stays private
even if a quantum computer later breaks X25519.

The server selects the group that the client sent a key share for. A client that prefers another
group, or doesn't support `X25519MLKEM768`, negotiates X25519 or a NIST curve.

ML-DSA is the post-quantum signature scheme from FIPS 204. In TLS 1.3, the server and the clients
accept ML-DSA certificates as well as classical ones, such as ECDSA. rustls reads an ML-DSA private
key from a PKCS#8 file that holds the 32-byte seed, the expanded key, or both. Public CAs, such as
Let's Encrypt, issue only classical certificates, so ML-DSA needs a CA that you run yourself.
brownout still connects to an MQTT broker or OTLP collector that has a certificate from a public CA.
With ML-DSA-65, each side of the mTLS handshake sends about 8.5 KB of keys and signatures: the
1,952-byte public key in its certificate, the CA's 3,309-byte signature on that certificate, and its
own 3,309-byte handshake signature.

A key in `[grpc.clients]` is a whole DNS name, and a wildcard is invalid. A certificate with
several DNS names has the permissions of all of them. The server ignores case when it compares
DNS names.

### Local socket

The server also serves the API on a local Unix socket, `/run/brownout/brownout.sock`, so that the
CLI works on the server's host without a certificate. The socket's group is `brownout` and its
mode is `0660`, so only root and members of the `brownout` group can connect. A caller on the
socket has the `read` and `command` permissions. It doesn't have `shutdown`, so the server rejects
a `Watch` call on the socket that sets `receive_shutdown_orders`.

If another server is listening on the socket, brownout exits, because two servers must not run
on one host. If brownout can't create the socket for any other reason, it logs the error and runs
without the socket.

### Client mode and CLI

A client's `[client]` table sets the server URL and the client's certificate, key, and CA:

```toml
[client]
server = "https://ups.example.internal:7000"
cert = "/etc/brownout/tls/client.crt"
key  = "/etc/brownout/tls/client.key"
ca   = "/etc/brownout/tls/ca.crt"
server_lost_grace = "60s" # optional
```

The URL has the form `https://host:port`, and the server's certificate must have the URL's host
as a DNS name. `[client]` is the only table in a client's config file. The client exits if a TLS
file is unreadable or invalid at startup.

After you replace a client's TLS file, send the client SIGHUP, for example with
`systemctl reload brownout`. The client opens a second connection with the new files. If the
server accepts it, the client switches to it and closes the first one. If the server rejects it,
or a file is unreadable or invalid, the client logs an error and keeps using the first
connection. So you find out about a bad certificate when you install it.

If you don't send SIGHUP, the client uses the new files the next time it connects, because it
reads the TLS files before each connection attempt.

The client calls `Watch` with `receive_shutdown_orders` set and powers off when it receives a
`ShutdownOrder`. When the stream drops, the client reconnects. It waits one second before the
first attempt and doubles the wait after each failure, up to ten seconds.

If the server rejects the call because the client's certificate lacks the `shutdown` permission,
the client exits with an error message that includes the permission's name. systemd then shows the
service as failed, so the operator can see that the client isn't receiving shutdown orders.

The CLI uses the same client code:

```sh
brownout status [--follow]
brownout test-battery quick|deep
brownout beeper on|off
```

`status` prints the policy's state and the values that the UPS reports:

```text
Policy:          online
Model:           0764:0501 CP1500PFCLCD (serial ABC123)
Power source:    mains
Battery:         100%, charging
Runtime:         42m
Load:            35% (315 W, estimated)
Nominal power:   900 W
Input voltage:   120.0 V
Output voltage:  120.0 V
Self-test:       passed
Beeper:          on
Alarms:          none
```

With `--follow`, `status` keeps running and prints a line with a timestamp each time the policy's
state or the UPS's state changes. Each line omits the voltages, because they change with almost
every poll.

On the server's host, the CLI connects to the local socket. On any other host, it connects over
mTLS with the settings in the `[client]` table. The `--server`, `--cert`, `--key`, and `--ca`
flags override those settings, so the CLI also works on a host without a brownout config. With
`--server`, the CLI connects to that URL over mTLS, even on the server's host.

The local socket ignores certificates, so a command sent over it runs with the socket's
permissions. On the server's host, the CLI rejects `--cert`, `--key`, and `--ca` unless `--server`
is also passed.

## MQTT and Home Assistant

brownout uses `rumqttc-v4-next` to publish UPS state to any MQTT 3.1.1 broker. It uses only
features every broker has: retained messages, a last-will message, and password or
client-certificate auth.

```toml
[mqtt]
url = "mqtts://broker.example:8883"
ca = "/etc/brownout/mqtt-ca.crt"     # optional; default is the system's root certificates
username = "brownout"                # optional
password_file = "/etc/brownout/mqtt-password"
cert = "/etc/brownout/mqtt.crt"      # optional client certificate; needs `key`
key = "/etc/brownout/mqtt.key"
topic_prefix = "brownout"            # default
discovery = true                     # default; `false` turns off Home Assistant discovery
discovery_prefix = "homeassistant"   # default
```

brownout connects over TLS to an `mqtts://` URL and in plaintext to an `mqtt://` URL. `ca`, `cert`,
and `key` are invalid with an `mqtt://` URL. The port is optional: the default is 8883 for
`mqtts://` and 1883 for `mqtt://`.

| Topic | Contents |
|---|---|
| `<prefix>/<ups>/state` | One retained JSON object with every reading |
| `<prefix>/<ups>/availability` | `online` while brownout is reading the UPS, otherwise `offline` |
| `<prefix>/<ups>/command` | `battery_test_quick`, `battery_test_deep`, `beeper_on`, `beeper_off` |

brownout publishes `offline` when the UPS is lost, and the broker publishes it from the last-will
message when brownout disconnects. The broker's access control decides who may publish commands.

brownout publishes a change to a measurement at most once every 10 seconds, because runtime and
load change on almost every poll. The measurements are the charge, the runtime, the load, the real
power, and the input, output, and battery voltages. brownout publishes any other change at once.

brownout reads the password and the TLS files at startup, and exits if one is unreadable or
invalid. A dry
run skips MQTT, because a simulated outage would appear in Home Assistant as a real one.

### Home Assistant discovery

With `discovery = false`, brownout still publishes state and availability and accepts commands.
It skips the discovery message, so Home Assistant doesn't create a device. `discovery_prefix` is
invalid with `discovery = false`.

A discovery message that brownout published before you turned discovery off stays on the broker,
because the message is retained.
To remove the device from Home Assistant, publish an empty retained message to the discovery
topic.

brownout publishes one retained discovery message on
`<discovery_prefix>/device/brownout_<ups>/config`. The message uses Home Assistant's device
discovery, which describes a device and all its entities in one message. brownout publishes the
message when it connects and whenever Home Assistant announces `online` on
`<discovery_prefix>/status`.

Home Assistant builds entity IDs from the UPS's `name` in the TOML file and each entity's name.
For a UPS named "Rack UPS", Home Assistant creates `sensor.rack_ups_battery_charge`.

The message describes:

- Sensors for battery charge, battery voltage, runtime, load, real power, nominal real power,
  input voltage, output voltage, the low and high transfer voltages, and the last self-test
  result.
- An enum sensor for status: `online`, `on_battery`, or `bypass`.
- An enum sensor for the policy state: `online`, `on_battery`, `shutting_down`, or
  `powering_off`.
- A binary sensor that's on while the UPS runs on battery.
- Buttons for the quick and deep battery tests, and a switch for the beeper.

The message leaves out the entity for a value that the UPS doesn't report, because that entity
would stay "Unknown". So brownout publishes the message after it first reads the UPS,
and again when the UPS starts to report another value.

The unique ID combines the UPS's config key with the entity key, so Home Assistant keeps
the same entities when the UPS's `name` changes. brownout uses the config key instead of the
serial number because some UPSes don't report one.

### MQTT never delays a shutdown

The broker may run on a host that brownout is shutting down. The MQTT task runs separately from
the policy and reads only the latest reading from the `watch` channel, so a missing broker can't
block the policy. While the broker is down, the task stops publishing and
tries to reconnect. It waits one second before the first attempt and doubles the wait after each
failure, up to a minute. When it reconnects, it publishes the latest reading.

## Telemetry

- **Metrics** go out over OTLP/gRPC in server mode. brownout reads the standard
  `OTEL_EXPORTER_OTLP_*` environment variables, so the TOML file has no telemetry section. It
  exports only when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` is set,
  because a host without a collector would otherwise log a failed export every minute. For an
  `https://` endpoint, brownout trusts the certificate authorities in the host's certificate
  store. If a variable is invalid, brownout logs a warning and runs without metrics. A dry run skips the
  export, because a collector would record a simulated outage as a real one. Just before brownout
  powers its host off, it sends the latest metrics without waiting for the collector.
  Every UPS gauge has a `ups` attribute set to the UPS's config key.

  | Metric | Unit | Reports |
  | --- | --- | --- |
  | `brownout.ups.battery.charge` | % | battery charge |
  | `brownout.ups.battery.voltage` | V | battery voltage |
  | `brownout.ups.runtime` | s | estimated runtime on battery |
  | `brownout.ups.load` | % | output load |
  | `brownout.ups.real_power` | W | real power, with a `source` attribute of `measured` or `estimated` |
  | `brownout.ups.input.voltage`, `brownout.ups.output.voltage` | V | line voltages |
  | `brownout.ups.on_battery` | 1 | 1 on battery, otherwise 0 |
  | `brownout.ups.reachable` | 1 | 1 while brownout can read the UPS, otherwise 0 |
  | `brownout.driver.errors` | | failed reads of the UPS |
  | `brownout.driver.reconnects` | | times the UPS responded again after one or more failed reads |
  | `brownout.mqtt.queue_failures` | | MQTT messages that brownout couldn't queue |
  | `brownout.grpc.clients` | | open `Watch` calls |

  A gauge exports a value only when the UPS provides it. While the UPS is lost, only
  `brownout.ups.reachable` reports, because the last values are stale.
- **Logs** go to journald through `tracing-journald`, with fields such as the UPS identity and the
  error. brownout uses journald only when systemd connected its stderr to journald; otherwise it
  prints plain text to stderr. To check, it compares `JOURNAL_STREAM` with stderr's device and
  inode numbers. The OpenTelemetry SDK logs some events, such as a failed export, with fields and
  without a message. If brownout sent them to journald, `journalctl` would print each one as an
  empty line, so under journald brownout prints the SDK's events to stderr as text, with their
  fields. During a shutdown, an OTLP collector powered by the same UPS may already
  be down, so journald has the only full record.

## Packaging

Each release includes a .deb (cargo-deb) and an RPM (cargo-generate-rpm) for amd64 and arm64.
When you push a tag that starts with `v`, the release workflow builds the packages on native
GitHub Actions runners and attaches them to a GitHub release. The workflow fails if the tag
doesn't match the version in `Cargo.toml`. The release stays a draft until the packages for both
architectures are attached. The runners use the oldest Ubuntu image, so that the binary runs on
hosts with an older glibc.

The workflow attests each package. An attestation is a signed record that this repository's
release workflow built the package from a given commit. To check a package that you downloaded, run
`gh attestation verify <file> --repo bojanrajkovic/brownout`.

CI audits the workflows with [zizmor](https://docs.zizmor.sh). The audit fails if an action
isn't pinned to a commit, or if a job has more permissions than it needs.

The packages install the same files from `packaging/`:

| Path | Purpose |
|---|---|
| `/usr/bin/brownout` | The binary |
| `/usr/lib/systemd/system/brownout.service` | Runs `brownout run` with systemd sandboxing |
| `/usr/lib/sysusers.d/brownout.conf` | Creates the `brownout` user |
| `/usr/lib/udev/rules.d/70-brownout.rules` | Gives the `brownout` group access to the hidraw device of a CyberPower or Goldenmate UPS |
| `/usr/share/polkit-1/rules.d/50-brownout.rules` | Lets the `brownout` user power the host off |
| `/usr/lib/systemd/system-shutdown/brownout` | Runs `brownout kill-power` at the end of a power-off, if the flag file exists |
| `/usr/lib/tmpfiles.d/brownout.conf` | Creates `/etc/brownout` and `/run/brownout`. `/run/brownout` must remain after the service stops so that the shutdown hook can read the flag |

A shared post-install script creates the user and the two directories, reloads systemd and the
udev rules, and restarts the service if it's running. It doesn't enable the service, because
brownout needs a config file first. Removing the package stops and disables the service.

`/etc/brownout` belongs to root and the `brownout` group, with mode `0750`. The service reads the
config file, the TLS keys, and the MQTT password file as a member of that group, so set the
group of those files to `brownout` and their mode to `0640`.

The packages need polkit 121 or later, which reads the JavaScript rule that lets `brownout` power
the host off. On Fedora,
brownout runs as `unconfined_service_t`, so it doesn't need its own SELinux policy.

The unit's sandbox restricts brownout to hidraw devices, write access to `/run/brownout`, and
Unix, IP, and netlink sockets. The unit starts before the network is online, because the server
must read the UPS as soon as it starts. `TimeoutStopSec` is 10 minutes, because a client waits for
its host's other units to stop. Set the `OTEL_EXPORTER_OTLP_*` variables in a drop-in file
for the unit.

## Source layout and tests

| Path | Contents |
|---|---|
| `src/model.rs` | The UPS model and commands |
| `src/config.rs` | TOML parsing and validation |
| `src/driver/` | The `Driver` trait, `HidDriver`, `SimDriver`, and quirks |
| `src/policy.rs` | The shutdown state machine |
| `src/server.rs` | Server mode: passes readings to the policy and carries out its actions |
| `src/client.rs` | Client mode: watches the server and powers the host off |
| `src/shutdown.rs` | Writes the kill-power flag and powers the host off, or logs each action in dry-run mode |
| `src/grpc/` | Server, client, permission checks, and model conversions |
| `src/mqtt/` | Discovery messages and the publisher |
| `src/telemetry.rs` | journald logging and OTLP metrics |
| `src/cli/` | CLI arguments and commands |
| `proto/brownout/v1/` | The gRPC schema |
| `packaging/` | Files the .deb and RPM install |

Unit tests are in the same files as the code they test. They cover the state machine's
transitions, HID report decoding, permission checks, model conversions, and the MQTT publish rate.

Integration tests in `tests/` use shared helpers:

- `SimDriver` and scenario files in `tests/scenarios/` drive server mode end to end. A test host
  records each action that the server requests instead of performing it.
- `tests/common/tls.rs` generates a throwaway CA and certificates with `rcgen`, so the repository
  doesn't need to store keys.
- `tests/reload.rs` replaces a running server's TLS files, sends SIGHUP, and connects with a
  client that trusts only the new CA.
- `tests/client.rs` replaces a connected client's certificate and sends SIGHUP. The client still
  receives a shutdown order whether the server accepts or rejects the new certificate.
- `tests/post_quantum.rs` checks that the server accepts a gRPC client that supports only
  `X25519MLKEM768`, and that the gRPC client offers that group first to a server that prefers
  X25519. It also checks that a client and a server connect when the CA and both certificates use
  ML-DSA-65 keys.
- Recorded reports in `tests/fixtures/<model>/` test the HID driver without hardware.
- `insta` snapshots check the discovery message and the state JSON.
- `proptest` property tests generate inputs for the code whose rules are simple to state and easy
  to get wrong:
  - Two run the shutdown state machine and a small model of the shutdown rules over the same event
    sequences. One checks that the machine starts a shutdown when a trigger is due in the
    model. The other checks that the machine shuts the groups down one at a time, in order.
  - Others pass the HID driver random bytes, damaged copies of a recorded descriptor, and random
    reports, and check that the driver returns.
  - One writes a shutdown delay to a generated field and reads it back.
  - One converts a UPS state to its gRPC message and back.
- The tests in `tests/mqtt.rs` publish a simulated UPS's state to a real broker. They run only when
  `cargo test` gets `--ignored` and `MQTT_TEST_BROKER` contains the broker's URL. CI starts
  Mosquitto for them.
