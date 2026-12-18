# apg migration guide

Written by `apg init`; read and worked by the **migration-agent**, which finds it here in the repo's `apg/` dir.

The layout was at apg 0.38.1; this binary is apg 0.38.2. Run the **migration-agent** to work the tasks below, then re-run `apg scan`.

## Migration: 0.38.1 → 0.38.2

### v0.38.2

- **Reconcile `details` and `implemented-by` code references (a layout at
  v0.38.0 or v0.38.1).** The v0.38.1 `details`-edge validation change checks
  `details` and `implemented-by` targets against the scanned graph. In
  `apg/layers`, find every `details` and `implemented-by` target that resolves
  to no node in the scanned graph and reconcile it: delete notes and edges
  whose target is absent, and re-point renamed code FQNs to their current
  identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on
  the reconciled `apg/layers` layout.
