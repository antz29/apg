# apg migration guide

Written by `apg init`; read and worked by the **migration-agent**, which finds it here in the repo's `apg/` dir.

The layout was at apg 0.31.0; this binary is apg 0.31.1. Run the **migration-agent** to work the tasks below, then re-run `apg scan`.

## Migration: 0.31.0 → 0.31.1

### v0.31.1

- **Re-scan the layout.** C++ module and member FQNs move from `cpp.cpplib*` to
  `cpp.src/cpplib*`. Run `apg scan` with the new binary so the derived graph
  carries the new identities.
- **Rewrite C++ code references in durable nodes and plans.** Any
  `implemented-by` target, note `details` target, or plan task/planned-node FQN
  naming a `cpp.*` code identity must be updated to its new path-based
  rendering; a durable reference to the old rendering is drift.
