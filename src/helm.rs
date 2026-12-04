//! Native `HelmRelease` CRD and Server-Side Apply chart reconciler.
//!
//! Renders Helm charts (OCI registries such as `oci://oci.hanzo.ai/charts/app`
//! or git/local paths such as `charts/app`) via `helm template` and applies
//! every resulting Kubernetes resource idempotently with Server-Side Apply
//! (`kube::api::Patch::Apply`).
//!
//! All planning, validation, argument construction, manifest splitting,
//! ordering, and scope classification are pure functions unit-tested offline.

use std::path::{Path, PathBuf};

use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams};
use kube::{Client, CustomResource, CustomResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::{OperatorError, Result};
use crate::crd::Phase;

/// Default reconciliation interval in seconds (5 minutes).
pub const DEFAULT_INTERVAL_SECS: u64 = 300;

/// SSA field manager for resources applied by `HelmRelease`.
pub const HELM_FIELD_MANAGER: &str = "hanzo-operator-helm";

fn default_interval_secs() -> u64 {
    DEFAULT_INTERVAL_SECS
}

fn default_include_crds() -> bool {
    true
}

/// Declarative Helm chart release reconciled via `helm template` + SSA.
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, JsonSchema, Default)]
#[kube(
    group = "hanzo.ai",
    version = "v1",
    kind = "HelmRelease",
    namespaced,
    status = "HelmReleaseStatus",
    shortname = "hr",
    printcolumn = r#"{"name":"Chart","type":"string","jsonPath":".spec.chart"}"#,
    printcolumn = r#"{"name":"Version","type":"string","jsonPath":".spec.version"}"#,
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Applied","type":"integer","jsonPath":".status.appliedResources"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct HelmReleaseSpec {
    /// OCI reference (`oci://oci.hanzo.ai/charts/app`) or git/local chart path (`charts/app`).
    pub chart: String,

    /// Semver pin for OCI or repository charts (e.g. `1.4.2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    /// Helm release name. Defaults to `metadata.name` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,

    /// Target namespace for rendered resources. Defaults to the CR's namespace (or `"default"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_namespace: Option<String>,

    /// Ordered values overlay file paths (e.g. `["values/local/cloud.yaml"]`).
    /// Later files override earlier files; inline `values` overrides all files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values_files: Vec<String>,

    /// Inline YAML/JSON values override applied last (highest precedence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<serde_json::Value>,

    /// Reconciliation period in seconds (default `300`).
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,

    /// Include chart `crds/` manifests in `helm template` output (default `true`).
    #[serde(default = "default_include_crds")]
    pub include_crds: bool,

    /// Optional base directory for resolving relative `chart` and `values_files` paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dir: Option<String>,
}

/// Observed status of a `HelmRelease`.
#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HelmReleaseStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    #[serde(default)]
    pub applied_resources: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reconciled_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// Classified chart reference: remote OCI registry or local/git filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChartSource {
    Oci(String),
    Local(PathBuf),
}

/// Generate the `HelmRelease` CRD with `spec.group` and `metadata.name` rewritten to `group`.
pub fn crd_for_group(group: &str) -> CustomResourceDefinition {
    let mut crd = HelmRelease::crd();
    crd.spec.group = group.to_string();
    crd.metadata.name = Some(format!("{}.{}", crd.spec.names.plural, group));
    crd
}

/// Classify a chart reference as OCI (`oci://...`) or local/git path.
pub fn classify_chart(chart: &str, base_dir: Option<&Path>) -> Result<ChartSource> {
    let trimmed = chart.trim();
    if trimmed.is_empty() {
        return Err(OperatorError::Config("HelmRelease.spec.chart must not be empty".into()));
    }
    if trimmed.starts_with("oci://") {
        let rest = &trimmed["oci://".len()..];
        if rest.is_empty() || !rest.contains('/') {
            return Err(OperatorError::Config(format!(
                "invalid OCI chart reference: {trimmed}"
            )));
        }
        return Ok(ChartSource::Oci(trimmed.to_string()));
    }
    let path = Path::new(trimmed);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = base_dir {
        base.join(path)
    } else {
        path.to_path_buf()
    };
    Ok(ChartSource::Local(resolved))
}

/// Validate an optional semver chart version pin (accepts `1.2.3` or `v1.2.3`).
pub fn validate_semver_pin(version: &str) -> Result<String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Err(OperatorError::Config("HelmRelease.spec.version must not be empty".into()));
    }
    let normalized = trimmed.strip_prefix('v').unwrap_or(trimmed);
    semver::Version::parse(normalized).map_err(|e| {
        OperatorError::Config(format!("invalid semver chart version '{trimmed}': {e}"))
    })?;
    Ok(trimmed.to_string())
}

