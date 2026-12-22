# FNIRSI FNB58

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `fnirsi.fnb58` | FNIRSI FNB58 USB tester | written and simulated; the hardware run is still to come | VBUS voltage, current, power, D+ and D-, temperature, charge and energy counted from the samples, the last 10 s of samples at 100/s |

`fnb58://` opens the HID interface of the only FNB58 plugged in, and
`fnb58://<usb-serial>` one of several; discovery lists each with its serial
number. On Windows the interface belongs to the HID class driver, so nothing is
installed; on Linux it is a `/dev/hidraw*` node, which needs read and write
permission (a udev rule for 2e3c:5558). The meter's serial port and small disk
are not used.

The protocol is baryluk's description in
[fnirsi-usb-power-data-logger](https://github.com/baryluk/fnirsi-usb-power-data-logger):
64-byte reports starting `AA`, ending in a CRC-8 (polynomial 0x39, initial value
0x42). After `AA 81` and `AA 82` twice, the meter sends four samples every 40 ms,
and keeps doing so while the host sends `AA 83`. The adapter sends it every
second; on one meter the readings stopped about 1.5 s after the last one. A
sample holds the voltage and current in 10 µV and 10 µA, D+ and D− in mV, and
the temperature in 0.1 °C. A report with a wrong checksum is skipped and
counted.

A background task reads every report, so nothing is lost between queries. The
measurements are the mean of the latest report's four samples. The meter sends
no energy or charge over USB: the adapter adds them up, 10 ms per sample, from
connecting or `counter.reset`. `trace.recent` gives up to the last 1000 samples
(10 s). A reading older than 1.5 s is a timeout, and a broken link says to
reconnect.

Nothing that changes the meter's settings or triggers a fast-charge protocol is
known over USB. One reverse-engineered client guesses at report types 85 and 86
for triggering; they are not sent here, because a trigger raises the voltage on
whatever is plugged in.

`sim://fnb58` draws 0.25 A at 5.08 V, the current 10 mA up and down once a
second, and stops sending 1.5 s after the last `AA 83`, like the real one.
