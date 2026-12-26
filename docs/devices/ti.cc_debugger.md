# TI CC Debugger

| Driver | Instruments | Status | Coverage |
|---|---|---|---|
| `ti.cc_debugger` | TI CC Debugger, for the CC253x, CC254x and other 8051 radio chips | **untested**, simulator only | halt, step, memory; flash read, page erase, verified write and full erase on the CC253x and CC254x |

`ccdebugger://` opens the debugger for TI's 8051 radio chips. The debug commands
are those of TI's Debug Interface Specification (SWRA124). TI does not document
how they travel over USB; those facts come from the
[cc-tool](https://github.com/dashesy/cc-tool) project, no code does.

**Access.** On Windows the debugger needs the WinUSB driver, which
[Zadig](https://zadig.akeo.ie) installs for "CC Debugger", USB ID 0451 16A2. It
takes the place of TI's driver, so SmartRF Studio and SmartRF Flash Programmer
do not find the debugger until that is undone in the Device Manager. On Linux
the user needs access to the USB device.

**The chip.** Connecting to the debugger leaves the chip alone.
`target.connect` resets and halts it; disconnecting resets it and lets it run.
Memory is read by having the halted chip run single instructions, which put its
registers back afterwards.

**Flash** (CC253x and CC254x). `flash.write` first reads the place and refuses,
with nothing written, if it is not erased; then it writes through the chip's DMA
and reads the result back. `flash.erase_page` checks that the page is blank.
Both, like `memory.write` and `flash.erase_chip`, are `actuate`: they change the
target, not the debugger, but nothing brings an erased program back. A locked
chip only takes `flash.erase_chip`, which erases the program with the lock.

`sim://ccdebugger` runs the debug commands on a small 8051 with a flash controller.
No real debugger has been used yet.
