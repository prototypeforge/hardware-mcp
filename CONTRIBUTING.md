# Contributing

The most useful contribution is a definition for the instrument on your desk. The
[driver guide](docs/DRIVERS.md) shows how to write one, and a
[device request](https://github.com/prototypeforge/hardware-mcp/issues/new?template=device-request.yml)
is welcome if you would rather not.

## The one rule

**Adding a device adds files. It does not edit the core or another device.**

| File | When |
|---|---|
| `drivers/<vendor>/<product>.toml` | always: the definition, one per product |
| `docs/devices/<driver id>.md` | always: its page, beginning with its row of the support table |
| `changelog.d/<name>.added.md` | always: one list item |
| `crates/hwmcp-devices/src/devices/<device>/` | only for a protocol of its own |
| `crates/hwmcp-devices/tests/<device>.rs` | with the folder above |

The build finds them all. Leave the README's support table and `CHANGELOG.md` alone; a release updates
them. The reasons are in [ADR 0001](docs/adr/0001-devices-stay-out-of-the-core.md) and
[ADR 0002](docs/adr/0002-one-definition-file-per-product.md).

If the device needs something the core cannot do, open a separate pull request for that, with an
[architecture decision record](docs/adr/README.md).

## Before you open a pull request

```sh
scripts/fmt.sh      # formats, device adapters included
scripts/check.sh    # everything CI runs on Linux; no hardware needed
```

Mark values worth watching with [`dashboard`](docs/DRIVERS.md#values-for-the-virtual-bench-dashboard), so
they can go on the virtual bench. Say what ran on real hardware and what did not.
