# LLM.md — hanzoai/operator

Canonical Rust Kubernetes operator for the Hanzo platform (`hanzo.ai`, `lux.cloud`,
`zoo.cloud`, `osage.cloud` via `--api-group` / `OPERATOR_API_GROUP`). Go web3 sibling:
`luxfi/operator`. Both share the CRD wire contract in `crd-contract.json`.

## Stack & Toolchain

- Rust 1.85+ (Dockerfile pins `1.95`), edition `2021`.
- `kube` 4 (`runtime`, `derive`, `ws`), `k8s-openapi` 0.28 (`v1_33`), `schemars` 1, `jiff` (no `chrono`).
- TLS: `rustls` 0.23 with `aws-lc-rs` explicitly installed at startup in `src/main.rs` (disambiguates `aws-lc-rs` vs `ring`).
- Inter-service KMS: native ZAP binary RPC (`src/zapclient.rs`) + optional IAM HTTP transport.
- Image: `ghcr.io/hanzoai/operator:vX.Y.Z` (pulled via `oci.hanzo.ai/hanzoai/operator`). Semver tags only — never `:latest`, `:main`, `:dev`.

## Build, Test, CI

- `make test` / `cargo test --lib` — full unit suite (no filter).
- `make lint` / `cargo clippy --all-targets -- -D warnings`.
- `make fmt` / `cargo fmt --check`.
- `make build` / `cargo build --release` — builds `operator` and `generate-crd-yaml`.
- `make crds` — regenerates `k8s/crds/all-<group>.yaml` via `generate-crd-yaml --api-group <g> --out <file>`.
- Local dev run (zero mandatory env vars): `cargo run --bin operator -- --leader-election=false`.
- CI: `.hanzo/workflows/cicd.yml` delegates to `hanzoai/ci/.github/workflows/build.yml@v2` reading root `hanzo.yml` (`cargo test --lib` + `cargo clippy --all-targets -- -D warnings` + BuildKit image). No deploy lane — `hanzoai/universe` pins semver tags and CD reconciles.

## Managed Kinds (32 total)

- **Workload / Core:** `App` (role-dispatch super-facade), `Service`, `Datastore`, `Gateway`, `MPC`, `Network`, `Ingress`, `DNS`, `Base`, `KMSSecret` (`kms.<group>/v1`), `HelmRelease`.
- **Facades:** `SQL`, `KV`, `DocDB`, `S3`, `IAM`, `KMS`, `LLM`, `Indexer`, `Explorer`, `SPA`, `Static`, `Queue`, `Observability`, `Function`.
- **Blockchain / Sub-resources:** `LuxRuntime`, `BitcoinRuntime`, `EthereumRuntime`, `SolanaRuntime`, `NodeFleet`, `Chain`, `Validator`.

`install::crd_bundle(group)` is the single source of truth for CRD generation (`operator install`, `operator up`, and `generate-crd-yaml`).

## Load-Bearing Invariants

1. **Passthrough preservation:** `spec.env`, `spec.volumes`, `spec.volumeMounts`, `securityContext`, and `enableServiceLinks` MUST be carried onto every materialized Deployment/StatefulSet. When `autoscaling.enabled = true`, omit `spec.replicas` so HPA owns it under Server-Side Apply.
2. **Pod `fsGroupChangePolicy`:** Whenever `fsGroup` is set without an explicit policy, default `fsGroupChangePolicy: OnRootMismatch` so restarts do not re-chown multi-gigabyte volumes.
3. **Leader election & fencing (`src/core/leader.rs`):**
   - `tokio::select!` drops all controllers immediately if leadership is lost or shutdown fires.
   - Lease takeover uses compare-and-swap (`resourceVersion`) and monotonic HA fencing epochs (`ha.hanzo.ai/fencing-epoch`).
   - `SIGINT`/`SIGTERM` drives the shutdown channel so the leader releases its Lease cleanly before exit.
4. **KMSSecret projector isolation (`src/controllers/kms.rs`):**
   - Opt-in (`KMS_PROJECTOR=true`, default `false`).
   - A `KMSSecret` writes ONLY to its own namespace and ONLY workload `Secret` types (refuses service-account token / reserved types and hijacking non-owned Secrets).
   - Reads ONLY paths granted to that namespace in `KMS_PROJECTIONS`; refuses `.` and `..` path/key segments; authenticates strictly with the operator's own IAM/ZAP credentials (`KMS_URL`, `KMS_CLIENT_ID`, `KMS_CLIENT_SECRET`, `KMS_ZAP_ADDR`, `KMS_ZAP_NODE`).
5. **Tenant controller (`src/controllers/tenant.rs`):** Enabled by default (`TENANT_CONTROLLER=false` to disable). Projects namespace-scoped RBAC and image-pull Secret into tenant namespaces (never `ClusterRoleBinding`).
6. **Managed upgrades (`src/controllers/service.rs`):** Opt-in (`UPGRADE_FSM_ENABLED=true`, default `false`); pre-flight orphan GC cleans up leaked snapshot/clone PVCs.
7. **Structured config serialization:** Replicator/config YAML (`replicate.yml`) is marshalled via `serde_yaml`, never string-interpolated.

## Layout

```
src/
  main.rs              CLI flags, aws-lc-rs init, leader election, controller join
  lib.rs               library exports
  crd.rs               CRD definitions
  crd_types.rs         JsonSchema wrappers for k8s-openapi types
  helm.rs              HelmRelease CRD + SSA reconciler
  install.rs           CRD bundle + operator bootstrap (`install` / `up`)
  manifests.rs         pure K8s manifest builders
  apply.rs             Server-Side Apply helpers
  api_group.rs         runtime API-group resolution
  registry.rs          OCI registry client
  zapclient.rs         ZAP binary RPC client
  controllers/         reconcilers (app, service, datastore, ingress, sql, kv, kms, tenant, bitcoin, ethereum, solana, ...)
  core/                leader election, error types, iam_admin, secret guards, status, reconciler helpers
  bin/generate_crd_yaml.rs  CRD YAML generator (`--api-group`, `--out`)
```

## Brand & Policy Rules

- Hanzo is the **Open AI Cloud** — `/v1/` endpoints only, never `/api/`.
- White-label cleanly across universes via `--api-group` / `OPERATOR_API_GROUP`.
- `LLM.md` is the sole tracked project memory file; `CLAUDE.md`/`AGENTS.md`/`GEMINI.md`/`QWEN.md` stay gitignored.
