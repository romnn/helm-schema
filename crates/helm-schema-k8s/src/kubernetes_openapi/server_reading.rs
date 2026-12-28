//! Reads a published Kubernetes schema the way the API server reads an object.
//!
//! Upstream publishes every release in several flavours. They declare the same fields and differ
//! in how far they spell out two rules of the server:
//!
//! - null is the empty value of a place's type and leaves a field unset, so every place but a
//!   required property admits it;
//! - strict field validation, which Helm asks for, refuses a field its type does not declare.
//!
//! Only `-standalone-strict` spells out both. Reading every document by them makes a version
//! name a Kubernetes release, whichever flavour's directory holds the document.
//!
//! For verified Kubernetes releases (`1.28` through `1.35`), selected required properties whose
//! decoded zero is unconditionally accepted or filled by server defaults are relaxed before
//! nullability is decided.
//!
//! No flavour gets the first rule right for an int-or-string or a quantity: null matches both
//! alternatives of the `oneOf` or neither, so every place refuses it. The server decodes null
//! there as zero (`Quantity.UnmarshalJSON`, `IntOrString.UnmarshalJSON`) or, behind a pointer, as
//! a field nobody set. Zero is what a required port and the size of a volume or a claim
//! cannot be.

use std::collections::BTreeSet;

use serde_json::{Value, json};

const DEFINITIONS_PREFIX: &str = "#/definitions/";

/// Ends the name of the copy of a definition that a required property refers to.
///
/// A definition admits null, because most places that refer to it do; the copy does not.
const REQUIRED_DEFINITION_SUFFIX: &str = "@required";

/// The types that need a size in an object of their own.
const SIZED_DEFINITIONS: [&str; 2] = [
    "io.k8s.api.core.v1.PersistentVolumeClaimSpec",
    "io.k8s.api.core.v1.PersistentVolumeSpec",
];

/// Ends the name of the copy of such a definition that asks for the size.
const SIZED_DEFINITION_SUFFIX: &str = "@sized";

const METADATA: &str = "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta";
const SERVICE_SUFFIX: &str = "@service";

/// Reads a resource schema or a release’s `_definitions.json`.
pub(crate) fn read_as_api_server(mut document: Value, target: Option<(u32, u32)>) -> Value {
    // From 1.34, RelaxedServiceNameValidation can allow a leading digit.
    // The target version alone proves only what both settings require.
    let service_pattern = match target {
        Some((1, 28..=33)) => Some("^([a-z]([-a-z0-9]*[a-z0-9])?)?$"),
        Some((1, 34..=35)) => Some("^([a-z0-9]([-a-z0-9]*[a-z0-9])?)?$"),
        _ => None,
    };
    require_sizes(&mut document);
    let mut required = BTreeSet::new();
    read_subschemas(&mut document, &mut required, service_pattern, target, None);
    if let Some(Value::Object(definitions)) = document.get_mut("definitions") {
        if let Some(pattern) = service_pattern
            && let Some(mut metadata) = definitions.get(METADATA).cloned()
        {
            constrain_service_name(&mut metadata, pattern);
            definitions.insert(format!("{METADATA}{SERVICE_SUFFIX}"), metadata);
        }
        for (name, definition) in &mut *definitions {
            read_subschemas(
                definition,
                &mut required,
                service_pattern,
                target,
                definition_type(name),
            );
        }
        let mut copies = Vec::new();
        for name in required {
            if let Some(definition) = definitions.get(&name) {
                copies.push((
                    format!("{name}{REQUIRED_DEFINITION_SUFFIX}"),
                    definition.clone(),
                ));
            }
        }
        for definition in definitions.values_mut() {
            admit_null(definition);
        }
        definitions.extend(copies);
    }
    document
}

/// A generated name can start from an empty name and a separate generated prefix.
fn constrain_service_name(metadata: &mut Value, pattern: &str) {
    if let Some(Value::Object(name)) = metadata.pointer_mut("/properties/name") {
        name.entry("pattern").or_insert(json!(pattern));
        name.entry("maxLength").or_insert(json!(63));
    }
}

/// A Service can occur inline or in a definition. Only its own metadata
/// uses the constrained copy of the definition shared by many kinds.
fn service_name(resource: &mut Value, pattern: &str) {
    let Some(identity) = resource.get("x-kubernetes-group-version-kind") else {
        return;
    };
    if identity != &json!([{"group": "", "version": "v1", "kind": "Service"}]) {
        return;
    }
    let Some(metadata) = resource.pointer_mut("/properties/metadata") else {
        return;
    };
    if let Some(Value::String(reference)) = metadata.get_mut("$ref")
        && reference
            .rsplit_once(DEFINITIONS_PREFIX)
            .is_some_and(|(_, name)| name == METADATA)
    {
        reference.push_str(SERVICE_SUFFIX);
    } else {
        constrain_service_name(metadata, pattern);
    }
}

