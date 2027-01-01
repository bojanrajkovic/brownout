# Dumping a new UPS

brownout reads a UPS through its USB HID report descriptor and feature reports. A dump is a copy
of both, written by `brownout probe --dump`. The HID driver's tests decode the dump instead of a
real UPS, so they fail if a later change breaks your model.

Dump your UPS when brownout doesn't support your model yet, or when it shows a wrong value for
your UPS.

```mermaid
flowchart TD
  expected[Record the expected values] --> stop[Stop the program that reads the UPS]
  stop --> dump[Run brownout probe --dump]
  dump --> restart[Restart the program you stopped]
  restart --> compare{Do the values match?}
  compare -->|yes| fixture[Add the dump as a fixture with a test]
  compare -->|off by a constant factor| quirk[Add a quirk, then the fixture]
  compare -->|missing or wrong another way| issue[Open an issue with the dump]
```

## Before you start

You need:

- A Linux host with the UPS on USB.
- The `brownout` binary. See [Building](../README.md#building). The commands below assume that
  `brownout` is on root's `PATH`. After a source build, use `./target/release/brownout` instead.
- Root on that host, or a user in a group that can open the UPS's hidraw device, which is the
  `/dev/hidraw*` file that Linux creates for a HID device. brownout's package installs a udev rule
  that gives the `brownout` group access to UPSes from the vendors in the
  [hardware list](hardware.md). For any other vendor, run as root.

Dumping only reads from the UPS. It doesn't start a battery test, change the beeper, or cut power.

## 1. Record the expected values

You can check a dump only against values that you trust. Before you stop the program that reads
the UPS, write down the values it reports. With Network UPS Tools (NUT), save the whole output:

```sh
upsc <ups-name> > upsc-before.txt
```

Without NUT, copy the values from the UPS's front panel or the vendor's software: charge, runtime,
load, and the input, output, and battery voltages.

## 2. Stop the program that reads the UPS

NUT's `usbhid-ups` driver detaches the kernel's HID driver from the UPS, and the kernel then
removes the hidraw device that brownout reads. If NUT reads the UPS, stop its driver before you
dump:

```sh
sudo systemctl stop nut-driver@<ups-name>.service
```

Until you restart the driver in step 4, nothing shuts the host down in a power cut.

Check that the UPS has a hidraw device. The following command prints one line for each HID
device, with its vendor and product ID:

```sh
grep -H HID_ID /sys/class/hidraw/*/device/uevent
```

If no line has your UPS's vendor ID, the kernel's HID driver didn't reattach to the UPS. Find the
UPS's USB interface and bind the driver to it:

```sh
# Prints the interface of each HID device with its IDs, such as `3-12.2:1.0 0764:0501`.
for interface in /sys/bus/usb/devices/*:*; do
  [ "$(cat "$interface/bInterfaceClass")" = 03 ] || continue
  device=${interface%:*}
  echo "$(basename "$interface") $(cat "$device/idVendor"):$(cat "$device/idProduct")"
done

echo -n '<interface>' | sudo tee /sys/bus/usb/drivers/usbhid/bind
```

## 3. Dump the UPS

```sh
sudo brownout probe --dump ./dump
```

`probe` writes the files, then reads the UPS once and prints what it decoded:

```
Wrote the report descriptor and the feature reports to ./dump.
Model:           0764:0501 CP1500PFCLCD (serial 000000000000)
Power source:    mains
Battery:         100%, resting
Runtime:         10m
...
```

Keep the `Model:` line. A quirk and a test both need the IDs and the model string in it.

The directory has `descriptor.bin`, and one `feature-<id>.bin` for each feature report, where
`<id>` is the report ID as two hex digits. `probe` also lists each report that the descriptor
declares but the UPS doesn't return. Some models don't return every report they declare, so this
list isn't an error.

`probe` can fail and still write files:

- If it fails with "the device has no numbered feature report with `ACPresent` or `Discharging`",
  the dump is complete.
- If it fails before it prints the "Wrote" line, brownout couldn't parse the descriptor, and the
  directory has only `descriptor.bin`.

In both cases, open an issue and attach the directory. We need the dump to fix the driver.

The files contain the raw bytes of the descriptor and the reports. The UPS sends its serial number
as a USB string, so the files don't contain it.

## 4. Restart the program you stopped

Start the NUT driver again, then check that it reports a status:

```sh
sudo systemctl start nut-driver@<ups-name>.service
upsc <ups-name> ups.status
```

## 5. Compare the values

Compare the output of `probe` with the values from step 1. Load and runtime change from minute to
minute, so expect small differences in them. The input, output, and battery voltages, the nominal
power, and the transfer voltages should match.

If a value is off by a constant factor, such as a battery voltage that reads two thirds of the
real one, correct it with a quirk. A quirk is a config entry that lists fixes for the UPSes it
matches. As in step 2, stop the program that reads the UPS. Then write a `[[quirk]]` entry in a
config file and run `probe` with it:

```toml
[ups.test]
name = "Test"
driver = "hid"

[shutdown]
on_battery_for = "120s"
client_grace = "90s"
outlet_off_after = "60s"

[[quirk]]
vendor_id = 0x0764
product_id = 0x0501
model = "CP1500PFCLCD"
fixes = [{ fix = "scale", value = "battery_voltage", factor = 1.5 }]
```

```sh
sudo brownout probe --config ./test.toml
```

`probe` logs "applying quirk fixes to the UPS" with a list of the fixes, including any built-in
ones. If your fix isn't in the list, check `vendor_id`, `product_id`, and `model` against the
`Model:` line of the output. `model` must exactly equal the model string that the UPS reports. The
[Quirks section of the design doc](design.md#quirks) lists the fixes.

If a value is missing, or wrong in another way, the driver needs a change. Open an issue with the
dump and the expected values.

## 6. Add the fixture

Copy the dump to `tests/fixtures/<vendor>-<model>/`, with the vendor and model in lowercase, such
as `tests/fixtures/cyberpower-cp1500pfclcd/`. Then add a test beside the CP1500PFCLCD test in the
HID driver's tests. Your test should build a driver from the fixture and compare the whole decoded
state with the values from step 1.

If the UPS needs a quirk, add the entry to the built-in quirk table. In the test, build the driver
with the IDs and the model from the `Model:` line, and pass it the built-in table. A quirk matches
on those IDs and that model, so the test fails if the quirk stops applying.

Add a row for the UPS to the [hardware list](hardware.md), and a section for any caveats.

Open a pull request with the fixture and the test, and put the expected values in its description.
If you can't write the test, open an issue and attach the dump directory and the expected values.
