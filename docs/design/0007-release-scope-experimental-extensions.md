# ADR 0007 — Release scope: experimental extensions

- Status: **accepted** (2026-12-09). Maintainer decision.
- Related: `RELEASING.md` ("Compatibility policy before 1.0"), `docs/src/experimental.md`.

## Decision

`onrush-cluster` (feature `cluster`), `onrush-webmcp` (feature `webmcp`) and
`onrush-storage-cloud` (feature `storage-cloud`) leave the release train. They become
**experimental**.

- The code stays. The workspace builds and tests them in CI.
- The compatibility policy does not cover them. A change needs no Breaking entry and no
  upgrade-guide section.
- Headline lists do not advertise them. Full feature lists mark them "(experimental)".
- The book documents them in a separate "Experimental" part.

## Why

The release must promise only what the maintainer can support. These three crates have few users
and large dependency trees (iroh, `object_store`). A promise about them would slow the core work.

## Related decisions

- **Keep the name `PolicyRouter::independently_authenticated`.** The name says why the group skips CSRF.
- **Derived pages keep the built-in stylesheet.** `rush eject` and `rush gen tailwind` must fully replace it.
- **Stay on Toasty.** The typed layer is the seam for a later swap.
- **Updated 2026-12-16.** Publish the public beta to crates.io starting with 0.63.1. The umbrella crate needs all optional dependencies on the registry. Experimental features keep their existing support status.