/// Strips the built-in Kubernetes package prefix from a catalog definition name.
fn definition_type(name: &str) -> Option<&str> {
    name.strip_prefix("io.k8s.api.")
        .or_else(|| name.strip_prefix("io.k8s.apiextensions-apiserver.pkg.apis."))
}

/// Identifies a built-in resource declaration in an inline schema so the same walk can follow
/// its fields to types with an accepted zero or server default.
fn resource_type(document: &Value) -> Option<&'static str> {
    let [gvk] = document
        .get("x-kubernetes-group-version-kind")?
        .as_array()?
        .as_slice()
    else {
        return None;
    };
    if gvk.get("version")? != "v1" {
        return None;
    }
    Some(
        match (gvk.get("group")?.as_str()?, gvk.get("kind")?.as_str()?) {
            ("", "Pod") => "core.v1.Pod",
            ("", "PodTemplate") => "core.v1.PodTemplate",
            ("", "ReplicationController") => "core.v1.ReplicationController",
            ("", "LimitRange") => "core.v1.LimitRange",
            ("", "PersistentVolume") => "core.v1.PersistentVolume",
            ("apps", "Deployment") => "apps.v1.Deployment",
            ("apps", "DaemonSet") => "apps.v1.DaemonSet",
            ("apps", "ReplicaSet") => "apps.v1.ReplicaSet",
            ("apps", "StatefulSet") => "apps.v1.StatefulSet",
            ("apps", "ControllerRevision") => "apps.v1.ControllerRevision",
            ("batch", "Job") => "batch.v1.Job",
            ("batch", "CronJob") => "batch.v1.CronJob",
            ("discovery.k8s.io", "EndpointSlice") => "discovery.v1.EndpointSlice",
            ("networking.k8s.io", "NetworkPolicy") => "networking.v1.NetworkPolicy",
            ("rbac.authorization.k8s.io", "RoleBinding") => "rbac.v1.RoleBinding",
            ("rbac.authorization.k8s.io", "ClusterRoleBinding") => "rbac.v1.ClusterRoleBinding",
            ("storage.k8s.io", "CSIDriver") => "storage.v1.CSIDriver",
            ("storage.k8s.io", "CSINode") => "storage.v1.CSINode",
            ("storage.k8s.io", "VolumeAttachment") => "storage.v1.VolumeAttachment",
            ("apiextensions.k8s.io", "CustomResourceDefinition") => {
                "apiextensions.v1.CustomResourceDefinition"
            }
            _ => return None,
        },
    )
}

