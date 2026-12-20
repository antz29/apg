# apg migration guide

Written by `apg init`; read and worked by the **migration-agent**, which finds it here in the repo's `apg/` dir.

The layout was at apg 0.38.3; this binary is apg 0.38.4. Run the **migration-agent** to work the tasks below, then re-run `apg scan`.

## Migration: 0.38.3 → 0.38.4

### v0.38.4

- **Reconcile `details` and `implemented-by` code references (a layout at
  v0.38.3).** The v0.38.4 validation changes make the write-path
  predecessor-stamp gate derive the required predecessor reviews from the
  layers a mutation authors (the added, updated or removed node's own layer, or
  both endpoint layers of an edge write) rather than every node file the
  mutation rewrites, and stop a later-tier in-edge write from moving a
  predecessor tier's content sha. No node-file format change requires rewriting
  layers. In `apg/layers`, find every `details` and `implemented-by` target
  that resolves to no node in the scanned graph and reconcile it: delete notes
  and edges whose target is absent, and re-point renamed code FQNs to their
  current identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on
  the reconciled `apg/layers` layout.
