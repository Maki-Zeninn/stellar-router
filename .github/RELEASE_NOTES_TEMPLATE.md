# Release Notes — stellar-router `vX.Y.Z`

> Copy this template when drafting a new GitHub release. Replace every
> `<!-- placeholder -->` comment and all `vX.Y.Z` / `YYYY-MM-DD` tokens,
> then delete this instruction block before publishing.

---

## Highlights

<!-- 2–4 sentences describing the most important changes in this release.
     Aim at operators and integrators who need a quick executive summary
     before they decide whether to upgrade. -->

---

## Breaking Changes

<!-- List every change that requires callers to update code or re-deploy.
     If none, write "None." — do not omit this section. -->

| Contract / Component | What changed | Migration |
|---|---|---|
| <!-- e.g. `router-registry` --> | <!-- e.g. `register_with_check` parameter order changed --> | <!-- e.g. Swap `address` and `version` arguments at every call site --> |

---

## New Features

<!-- One bullet per feature. Lead with the contract or component name.
     Mention the entry point, event, or config key introduced. -->

- **`router-core`** — <!-- description -->
- **`router-registry`** — <!-- description -->
- **`router-access`** — <!-- description -->
- **`router-middleware`** — <!-- description -->
- **`router-timelock`** — <!-- description -->
- **`router-multicall`** — <!-- description -->
- **`router-quote`** — <!-- description -->
- **`router-execution`** — <!-- description -->
- **`metrics`** — <!-- description -->
- **`api-server`** — <!-- description -->

> Remove lines for components that have no new features in this release.

---

## Bug Fixes

<!-- One bullet per fix. Reference the issue number where available. -->

- <!-- Fixes #NNN: short description -->

---

## Security

<!-- Describe any security-relevant changes: new input validation, privilege
     restrictions, threat-model updates, or CVE mitigations.
     If none, write "No security changes in this release." -->

---

## Deprecations

<!-- List entry points, config keys, or behaviours that are deprecated and
     will be removed in a future release. Include the planned removal version
     if known. If none, write "None." -->

| Item | Replacement | Planned removal |
|---|---|---|
| <!-- deprecated symbol --> | <!-- replacement --> | <!-- e.g. v1.0.0 --> |

---

## WASM Artifacts

The following WASM files are attached to this release:

| File | SHA-256 |
|---|---|
| `router_core.wasm` | <!-- paste from SHA256SUMS --> |
| `router_registry.wasm` | <!-- paste from SHA256SUMS --> |
| `router_access.wasm` | <!-- paste from SHA256SUMS --> |
| `router_middleware.wasm` | <!-- paste from SHA256SUMS --> |
| `router_timelock.wasm` | <!-- paste from SHA256SUMS --> |
| `router_multicall.wasm` | <!-- paste from SHA256SUMS --> |
| `router_quote.wasm` | <!-- paste from SHA256SUMS --> |
| `router_execution.wasm` | <!-- paste from SHA256SUMS --> |

Checksums are also bundled in `SHA256SUMS` attached to this release.

---

## Upgrade Guide

<!-- Step-by-step instructions for upgrading from the previous release.
     Include: re-deploy steps, initialize() calls needed, storage migration
     notes, and any configuration changes.
     If this is a patch release with no migration required, write:
     "Drop-in replacement. Re-deploy WASM artifacts; no storage migration required." -->

### 1. Re-deploy contracts

Deploy contracts in dependency order (see [`docs/deployment.md`](docs/deployment.md)):

```bash
# Example — replace with your network and account
stellar contract deploy \
  --wasm router_core.wasm \
  --network <NETWORK> --source <ACCOUNT>
```

### 2. Storage migration

<!-- Describe any ledger storage migrations, or delete this section. -->

### 3. Configuration changes

<!-- Describe changed environment variables or initialization parameters,
     or delete this section. -->

---

## Acknowledgements

<!-- Thank contributors, auditors, or reporters who made this release possible.
     Use GitHub @mentions for contributors with accounts. -->

---

## Full Changelog

<!-- The CI pipeline populates this automatically via git-cliff when the
     release tag is pushed. You can preview it locally with:
         git cliff --latest --strip header
     Paste the output here if drafting notes before the tag is created. -->