/// Maps a known enclosing type and property name to the child type, or element type for a list.
fn field_type(owner: &str, field: &str) -> Option<&'static str> {
    Some(match (owner, field) {
        ("core.v1.Pod" | "core.v1.PodTemplateSpec", "spec") => "core.v1.PodSpec",
        ("core.v1.ReplicationController", "spec") => "core.v1.ReplicationControllerSpec",
        ("core.v1.LimitRange", "spec") => "core.v1.LimitRangeSpec",
        ("core.v1.PersistentVolume", "spec")
        | ("storage.v1.VolumeAttachmentSource", "inlineVolumeSpec") => {
            "core.v1.PersistentVolumeSpec"
        }
        ("core.v1.PersistentVolumeSpec", "iscsi") => "core.v1.ISCSIPersistentVolumeSource",
        ("core.v1.PersistentVolumeSpec", "scaleIO") => "core.v1.ScaleIOPersistentVolumeSource",
        ("apps.v1.Deployment", "spec") => "apps.v1.DeploymentSpec",
        ("apps.v1.DaemonSet", "spec") => "apps.v1.DaemonSetSpec",
        ("apps.v1.ReplicaSet", "spec") => "apps.v1.ReplicaSetSpec",
        ("apps.v1.StatefulSet", "spec") => "apps.v1.StatefulSetSpec",
        ("batch.v1.CronJob", "spec") => "batch.v1.CronJobSpec",
        ("batch.v1.CronJobSpec", "jobTemplate") => "batch.v1.JobTemplateSpec",
        ("batch.v1.Job" | "batch.v1.JobTemplateSpec", "spec") => "batch.v1.JobSpec",
        ("batch.v1.JobSpec", "podFailurePolicy") => "batch.v1.PodFailurePolicy",
        (
            "core.v1.PodTemplate"
            | "core.v1.ReplicationControllerSpec"
            | "apps.v1.DeploymentSpec"
            | "apps.v1.DaemonSetSpec"
            | "apps.v1.ReplicaSetSpec"
            | "apps.v1.StatefulSetSpec"
            | "batch.v1.JobSpec",
            "template",
        ) => "core.v1.PodTemplateSpec",
        ("core.v1.PodSpec", "securityContext") => "core.v1.PodSecurityContext",
        ("core.v1.PodSecurityContext", "sysctls") => "core.v1.Sysctl",
        ("core.v1.PodSpec", "volumes") => "core.v1.Volume",
        ("core.v1.Volume", "iscsi") => "core.v1.ISCSIVolumeSource",
        ("core.v1.Volume", "scaleIO") => "core.v1.ScaleIOVolumeSource",
        ("core.v1.PodSpec", "affinity") => "core.v1.Affinity",
        ("core.v1.Affinity", "nodeAffinity") => "core.v1.NodeAffinity",
        ("core.v1.NodeAffinity", "preferredDuringSchedulingIgnoredDuringExecution") => {
            "core.v1.PreferredSchedulingTerm"
        }
        ("core.v1.PodSpec", "containers" | "initContainers") => "core.v1.Container",
        ("core.v1.PodSpec", "ephemeralContainers") => "core.v1.EphemeralContainer",
        (
            "core.v1.Container" | "core.v1.EphemeralContainer",
            "livenessProbe" | "readinessProbe" | "startupProbe",
        ) => "core.v1.Probe",
        ("core.v1.Container" | "core.v1.EphemeralContainer", "lifecycle") => "core.v1.Lifecycle",
        ("core.v1.Lifecycle", "preStop" | "postStart") => "core.v1.LifecycleHandler",
        ("core.v1.Probe" | "core.v1.LifecycleHandler", "httpGet") => "core.v1.HTTPGetAction",
        ("core.v1.HTTPGetAction", "httpHeaders") => "core.v1.HTTPHeader",
        ("networking.v1.NetworkPolicy", "spec") => "networking.v1.NetworkPolicySpec",
        ("rbac.v1.RoleBinding" | "rbac.v1.ClusterRoleBinding", "roleRef") => "rbac.v1.RoleRef",
        ("storage.v1.CSINode", "spec") => "storage.v1.CSINodeSpec",
        ("storage.v1.VolumeAttachment", "spec") => "storage.v1.VolumeAttachmentSpec",
        ("storage.v1.VolumeAttachmentSpec", "source") => "storage.v1.VolumeAttachmentSource",
        ("apiextensions.v1.CustomResourceDefinition", "spec") => {
            "apiextensions.v1.CustomResourceDefinitionSpec"
        }
        ("apiextensions.v1.CustomResourceDefinitionSpec", "versions") => {
            "apiextensions.v1.CustomResourceDefinitionVersion"
        }
        _ => return None,
    })
}

/// Returns the required property whose zero value Kubernetes 1.28 through 1.35 unconditionally
/// accepts or fills by defaulting whenever the enclosing object is otherwise valid.
fn valid_zero_field(owner: &str, target: Option<(u32, u32)>) -> Option<&'static str> {
    if !matches!(target, Some((1, 28..=35))) {
        return None;
    }
    Some(match owner {
        "core.v1.HTTPHeader" | "core.v1.Sysctl" => "value",
        "core.v1.ISCSIVolumeSource" | "core.v1.ISCSIPersistentVolumeSource" => "lun",
        "core.v1.ScaleIOVolumeSource" | "core.v1.ScaleIOPersistentVolumeSource" => "secretRef",
        "core.v1.PreferredSchedulingTerm" => "preference",
        "core.v1.LimitRangeSpec" => "limits",
        "apps.v1.StatefulSetSpec" => "serviceName",
        "apps.v1.ControllerRevision" => "revision",
        "batch.v1.PodFailurePolicy" => "rules",
        "discovery.v1.EndpointSlice" => "endpoints",
        "networking.v1.NetworkPolicySpec" => "podSelector",
        "rbac.v1.RoleRef" => "apiGroup",
        "storage.v1.CSIDriver" | "storage.v1.CSINode" => "spec",
        "storage.v1.CSINodeSpec" => "drivers",
        "apiextensions.v1.CustomResourceDefinitionVersion" => "served",
        _ => return None,
    })
}

/// Removes the presence requirement before nullability decides which references need a required
/// copy.
fn accept_valid_zero(
    schema: &mut serde_json::Map<String, Value>,
    owner: &str,
    target: Option<(u32, u32)>,
) {
    let Some(optional) = valid_zero_field(owner, target) else {
        return;
    };
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|name| name != optional);
        if required.is_empty() {
            schema.remove("required");
        }
    }
}

