<p align="center"><img src=".github/hero.svg" alt="operator" width="880"></p>

# operator

[![Open in Hanzo](https://hanzo.app/badges/open-in-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=open) [![Edit with Hanzo](https://hanzo.app/badges/edit-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=edit) [![Deploy with Hanzo](https://hanzo.app/badges/deploy-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/operator&ref=main&action=deploy)

**One Rust binary that runs the Hanzo platform on Kubernetes** — N CRD Kinds,
one reconcile loop, an API group you pick at install time. Declare a
`Service`, `Gateway`, `Datastore`, `Network`, or `Ingress` (and 20+ more) and
the operator materializes the Deployments, Services, StatefulSets, TLS,
autoscaling, and KMS-synced secrets behind it. See [`LLM.md`](./LLM.md) for the
agent-friendly deep dive.

## Canonical homes

| Impl  | Repo                              | Image                         |
|-------|-----------------------------------|-------------------------------|
| Rust  | `hanzoai/operator` (this repo)    | `ghcr.io/hanzoai/operator`    |
| Go    | `luxfi/operator`                  | `ghcr.io/luxfi/operator`      |

Both implementations target **full feature parity** against a shared CRD wire
contract — each cluster deploys whichever language fits its operating context
(Hanzo web2 ↔ Lux web3). Any change to the CRD wire shape lands in both impls.

## What it manages

Kinds at `<api-group>/v1`. No compat aliases — the v1 Kinds are the one way.

| Kind        | Purpose                                                   | Materializes |
|-------------|-----------------------------------------------------------|--------------|
| Service     | Stateless service (most common)                           | Deployment, Service, Ingress, HPA, PDB, NetworkPolicy, KMSSecret |
| Datastore   | Generic stateful service (dispatches on `spec.type`)      | StatefulSet, ClusterIP + headless Service, PVC, KMSSecret |
| SQL / KV / DocDB / S3 | Thin facades over Datastore for each engine     | Same as Datastore |
| Gateway     | KrakenD-based API gateway                                 | Deployment, Service, ConfigMap (krakend.json), Ingress |
| MPC         | Multi-party computation threshold cluster                 | StatefulSet, ClusterIP + headless Service |
| Network     | Blockchain validator network (mode derived from networkID + validators) | StatefulSet (validators), Services, PVC |
| LuxRuntime  | Lux primary-network validators + tenant chain imports     | StatefulSet, Services, PVC, CronJob, Jobs |
| NodeFleet   | Pinned node fleet                                         | StatefulSet, Services |
| Ingress     | Multi-domain routing with cert-manager TLS                | Multiple Ingress resources |
| DNS         | Multi-tenant CoreDNS deployment                           | Deployment, Service |
| Base        | hanzoai/base-ha cluster (Quasar-pinned writer)            | StatefulSet, headless + ClusterIP Services |
| IAM / KMS / LLM / Indexer / Explorer | Thin facades over Service          | Same as Service |
| SPA / Static / Queue / Observability / Function | App-shaped facades            | Service / Datastore facades |
| Chain / Validator | Sub-resources of Network (NoOp stubs)               | — |

## Quick start

```bash
# Install CRDs + operator (namespace, RBAC, Deployment) — idempotent SSA.
operator install --image ghcr.io/hanzoai/operator:vX.Y.Z

# Install, then apply your platform's App CRs so the operator brings the stack up.
operator up --image ghcr.io/hanzoai/operator:vX.Y.Z --manifests ./crs
```

Then declare a workload:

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

`spec.env`, `spec.volumes`, `spec.volumeMounts` MUST be honored on every
generated Deployment.

```bash
cargo test --lib controllers::service::tests
# env_is_carried_to_main_container ... ok
# volume_mounts_are_carried_to_main_container ... ok
# deployment_carries_volumes ... ok
```

When a Service CR sets `autoscaling.enabled = true`, the operator emits the
Deployment with **no** `spec.replicas` so the HPA is the sole field manager for
that field (server-side apply would otherwise fight the HPA on every reconcile
cycle).

## Build / Test

```bash
cargo build --release
cargo test --lib                      # unit tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## API group rebinding

kube-rs's `CustomResource` derive bakes the API group at compile time — the
default is `hanzo.ai`. To target another universe's API group, regenerate the
CRD YAML via the `generate-crd-yaml` binary:

```bash
generate-crd-yaml --api-group lux.cloud   --out k8s/crds/all-lux.cloud.yaml
generate-crd-yaml --api-group hanzo.ai    --out k8s/crds/all-hanzo.ai.yaml
generate-crd-yaml --api-group zoo.cloud   --out k8s/crds/all-zoo.cloud.yaml
generate-crd-yaml --api-group osage.cloud --out k8s/crds/all-osage.cloud.yaml
```

The running binary accepts `--api-group X.Y` / `OPERATOR_API_GROUP=X.Y` and uses
the resolved group for owner references and dynamic KMSSecret references.

## Layout

```
src/
  main.rs              clap args, leader election, controller spawn
  lib.rs               library facade (re-exports)
  crd.rs               CRD types
  crd_types.rs         JsonSchema wrappers for k8s-openapi types
  manifests.rs         pure K8s object builders
  apply.rs             server-side apply (typed + DynamicObject)
  api_group.rs         runtime API-group resolution
  controllers/         one module per Kind
  core/                shared reconciler primitives
    error.rs           OperatorError + Result
    leader.rs          coordination.k8s.io/v1 lease loop
    iam_admin.rs       POST /v1/iam/admin/applications/upsert
    secret.rs          KMSSecret hijack guard + NUL-byte rejection
    status.rs          status.conditions helpers
    reconciler.rs      Action requeue cadence + clamp_resync
  bin/
    generate_crd_yaml.rs   CRD YAML generator with --api-group rewriter
scripts/                migration scripts (v0.2.x → v0.3.0)
k8s/crds/               generated CRD YAMLs per universe
```

## Rules

- Never `:latest`, `:main`, `:dev` — semver tags only (`vX.Y.Z`).
- amd64 only (arm64 paused per global LLM.md 2026-04-27).
- Honor `spec.env/volumes/volumeMounts` — the load-bearing assertion.
- Edition `2021`, Rust 1.79+, kube 4, k8s-openapi 0.28 (v1_33), schemars 1, jiff (not chrono).

## License

BSD-3-Clause (see [`LICENSE`](./LICENSE) — header in source files).

## Hanzo — the Open AI Cloud

Open source · every language · on-chain settlement. [hanzo.ai](https://hanzo.ai) · [docs.hanzo.ai](https://docs.hanzo.ai)

**SDKs in every language** — [Python](https://github.com/hanzoai/python-sdk) (flagship) · [TypeScript](https://github.com/hanzo-js/sdk) · [Go](https://github.com/hanzo-go/sdk) · [Rust](https://github.com/hanzo-rs/sdk) · [C++](https://github.com/hanzo-cpp/sdk) · [Swift](https://github.com/hanzo-swift/sdk) · [Kotlin](https://github.com/hanzo-kt/sdk) · [umbrella](https://github.com/hanzoai/sdk)

## Hanzo HA & Quasar Consensus architecture

Hanzo HA (`hanzoai/ha`, backed by native Quasar consensus from `github.com/luxfi/consensus/protocol/quasar`) is the single coordination authority owning membership, placement, writer grants, and monotonic fencing epochs across the cloud, network/ingress, data planes, and blockchain chains; `hanzoai/kine` is retained as the Kubernetes etcd-compatible adapter. Rendezvous hashing in `hanzoai/ha` proposes placement preferences only; Quasar/Kine coordination provides fenced writer ownership. Operator reconciles workloads and coordinates prior-writer fencing, catch-up, promotion and repair. Hanzo Ingress (`hanzoai/ingress`, retiring and absorbing `hanzo-ha-proxy`) publishes routes only after promotion. GitOps owns resource specs; Operator owns observed state and child workloads. Cloud and blockchain networks share this lifecycle without conflating infrastructure coordination with chain-level block consensus. The live 3-node 2/3 CFT profile is distinct from HIP-0125's 7-voter 5/7 BFT target. See [HIP-0125](https://github.com/hanzoai/hips/blob/main/HIPs/hip-0125-consensus-plugin-placement-platform.md). This is the target integration contract, not a claim of shipped implementation.
