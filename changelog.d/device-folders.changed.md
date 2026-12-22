- **Adding a device no longer edits shared files.** Descriptors in `drivers/` are found by the build;
  a device with a protocol of its own is one folder in the new `hwmcp-devices` crate; each driver has
  a page in `docs/devices/`; changelog entries are files in `changelog.d/`. Addresses, simulators
  and drivers work as before. The scheme of a device's address may now be written in capitals, as it
  could for the others.
- **Architecture decision records** in `docs/adr/`, a `CONTRIBUTING.md` and a pull request template.