/// Asks a volume and a claim for a size, as `ValidatePersistentVolumeSpec` and
/// `ValidatePersistentVolumeClaimSpec` do. The server checks these two objects alone: the claim
/// template of a `StatefulSet` has the same type and may lack a size.
///
/// A document either spells the type out or refers to a definition, whose copy asks for the size.
fn require_sizes(document: &mut Value) {
    if let Some(spec) = document.pointer_mut("/properties/spec") {
        if let Some(Value::String(reference)) = spec.get_mut("$ref")
            && SIZED_DEFINITIONS
                .iter()
                .any(|name| reference.ends_with(name))
        {
            reference.push_str(SIZED_DEFINITION_SUFFIX);
        } else if spec.pointer("/properties/accessModes").is_some() {
            require_size(spec);
        }
    }
    for name in SIZED_DEFINITIONS {
        let Some(mut spec) = document.pointer(&format!("/definitions/{name}")).cloned() else {
            continue;
        };
        if let Some(resources) = spec.pointer_mut("/properties/resources")
            && let Some(name) = resources.get("$ref").and_then(Value::as_str)
            && let Some(definition) = document.pointer(name.trim_start_matches('#'))
        {
            *resources = definition.clone();
        }
        require_size(&mut spec);
        if let Some(Value::Object(definitions)) = document.get_mut("definitions") {
            definitions.insert(format!("{name}{SIZED_DEFINITION_SUFFIX}"), spec);
        }
    }
}

fn require_size(spec: &mut Value) {
    for sizes in ["/capacity", "/resources/properties/requests"] {
        if let Some(sizes) = spec.pointer_mut(&format!("/properties{sizes}"))
            && let Some(quantity) = sizes.get("additionalProperties").cloned()
        {
            sizes["properties"] = json!({ "storage": quantity });
            sizes["required"] = json!(["storage"]);
        }
    }
}

/// Applies the rules below `schema`, whose own place decides whether it admits null itself.
/// Collects into `required` the local definitions that required properties refer to.
///
/// These are all the keywords with subschemas that upstream writes.
fn read_subschemas(
    schema: &mut Value,
    required: &mut BTreeSet<String>,
    service_pattern: Option<&str>,
    target: Option<(u32, u32)>,
    owner: Option<&str>,
) {
    if let Some(pattern) = service_pattern {
        service_name(schema, pattern);
    }
    let owner = resource_type(schema).or(owner);
    let Value::Object(schema) = schema else {
        return;
    };
    if let Some(owner) = owner {
        accept_valid_zero(schema, owner, target);
    }
    let required_properties = schema.get("required").cloned().unwrap_or_default();
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for (name, property) in properties {
            read_subschemas(
                property,
                required,
                service_pattern,
                target,
                owner.and_then(|ty| field_type(ty, name)),
            );
            // Upstream gives an `enum` to `apiVersion` and `kind` alone, which name the type.
            if property.get("enum").is_some() {
                continue;
            }
            if required_properties
                .as_array()
                .is_some_and(|names| names.iter().any(|required| required == name))
            {
                require_definition(property, required);
            } else {
                admit_null(property);
            }
        }
        schema
            .entry("additionalProperties")
            .or_insert(Value::Bool(false));
    }
    for keyword in ["items", "additionalProperties"] {
        if let Some(member) = schema.get_mut(keyword) {
            read_subschemas(
                member,
                required,
                service_pattern,
                target,
                owner.filter(|_| keyword == "items"),
            );
            admit_null(member);
        }
    }
    if let Some(Value::Array(alternatives)) = schema.get_mut("oneOf") {
        for alternative in alternatives {
            refuse_null(alternative);
        }
    }
}

/// Lets null stand wherever `schema` stands, a schema that upstream publishes: alternatives are
/// the one keyword beside `type` that decides about null there.
pub(crate) fn admit_null(schema: &mut Value) {
    if schema.get("oneOf").is_some() {
        admit_null_beside(schema);
    } else if let Some(declared) = schema.get_mut("type")
        && declared.is_string()
    {
        *declared = json!([declared.take(), "null"]);
    }
}

/// Lets null stand beside `schema`, whatever it says. This moves `schema` down, so no reference
/// may point into it.
pub(crate) fn admit_null_beside(schema: &mut Value) {
    *schema = json!({ "anyOf": [schema.take(), { "type": "null" }] });
}

fn refuse_null(schema: &mut Value) {
    if let Some(declared) = schema.get_mut("type")
        && let Some([one, null]) = declared.as_array().map(Vec::as_slice)
        && null == "null"
    {
        *declared = one.clone();
    }
}

/// Points a required property that refers to a definition of its own document at the copy that
/// refuses null.
fn require_definition(property: &mut Value, required: &mut BTreeSet<String>) {
    if let Some(Value::String(reference)) = property.get_mut("$ref")
        && let Some(name) = reference.strip_prefix(DEFINITIONS_PREFIX)
    {
        required.insert(name.to_string());
        reference.push_str(REQUIRED_DEFINITION_SUFFIX);
    }
}

#[cfg(test)]
#[path = "tests/server_reading.rs"]
mod tests;
