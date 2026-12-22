# 0002. One definition file per hardware product

- Status: Accepted
- Date: 2026-12-22

## Context

A definition says how a product is recognized and what it can do. Definitions are what most contributors
write. When several products share a file, a change for one can break another, two contributors edit the
same lines, and nobody can say which of the products in the file was tested.

## Decision

Each hardware product has its own definition file, `drivers/<vendor>/<product>.toml`, and its own page,
`docs/devices/<driver id>.md`.

Models that one programming manual describes with **one command set** count as one product, as the Rigol
DS1054Z and DS1104Z do. As soon as a definition would
need to say "only on this model" about commands or limits, the models get separate files, as the Riden
RD6006 and the RD6012 family do.

A definition does not include or extend another one. Repeating lines is accepted.

Every definition names itself after its folder (`rigol.ds1000z` in `drivers/rigol/`), claims only its own
instruments, and has its own `status`: testing one product says nothing about another.

## Does it touch the core?

No. The build collects the files.

## Consequences

- Adding, testing, fixing or removing a product is a change to its own files.
- Similar products repeat each other, and a mistake in a common command has to be fixed in each file.
- Some existing definitions cover a family with small differences noted in the text, for example
  `saleae.logic` (the Logic 8 has a fixed threshold). They stay until someone has a reason to change
  them; new ones follow this decision.

## Alternatives

- **One file per vendor.** Fewer files, but every contributor to a common brand edits the same one.
- **A base definition that others extend.** Less repetition, but a change to the base changes every
  product built on it, including those nobody can test.