/// Resolve the effective Helm release name from `spec.releaseName` or `metadata.name`.
pub fn resolve_release_name(cr: &HelmRelease) -> Result<String> {
    if let Some(name) = cr.spec.release_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(name.to_string());
    }
    cr.metadata
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            OperatorError::Config("HelmRelease requires spec.releaseName or metadata.name".into())
        })
}

/// Resolve the target namespace from `spec.targetNamespace`, `metadata.namespace`, or `"default"`.
pub fn resolve_target_namespace(cr: &HelmRelease) -> String {
    cr.spec
        .target_namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cr.metadata
                .namespace
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("default")
        .to_string()
}

/// Effective reconciliation interval in seconds (clamped to a minimum of 10s).
pub fn effective_interval_secs(spec: &HelmReleaseSpec) -> u64 {
    if spec.interval_secs == 0 {
        DEFAULT_INTERVAL_SECS
    } else {
        spec.interval_secs.max(10)
    }
}

/// Resolve a relative values file path against `base_dir` (if any).
pub fn resolve_values_file(path: &str, base_dir: Option<&Path>) -> Result<PathBuf> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(OperatorError::Config("valuesFiles entry must not be empty".into()));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else if let Some(base) = base_dir {
        Ok(base.join(p))
    } else {
        Ok(p.to_path_buf())
    }
}

/// Build the exact `helm` argument vector for `helm template`.
///
/// Order of precedence matches Helm semantics:
/// 1. Chart defaults (`values.yaml`)
/// 2. Each file in `spec.valuesFiles` in declared order (`-f <path>`)
/// 3. Optional materialized inline `spec.values` file (`-f <inline>`) last
pub fn build_helm_template_args(
    cr: &HelmRelease,
    base_dir: Option<&Path>,
    inline_values_file: Option<&Path>,
) -> Result<Vec<String>> {
    let effective_base: Option<PathBuf> = base_dir
        .map(Path::to_path_buf)
        .or_else(|| cr.spec.source_dir.as_deref().map(PathBuf::from));
    let base_ref = effective_base.as_deref();

    let release_name = resolve_release_name(cr)?;
    let namespace = resolve_target_namespace(cr);
    let chart_arg = match classify_chart(&cr.spec.chart, base_ref)? {
        ChartSource::Oci(uri) => uri,
        ChartSource::Local(path) => path.to_string_lossy().into_owned(),
    };

    let mut args = vec![
        "template".to_string(),
        release_name,
        chart_arg,
        "--namespace".to_string(),
        namespace,
    ];

    if let Some(ver) = cr.spec.version.as_deref().filter(|s| !s.trim().is_empty()) {
        let valid = validate_semver_pin(ver)?;
        args.push("--version".to_string());
        args.push(valid);
    }

    if cr.spec.include_crds {
        args.push("--include-crds".to_string());
    }

    for vf in &cr.spec.values_files {
        let resolved = resolve_values_file(vf, base_ref)?;
        args.push("-f".to_string());
        args.push(resolved.to_string_lossy().into_owned());
    }

    if let Some(inline) = inline_values_file {
        args.push("-f".to_string());
        args.push(inline.to_string_lossy().into_owned());
    }

    Ok(args)
}

