<p align="center"><img src=".github/hero.svg" alt="operator" width="880"></p>

# operator

[![Open in Hanzo](https://hanzo.app/badges/open-in-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=open) [![Edit with Hanzo](https://hanzo.app/badges/edit-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=edit) [![Deploy with Hanzo](https://hanzo.app/badges/deploy-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=deploy)

**One Rust binary that runs the Hanzo platform on Kubernetes** — 32 CRD Kinds,
one reconcile loop, an API group you pick at install time. Declare an `App`,
`Service`, `Gateway`, `Datastore`, `Network`, or `Ingress` and the operator
materializes the Deployments, Services, StatefulSets, TLS, autoscaling, and
KMS-synced secrets behind it. See [`LLM.md`](./LLM.md) for the agent-friendly
architecture reference.

## Canonical homes

| Impl  | Repo                              | Image                         |
|-------|-----------------------------------|-------------------------------|
| Rust  | `hanzoai/operator` (this repo)    | `ghcr.io/hanzoai/operator`    |
| Go    | `luxfi/operator`                  | `ghcr.io/luxfi/operator`      |

Both implementations target **full feature parity** against a shared CRD wire
contract (`crd-contract.json`) — each cluster deploys whichever language fits
its operating context (Hanzo web2 ↔ Lux web3).

## What it manages

Kinds at `<api-group>/v1` (with `kms.<api-group>/v1` for `KMSSecret` and the
fixed blockchain group for chain runtimes). No compat aliases — the v1 Kinds
are the one way.

| Kind | Purpose | Materializes |
|------|---------|--------------|
| `App` | Role-dispatch super-facade (`spec.role`) | Dispatches to Service / Datastore / DNS / Ingress profiles |
| `Service` | Stateless service | Deployment, Service, Ingress, HPA, PDB, NetworkPolicy, KMSSecret |
| `Datastore` | Generic stateful service (`spec.type`) | StatefulSet, ClusterIP + headless Service, PVC, KMSSecret |
| `SQL` / `KV` / `DocDB` / `S3` | Thin facades over `Datastore` | Same as `Datastore` |
| `Gateway` | API gateway | Deployment, Service, ConfigMap, Ingress |
| `MPC` | Multi-party computation threshold cluster | StatefulSet, ClusterIP + headless Service |
| `Network` | Blockchain validator network | StatefulSet (validators), Services, PVC |
| `LuxRuntime` / `BitcoinRuntime` / `EthereumRuntime` / `SolanaRuntime` | Chain node runtimes | StatefulSet, Services, PVC, Jobs |
| `NodeFleet` | Pinned node fleet | StatefulSet, Services |
| `Ingress` | Multi-domain routing with cert-manager TLS | Ingress resources |
| `DNS` | Multi-tenant CoreDNS deployment | Deployment, Service |
| `Base` | `hanzoai/base-ha` cluster (Quasar-pinned writer) | StatefulSet, headless + ClusterIP Services |
| `KMSSecret` | Namespace-scoped KMS secret projection | Kubernetes `Secret` (opt-in via `KMS_PROJECTOR=true`) |
| `HelmRelease` | Declarative Server-Side Apply Helm chart reconciler | Chart resources |
| `IAM` / `KMS` / `LLM` / `Indexer` / `Explorer` | Thin facades over `Service` | Same as `Service` |
| `SPA` / `Static` / `Queue` / `Observability` / `Function` | App-shaped facades | Service / Datastore facades |
| `Chain` / `Validator` | Sub-resources of `Network` (NoOp stubs) | — |

## Quick start (Local Dev & Cluster)

Requires Rust 1.85+ (Dockerfile pins 1.95). Zero mandatory environment variables
for tests, linting, CRD generation, or local runs:

```bash
# Run the full unit test suite + strict clippy lint (matches CI in hanzo.yml)
make test
make lint

# Run locally against your current kubeconfig context (single replica, no lease wait)
cargo run --bin operator -- --leader-election=false

# Install CRDs + operator into the current kubeconfig context (idempotent SSA)
operator install --image ghcr.io/hanzoai/operator:vX.Y.Z

# Install, then apply platform App CRs
operator up --image ghcr.io/hanzoai/operator:vX.Y.Z --manifests ./crs
```

All optional subsystems (`KMS_PROJECTOR`, `UPGRADE_FSM_ENABLED`) default off and
fail safe. `TENANT_CONTROLLER` defaults on and can be disabled with
`TENANT_CONTROLLER=false`.

Example workload CR:

```yaml
apiVersion: hanzo.ai/v1
kind: Service
metadata:
  name: hello
  namespace: hanzo
spec:
  image: ghcr.io/hanzoai/hello:v1.0.0
  env:
    - name: PORT
      value: "8080"
  autoscaling:
    enabled: true
    minReplicas: 2
    maxReplicas: 10
```

`kubectl apply -f` it and the operator reconciles the Deployment, Service,
Ingress, HPA, PDB, NetworkPolicy, and KMSSecret behind it.

## Critical invariant

`spec.env`, `spec.volumes`, and `spec.volumeMounts` MUST be honored on every
generated Deployment:

```bash
cargo test --lib controllers::service::tests
```

When a `Service` CR sets `autoscaling.enabled = true`, the operator emits the
Deployment with **no** `spec.replicas` so the HPA is the sole field manager for
that field (Server-Side Apply would otherwise fight the HPA on every reconcile
cycle).

## Build / Test / Lint

```bash
make build   # cargo build --release (operator + generate-crd-yaml)
make test    # cargo test --lib (matches hanzo.yml CI)
make lint    # cargo clippy --all-targets -- -D warnings (matches hanzo.yml CI)
make fmt     # cargo fmt --check
make crds    # regenerate k8s/crds/all-*.yaml for all universes
make clean   # cargo clean
```

## API group rebinding

kube-rs's `CustomResource` derive bakes the default API group (`hanzo.ai`) at
compile time. Regenerate CRD YAML for any universe via `generate-crd-yaml`
(writes to stdout when `--out` is omitted):

```bash
cargo run --bin generate-crd-yaml -- --api-group hanzo.ai    --out k8s/crds/all-hanzo.ai.yaml
cargo run --bin generate-crd-yaml -- --api-group lux.cloud   --out k8s/crds/all-lux.cloud.yaml
cargo run --bin generate-crd-yaml -- --api-group zoo.cloud   --out k8s/crds/all-zoo.cloud.yaml
cargo run --bin generate-crd-yaml -- --api-group osage.cloud --out k8s/crds/all-osage.cloud.yaml
```

The running binary accepts `--api-group X.Y` / `OPERATOR_API_GROUP=X.Y` and uses
the resolved group for owner references and dynamic `KMSSecret` references.

## Layout

```
src/
  main.rs              clap args, leader election, controller spawn
  lib.rs               library facade (re-exports)
  crd.rs               CRD types
  crd_types.rs         JsonSchema wrappers for k8s-openapi types
  helm.rs              HelmRelease CRD + Server-Side Apply reconciler
  install.rs           CRD bundle + operator self-install (`install` / `up`)
  manifests.rs         pure K8s object builders
  apply.rs             server-side apply (typed + DynamicObject)
  api_group.rs         runtime API-group resolution
  registry.rs          OCI registry auth + tag polling
  zapclient.rs         ZAP binary RPC client for KMS
  controllers/         one module per Kind
  core/                shared reconciler primitives (leader, error, secret, status)
  bin/
    generate_crd_yaml.rs   CRD YAML generator with --api-group and --out
k8s/crds/              generated CRD YAMLs per universe
```

## Rules

- Never `:latest`, `:main`, `:dev` — semver tags only (`vX.Y.Z`).
- Honor `spec.env`, `spec.volumes`, `spec.volumeMounts` on every workload.
- Edition `2021`, Rust 1.85+ (Dockerfile 1.95), kube 4, k8s-openapi 0.28 (`v1_33`), schemars 1, `jiff` (not `chrono`), `rustls` with `aws-lc-rs`.

## Hanzo HA & Quasar Consensus architecture

Hanzo HA (`hanzoai/ha`, backed by native Quasar consensus from `lux.network/consensus/protocol/quasar`) is the single coordination authority owning membership, placement, writer grants, and monotonic fencing epochs across the cloud, network/ingress, data planes, and blockchain chains; `hanzoai/kine` is retained as the Kubernetes etcd-compatible adapter. Rendezvous hashing in `hanzoai/ha` proposes placement preferences only; Quasar/Kine coordination provides fenced writer ownership. Operator reconciles workloads and coordinates prior-writer fencing, catch-up, promotion, and repair. GitOps owns resource specs; Operator owns observed state and child workloads. See [HIP-0125](https://github.com/hanzoai/hips/blob/main/HIPs/hip-0125-consensus-plugin-placement-platform.md).

## License

BSD-3-Clause (see [`LICENSE`](./LICENSE)).

## Hanzo — the Open AI Cloud

Open source · every language · on-chain settlement. [hanzo.ai](https://hanzo.ai) · [docs.hanzo.ai](https://docs.hanzo.ai)

**SDKs in every language** — [Python](https://github.com/hanzoai/python-sdk) (flagship) · [TypeScript](https://github.com/hanzoai/js-sdk) · [Go](https://github.com/hanzo-go/sdk) · [Rust](https://crates.io/crates/hanzo-client) · [C++](https://github.com/hanzo-cpp/sdk) · [Swift](https://github.com/hanzo-swift/sdk) · [Kotlin](https://github.com/hanzo-kt/sdk) · [umbrella](https://github.com/hanzoai/sdk)
