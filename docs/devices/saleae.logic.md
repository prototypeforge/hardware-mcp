# Saleae Logic 8, Logic Pro 8 and Logic Pro 16

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `saleae.logic` | Saleae Logic 8, Logic Pro 8, Logic Pro 16 | untested on hardware | timed, edge- and pulse-triggered and manual captures, digital and analog; edges, frequency, duty cycle, voltages; I2C, SPI and serial decoding. Needs Saleae's Logic 2 running |

| Model | Supported | Through |
| --- | --- | --- |
| Logic 8, Logic Pro 8, Logic Pro 16 | yes (`saleae.logic`) | the Logic 2 app or the headless server |
| Logic MSO | yes (`saleae.mso`) | the headless server only |
| the original Logic, Logic 4, the original Logic 16 | no | Saleae's API marks them as not supported |

Saleae publishes no USB protocol, but its software has an
[automation API](https://docs.saleae.com/): a gRPC server on
`127.0.0.1:10430`. The adapter is a client of it, so Saleae's software must run
on the same computer, as the same user:

- **Logic 2 app**: switch on the automation server in its preferences.
- **Headless server**: part of Saleae's Python package `logic2-automation`.

Then connect to `saleae://`, or `saleae://<device-id>` when several analyzers are
connected. `?port=10500` selects another port; since anything could listen there,
that needs `--allow-connect 127.0.0.1`. hardware-mcp contains none of Saleae's
software and does not start it. Its licence allows use with Saleae's own devices only.

1. **Choose channels and rates**: `channels.digital` (`"0-3,6"`), `channels.analog`,
   `rate.digital`, `rate.analog`, `threshold`. Channels count from 0, as printed
   on the device. Which rates work depends on model and channels; Logic 2 checks
   them when the capture starts, and its explanation is passed on.
2. **Capture**: `capture.timed`, `capture.on_edge`, `capture.on_pulse`,
   `capture.on_level` (MSO), or `capture.start` and `capture.stop`. One command
   waits up to 60 s. One capture is kept; it is closed, unsaved, when the next one
   is made and on disconnect.
3. **Read it**: `edges.stats`, `edges.list`, `wave.stats`, `wave.data`,
   `decode.i2c`, `decode.spi`, `decode.serial`. At most 2000 items per answer;
   `from` pages through the rest.

The measurements `frequency`, `duty_cycle` and `voltage_dc` are for the virtual
bench: each makes a short capture (`measure.window`, 100 ms) of one channel
(`measure.channel`) and closes it, leaving the kept capture alone.

Logic 2 hands data over as files. They go into a directory in the system's
temporary folder that only this user can enter, and are deleted once read. A
channel may have up to 10 million transitions or 20 million samples.

On the Logic MSO, digital channel `4 × port + n` is input `n` of the probe on
instrument port `port`. Not mapped: saving `.sal` files, high-level analyzers
(Saleae extensions), linked trigger channels, analog pulse triggers, and digital
signals derived from scope channels.

The messages follow `saleae.proto` 1.4.0 and the files Saleae's descriptions of
binary format versions 0 and 1. `sim://logic8`, `sim://logicpro8`,
`sim://logicpro16` and `sim://logicmso` simulate the server: 1 to 8 kHz on
digital channels 0 to 7, and a 50 Hz sine around 1.65 V on the analog ones.