/// Compute a deterministic SHA-256 hex digest of a rendered YAML manifest stream.
pub fn manifest_digest(yaml_stream: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(yaml_stream.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Split a multi-document YAML stream from `helm template` into validated,
/// apply-ordered `DynamicObject`s.
///
/// - Skips blank and comment-only documents (common with conditional Helm templates).
/// - Unfolds Kubernetes `List` documents into their inner items.
/// - Orders objects so dependencies apply first (Namespaces/CRDs → RBAC/Config → Services → Workloads).
pub fn split_manifests(yaml_stream: &str) -> Result<Vec<DynamicObject>> {
    use serde::Deserialize as _;

    let mut objects = Vec::new();
    for doc in serde_yaml::Deserializer::from_str(yaml_stream) {
        let val = serde_json::Value::deserialize(doc).map_err(|e| {
            OperatorError::Reconcile(format!("invalid YAML document in rendered chart: {e}"))
        })?;
        if val.is_null() {
            continue;
        }
        collect_dynamic_objects(val, &mut objects)?;
    }

    // Stable sort by apply priority so relative order within a tier is preserved.
    objects.sort_by_key(apply_priority);
    Ok(objects)
}

fn collect_dynamic_objects(val: serde_json::Value, out: &mut Vec<DynamicObject>) -> Result<()> {
    let Some(map) = val.as_object() else {
        return Err(OperatorError::Reconcile(
            "rendered manifest document must be a YAML mapping".into(),
        ));
    };
    if map.is_empty() {
        return Ok(());
    }
    if map.get("kind").and_then(|v| v.as_str()) == Some("List") {
        if let Some(items) = map.get("items").and_then(|v| v.as_array()) {
            for item in items {
                if !item.is_null() {
                    collect_dynamic_objects(item.clone(), out)?;
                }
            }
        }
        return Ok(());
    }

    let obj: DynamicObject = serde_json::from_value(val)?;
    let types = obj.types.as_ref().ok_or_else(|| {
        OperatorError::Reconcile("rendered manifest missing apiVersion/kind".into())
    })?;
    if types.api_version.trim().is_empty() || types.kind.trim().is_empty() {
        return Err(OperatorError::Reconcile(
            "rendered manifest has empty apiVersion or kind".into(),
        ));
    }
    if obj
        .metadata
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return Err(OperatorError::Reconcile(format!(
            "rendered {} manifest missing metadata.name",
            types.kind
        )));
    }
    out.push(obj);
    Ok(())
}

/// Apply ordering tier: foundation resources first, workloads after config/services.
fn apply_priority(obj: &DynamicObject) -> u8 {
    let kind = obj
        .types
        .as_ref()
        .map(|t| t.kind.as_str())
        .unwrap_or_default();
    match kind {
        "Namespace" => 0,
        "CustomResourceDefinition" => 1,
        "ServiceAccount" | "ClusterRole" | "Role" | "ClusterRoleBinding" | "RoleBinding" => 2,
        "ConfigMap" | "Secret" | "PersistentVolume" | "PersistentVolumeClaim" => 3,
        "Service" => 4,
        "Deployment" | "StatefulSet" | "DaemonSet" | "Job" | "CronJob" => 5,
        "Ingress" | "NetworkPolicy" | "HorizontalPodAutoscaler" | "PodDisruptionBudget" => 6,
        _ => 7,
    }
}

/// Extract the `GroupVersionKind` and `ApiResource` needed to construct a dynamic kube `Api`.
pub fn api_resource_for_object(obj: &DynamicObject) -> Result<(GroupVersionKind, ApiResource)> {
    let types = obj.types.as_ref().ok_or_else(|| {
        OperatorError::Reconcile("DynamicObject missing TypeMeta (apiVersion/kind)".into())
    })?;
    let (group, version) = match types.api_version.split_once('/') {
        Some((g, v)) => (g.to_string(), v.to_string()),
        None => (String::new(), types.api_version.clone()),
    };
    let gvk = GroupVersionKind::gvk(&group, &version, &types.kind);
    let ar = ApiResource::from_gvk(&gvk);
    Ok((gvk, ar))
}

/// True for well-known cluster-scoped Kubernetes Kinds that must use `Api::all_with`.
pub fn is_cluster_scoped(gvk: &GroupVersionKind) -> bool {
    matches!(
        gvk.kind.as_str(),
        "Namespace"
            | "CustomResourceDefinition"
            | "ClusterRole"
            | "ClusterRoleBinding"
            | "PersistentVolume"
            | "StorageClass"
            | "PriorityClass"
            | "IngressClass"
            | "ClusterIssuer"
            | "ValidatingWebhookConfiguration"
            | "MutatingWebhookConfiguration"
            | "Node"
    )
}

/// Render a `HelmRelease` via `helm template`, materializing inline `spec.values`
/// to a temporary file when present.
pub async fn render_chart(cr: &HelmRelease, base_dir: Option<&Path>) -> Result<String> {
    let mut temp_values: Option<PathBuf> = None;
    if let Some(ref inline_values) = cr.spec.values {
        let yaml = serde_yaml::to_string(inline_values).map_err(|e| {
            OperatorError::Config(format!("failed to serialize inline spec.values: {e}"))
        })?;
        let name = resolve_release_name(cr)?;
        let path = std::env::temp_dir().join(format!(
            "hanzo-helm-values-{}-{}.yaml",
            name,
            std::process::id()
        ));
        tokio::fs::write(&path, yaml)
            .await
            .map_err(|e| OperatorError::Reconcile(format!("write inline values file: {e}")))?;
        temp_values = Some(path);
    }

    let args = build_helm_template_args(cr, base_dir, temp_values.as_deref())?;
    let output = tokio::process::Command::new("helm")
        .args(&args)
        .output()
        .await;

    if let Some(path) = temp_values {
        let _ = tokio::fs::remove_file(path).await;
    }

    let output = output.map_err(|e| {
        OperatorError::Reconcile(format!("failed to execute helm template: {e}"))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(OperatorError::Reconcile(format!(
            "helm template failed (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Server-Side Apply every rendered `DynamicObject` using `kube::api::Patch::Apply`.
pub async fn apply_rendered_manifests(
    client: &Client,
    default_namespace: &str,
    objects: &[DynamicObject],
    field_manager: &str,
) -> Result<usize> {
    let pp = PatchParams::apply(field_manager).force();
    let mut applied = 0usize;

    for obj in objects {
        let (gvk, ar) = api_resource_for_object(obj)?;
        let name = obj.metadata.name.as_deref().ok_or_else(|| {
            OperatorError::Reconcile(format!("{} missing metadata.name", gvk.kind))
        })?;

        if is_cluster_scoped(&gvk) {
            let api: Api<DynamicObject> = Api::all_with(client.clone(), &ar);
            api.patch(name, &pp, &Patch::Apply(obj)).await?;
        } else {
            let ns = obj
                .metadata
                .namespace
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(default_namespace);
            let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &ar);
            api.patch(name, &pp, &Patch::Apply(obj)).await?;
        }
        applied += 1;
    }

    Ok(applied)
}

/// Reconcile one `HelmRelease`: render chart, split & order manifests, Server-Side Apply,
/// and return the resulting `HelmReleaseStatus`.
pub async fn reconcile_helm_release(
    client: &Client,
    cr: &HelmRelease,
    base_dir: Option<&Path>,
) -> Result<HelmReleaseStatus> {
    let default_ns = resolve_target_namespace(cr);
    let rendered = render_chart(cr, base_dir).await?;
    let digest = manifest_digest(&rendered);
    let objects = split_manifests(&rendered)?;
    let count =
        apply_rendered_manifests(client, &default_ns, &objects, HELM_FIELD_MANAGER).await?;

    Ok(HelmReleaseStatus {
        phase: Some(Phase::Running),
        applied_resources: count as u32,
        last_applied_digest: Some(digest),
        last_reconciled_at: Some(jiff::Timestamp::now().to_string()),
        last_error: None,
        observed_generation: cr.metadata.generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn sample_release(chart: &str, version: Option<&str>) -> HelmRelease {
        HelmRelease {
            metadata: ObjectMeta {
                name: Some("cloud".into()),
                namespace: Some("hanzo".into()),
                generation: Some(3),
                ..Default::default()
            },
            spec: HelmReleaseSpec {
                chart: chart.into(),
                version: version.map(str::to_string),
                release_name: None,
                target_namespace: None,
                values_files: vec![
                    "values/base.yaml".into(),
                    "values/local/cloud.yaml".into(),
                ],
                values: Some(serde_json::json!({
                    "replicaCount": 2,
                    "image": { "tag": "v1.2.3" }
                })),
                interval_secs: DEFAULT_INTERVAL_SECS,
                include_crds: true,
                source_dir: None,
            },
            status: None,
        }
    }

    #[test]
    fn helm_release_crd_schema_exposes_all_spec_fields() {
        let crd = crd_for_group("hanzo.ai");
        assert_eq!(crd.metadata.name.as_deref(), Some("helmreleases.hanzo.ai"));
        assert_eq!(crd.spec.names.kind, "HelmRelease");
        assert_eq!(crd.spec.names.plural, "helmreleases");
        let schema = serde_json::to_string(&crd.spec.versions[0].schema).unwrap();
        for field in [
            "chart",
            "version",
            "releaseName",
            "targetNamespace",
            "valuesFiles",
            "values",
            "intervalSecs",
            "includeCrds",
        ] {
            assert!(
                schema.contains(field),
                "HelmRelease CRD schema missing spec.{field}"
            );
        }

        let lux_crd = crd_for_group("lux.cloud");
        assert_eq!(lux_crd.spec.group, "lux.cloud");
        assert_eq!(
            lux_crd.metadata.name.as_deref(),
            Some("helmreleases.lux.cloud")
        );
    }

    #[test]
    fn classify_chart_distinguishes_oci_and_local_paths() {
        assert_eq!(
            classify_chart("oci://oci.hanzo.ai/charts/app", None).unwrap(),
            ChartSource::Oci("oci://oci.hanzo.ai/charts/app".into())
        );
        assert_eq!(
            classify_chart("charts/app", Some(Path::new("/srv/universe"))).unwrap(),
            ChartSource::Local(PathBuf::from("/srv/universe/charts/app"))
        );
        assert!(classify_chart("", None).is_err());
        assert!(classify_chart("oci://onlyhost", None).is_err());
    }

    #[test]
    fn build_helm_template_args_for_oci_chart_with_values_and_inline_override() {
        let cr = sample_release("oci://oci.hanzo.ai/charts/app", Some("1.4.2"));
        let args = build_helm_template_args(
            &cr,
            Some(Path::new("/opt/universe")),
            Some(Path::new("/tmp/inline.yaml")),
        )
        .unwrap();

        assert_eq!(
            args,
            vec![
                "template",
                "cloud",
                "oci://oci.hanzo.ai/charts/app",
                "--namespace",
                "hanzo",
                "--version",
                "1.4.2",
                "--include-crds",
                "-f",
                "/opt/universe/values/base.yaml",
                "-f",
                "/opt/universe/values/local/cloud.yaml",
                "-f",
                "/tmp/inline.yaml",
            ]
        );
    }

    #[test]
    fn build_helm_template_args_respects_explicit_release_name_and_local_chart() {
        let mut cr = sample_release("charts/app", None);
        cr.spec.release_name = Some("hanzo-cloud".into());
        cr.spec.target_namespace = Some("production".into());
        cr.spec.include_crds = false;
        cr.spec.values_files = vec!["values/local/cloud.yaml".into()];

        let args = build_helm_template_args(&cr, Some(Path::new("/repo")), None).unwrap();
        assert_eq!(
            args,
            vec![
                "template",
                "hanzo-cloud",
                "/repo/charts/app",
                "--namespace",
                "production",
                "-f",
                "/repo/values/local/cloud.yaml",
            ]
        );
    }

    #[test]
    fn build_helm_template_args_rejects_invalid_semver_version() {
        let cr = sample_release("oci://oci.hanzo.ai/charts/app", Some("not-a-semver"));
        let err = build_helm_template_args(&cr, None, None).unwrap_err();
        assert!(
            err.to_string().contains("invalid semver"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn split_manifests_skips_blanks_unfolds_lists_and_orders_dependencies_first() {
        let stream = r#"
---
# Source: app/templates/empty.yaml
# Comment-only conditional template
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: cloud-api
  namespace: hanzo
spec:
  replicas: 1
---
apiVersion: v1
kind: List
items:
  - apiVersion: v1
    kind: Service
    metadata:
      name: cloud-api
      namespace: hanzo
  - apiVersion: v1
    kind: ConfigMap
    metadata:
      name: cloud-config
      namespace: hanzo
---
apiVersion: v1
kind: Namespace
metadata:
  name: hanzo
---
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: apps.hanzo.ai
"#;

        let objs = split_manifests(stream).unwrap();
        let kinds: Vec<&str> = objs
            .iter()
            .map(|o| o.types.as_ref().unwrap().kind.as_str())
            .collect();
        assert_eq!(
            kinds,
            vec![
                "Namespace",
                "CustomResourceDefinition",
                "ConfigMap",
                "Service",
                "Deployment",
            ]
        );

        // Scope & GVK classification check.
        let (ns_gvk, ns_ar) = api_resource_for_object(&objs[0]).unwrap();
        assert!(is_cluster_scoped(&ns_gvk));
        assert_eq!(ns_ar.plural, "namespaces");

        let (dep_gvk, dep_ar) = api_resource_for_object(&objs[4]).unwrap();
        assert!(!is_cluster_scoped(&dep_gvk));
        assert_eq!(dep_gvk.group, "apps");
        assert_eq!(dep_ar.plural, "deployments");
    }

    #[test]
    fn split_manifests_rejects_object_without_metadata_name() {
        let bad = r#"
apiVersion: v1
kind: ConfigMap
metadata: {}
"#;
        let err = split_manifests(bad).unwrap_err();
        assert!(err.to_string().contains("missing metadata.name"));
    }

    #[test]
    fn manifest_digest_is_stable_sha256_hex() {
        let a = manifest_digest("kind: Namespace\nmetadata:\n  name: hanzo\n");
        let b = manifest_digest("kind: Namespace\nmetadata:\n  name: hanzo\n");
        let c = manifest_digest("kind: Namespace\nmetadata:\n  name: zoo\n");
        assert_eq!(a.len(), 64);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn default_interval_and_clamp_behavior() {
        let spec: HelmReleaseSpec = serde_json::from_value(serde_json::json!({
            "chart": "oci://oci.hanzo.ai/charts/app"
        }))
        .unwrap();
        assert_eq!(spec.interval_secs, 300);
        assert_eq!(effective_interval_secs(&spec), 300);
        assert!(spec.include_crds);

        let mut fast = spec.clone();
        fast.interval_secs = 2;
        assert_eq!(effective_interval_secs(&fast), 10);
    }
}
