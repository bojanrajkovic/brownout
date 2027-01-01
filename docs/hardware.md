# Hardware

brownout supports only the USB UPS models that it has a dump of. To add yours, follow
[Dumping a new UPS](dumping-a-ups.md).

| UPS | USB ID | Model string | Built-in fixes | Cuts its outlets |
| --- | --- | --- | --- | --- |
| CyberPower CP1500PFCLCD | 0764:0501 | `CP1500PFCLCD` | `zero_startup_delay` | Untested |
| CyberPower CP1500PFCRM2U | 0764:0601 | `CP1500PFCRM2U` | `zero_startup_delay` | Yes |
| Goldenmate UPS-1500VA-10BKW01-UG | 06da:ffff | `Smart-Battery` | `zero_runtime_is_unknown`, `no_outlet_control` | No |

The CyberPower fix applies to every UPS with vendor ID 0764. The Goldenmate fixes apply only to a
UPS that also reports the product ID and model string in the table. The
[Quirks section of the design doc](design.md#quirks) explains each fix and how to override a
built-in quirk.

## Battery tests

During a quick or deep battery test, both CyberPower models report mains power and report the test
as in progress until it ends. The shutdown policy stays in its `Online` state for the whole test,
so a test can't start a shutdown.

If the power is cut during a test, the CP1500PFCRM2U aborts the test within 2 seconds and reports
that it's on battery. The policy then moves to `OnBattery`, and the shutdown triggers can fire as
in any other power cut. We haven't cut the power during a test on the CP1500PFCLCD.

## CyberPower CP1500PFCLCD

The UPS counts its outlet delays in steps of 60 seconds, so brownout rounds a delay up to the next
minute. brownout sends the UPS the outlet command, but we haven't tested whether the outlets turn
off.

## CyberPower CP1500PFCRM2U

This is the rack-mount model of the CP1500PFCLCD, with a different product ID. `lsusb` lists the UPS
as `PR1500LCDRT2U`, the name that the USB ID database has for product ID 0601. Unlike the
CP1500PFCLCD, it reports its real power, so brownout uses the measured value instead of estimating
it from the load.

The UPS counts its outlet delays in steps of 60 seconds, like the CP1500PFCLCD. After brownout sends
the outlet command, the front panel counts down until the UPS turns the outlets off. What happens
next depends on the power source and the startup delay. In these tests, the shutdown delay was one
minute:

| Startup delay | Outlets cut on battery | Outlets cut on mains |
| --- | --- | --- |
| Zero, which brownout sends | Stay off until mains returns | Back on after about 12 seconds |
| 2 minutes | Back on after about a minute, still on battery | Back on after about a minute |
| Not set | Not tested | Stay off |

The outlets come back on without a button press, except after the UPS cuts them on mains with no
startup delay set.

If the UPS cuts its outlets on battery with a startup delay of zero, it switches itself off about a
minute later and disconnects from USB. It starts again when mains returns. If the UPS cuts its
outlets on mains, it stays connected and still reports mains power. Only the output voltage and the
load, which are both zero, show that the outlets are off.

When mains power returns, the UPS reports for 2 or 3 seconds that it's on mains power but its
battery is discharging. Then it reports that the battery is charging. The UPS's runtime estimate
stays above zero each time it switches between mains power and battery.

## Goldenmate UPS-1500VA-10BKW01-UG

We returned ours because it can't cut power to its outlets. The UPS ignores the outlet command, so
its outlets stay on after the hosts shut down. If mains returns before the battery runs out, the
outlets stay on the whole time, and the shut-down hosts stay off until someone presses their power
buttons. If the battery runs out first, the UPS turns its outlets off but keeps reporting over USB.
When mains returns, the UPS turns the outlets back on without a button press. Hosts set to power
on when mains returns then boot.

The UPS also has these faults:

- It reports its battery voltage as a fixed 13.20 V, whatever the charge.
- It reports a runtime of zero for a few seconds when it switches between mains and battery.
  brownout treats that zero as unknown.
- It reports low battery at about 30% charge.
- For about 16 seconds after its USB cable is plugged back in, it reports made-up values. It
  first reports that mains is present, with 50% charge and a battery voltage of 3.60 V. Then it
  reports that it's on battery, and the reported charge drops 10 points every 2 seconds until it
  reaches the real charge.

The Goldenmate's product ID and model string are generic, so its built-in quirk can also match
other UPS models that report the same values.
