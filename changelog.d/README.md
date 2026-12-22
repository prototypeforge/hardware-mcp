# Changelog entries

One file per change, so that two pull requests never edit the same lines. Name it
`<name>.<kind>.md`, where the kind is `added`, `changed`, `deprecated`, `removed`, `fixed` or
`security`; for example `siglent-sdm3000.added.md`. Write one Markdown list item:

```markdown
- **Siglent SDM3000** multimeters (`siglent.sdm3000`): what it does, and whether it ran on real hardware.
```

A release collects them into [CHANGELOG.md](../CHANGELOG.md) with `scripts/changelog.sh collect`.
