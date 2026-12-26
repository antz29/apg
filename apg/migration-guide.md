# apg migration guide

Written by `apg init`; read and worked by the **migration-agent**, which finds it here in the repo's `apg/` dir.

The layout was at apg 0.38.4; this binary is apg 0.39.0. Run the **migration-agent** to work the tasks below, then re-run `apg scan`.

## Migration: 0.38.4 → 0.39.0

### v0.39.0

- **Reconcile `details` and `implemented-by` code references (a layout at v0.38.4).** The v0.39.0 validation changes make ingestion tolerate a gone `implemented-by` or `details` code target (the claim edge is dropped with a diagnostic naming the source node, edge kind and missing target), scope the write-path code-ref check to the written nodes' out edges, and refuse a plan task `deletes` of code a surviving Note `details` edge still claims. No node-file format change requires rewriting layers. In `apg/layers`, find every `details` and `implemented-by` target that resolves to no node in the scanned graph and reconcile it: delete notes and edges whose target is absent, and re-point renamed code FQNs to their current identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on the reconciled `apg/layers` layout.
