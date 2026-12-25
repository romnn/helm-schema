use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ahash::AHashMap;
use serde::Deserialize;
use serde_json::Value;

use super::{MissingReference, Oracle, ReplayError, json, read};
use crate::helm::adjudication::{NOT_SERVED, OfflineKubernetesValidator};

pub(super) type ClassIndex = BTreeMap<String, Vec<String>>;

#[derive(Deserialize)]
pub(super) struct Census {
    documents: Vec<CensusDocument>,
}

#[derive(Deserialize)]
struct CensusDocument {
    document_path: PathBuf,
    document_field: Option<String>,
    class: String,
}

impl Census {
    pub(super) fn index(self, root: &Path) -> Result<ClassIndex, ReplayError> {
        let mut index: ClassIndex = BTreeMap::new();
        let mut resolver = PathResolver::new(root);
        for CensusDocument {
            document_path,
            document_field,
            class,
        } in self.documents
        {
            let path = resolver.resolve(root, &document_path)?;
            let source = match document_field {
                Some(field) => format!("{}#/{field}", path.display()),
                None => path.display().to_string(),
            };
            index.entry(source).or_default().push(class);
        }
        Ok(index)
    }
}

pub(super) struct Document {
    pub source: String,
    pub value: Arc<Value>,
    pub oracle: Oracle,
}

pub(super) struct Evidence {
    pub documents: Vec<Document>,
    pub unresolved_index_references: Vec<MissingReference>,
}

/// One immutable chart's evidence, memoized by exact file path within this replay only.
#[derive(Default)]
struct Reader {
    documents: BTreeMap<PathBuf, Arc<Value>>,
    statuses: BTreeMap<PathBuf, Option<bool>>,
    stale: BTreeMap<String, bool>,
}

impl Reader {
    fn document(&mut self, path: &Path) -> Result<Arc<Value>, ReplayError> {
        if let Some(value) = self.documents.get(path) {
            return Ok(Arc::clone(value));
        }
        let value = Arc::new(json(path)?);
        self.documents.insert(path.into(), Arc::clone(&value));
        Ok(value)
    }

    /// Whether a saved violation calls a kind unserved that the current oracle does not prove
    /// unserved. Saved violations end in `{api_version}/{kind} is not served …`.
    fn stale(&mut self, error: &Value, kubernetes: &OfflineKubernetesValidator) -> bool {
        let Some(resource) = error
            .as_str()
            .and_then(|error| error.strip_suffix(NOT_SERVED))
            .and_then(|head| head.strip_suffix(' '))
            .and_then(|head| head.rsplit(": ").next())
        else {
            return false;
        };
        if let Some(stale) = self.stale.get(resource) {
            return *stale;
        }
        let stale = resource
            .rsplit_once('/')
            .is_some_and(|(api_version, kind)| !kubernetes.proves_unserved(api_version, kind));
        self.stale.insert(resource.to_owned(), stale);
        stale
    }

    fn status(&mut self, path: &Path) -> Result<Option<bool>, ReplayError> {
        if let Some(outcome) = self.statuses.get(path) {
            return Ok(*outcome);
        }
        let outcome = status(path)?;
        self.statuses.insert(path.into(), outcome);
        Ok(outcome)
    }
}

fn optional_json(path: &Path) -> Result<Value, ReplayError> {
    match read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| ReplayError::Json {
            path: path.into(),
            source,
        }),
        Err(ReplayError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(Value::Null)
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn saved_document(
    root: &Path,
    path: &Path,
    field: Option<&str>,
) -> Result<Value, ReplayError> {
    let path = saved_path(root, root, path)?;
    let mut value: Value = json(&path)?;
    if let Some(field) = field {
        value
            .get_mut(field)
            .map(Value::take)
            .ok_or_else(|| ReplayError::Input(format!("missing {field} in {}", path.display())))
    } else {
        Ok(value)
    }
}

/// Caches canonicalized snapshot root and directory prefixes across path lookups within one replay.
struct PathResolver<'a> {
    root: &'a Path,
    canonical_root: Option<PathBuf>,
    canonical_dirs: AHashMap<PathBuf, PathBuf>,
}

impl<'a> PathResolver<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            canonical_root: None,
            canonical_dirs: AHashMap::new(),
        }
    }

    fn canonical_root(&mut self) -> Result<&Path, ReplayError> {
        if self.canonical_root.is_none() {
            self.canonical_root = Some(canonical(self.root)?);
        }
        self.canonical_root
            .as_deref()
            .ok_or_else(|| ReplayError::Input(self.root.display().to_string()))
    }

    fn canonical_dir(&mut self, dir: &Path) -> Result<PathBuf, ReplayError> {
        if let Some(cached) = self.canonical_dirs.get(dir) {
            return Ok(cached.clone());
        }
        let resolved = canonical(dir)?;
        self.canonical_dirs
            .insert(dir.to_path_buf(), resolved.clone());
        Ok(resolved)
    }

    fn resolve(&mut self, directory: &Path, path: &Path) -> Result<PathBuf, ReplayError> {
        // A path saved on Unix has a root but no drive, so Windows does not call it absolute.
        if !path.has_root() {
            // One document has one name, so the saved separators become the platform's.
            let resolved = directory.join(path.components().collect::<PathBuf>());
            let exists_and_symlink = match std::fs::symlink_metadata(&resolved) {
                Ok(meta) => Some(meta.file_type().is_symlink()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => resolved.exists().then_some(true),
            };
            if let Some(is_symlink) = exists_and_symlink {
                let normal_only = path
                    .components()
                    .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
                let canonical_resolved = if !is_symlink
                    && normal_only
                    && let (Some(parent), Some(file_name)) =
                        (resolved.parent(), resolved.file_name())
                {
                    self.canonical_dir(parent)?.join(file_name)
                } else {
                    canonical(&resolved)?
                };
                if !canonical_resolved.starts_with(self.canonical_root()?) {
                    return Err(ReplayError::Input(format!(
                        "saved evidence escapes snapshot: {}",
                        resolved.display()
                    )));
                }
            }
            return Ok(resolved);
        }
        let parts: Vec<_> = path.components().collect();
        if let Some(index) = parts.iter().position(|part| part.as_os_str() == "cases") {
            return Ok(self
                .root
                .join(parts.iter().skip(index).collect::<PathBuf>()));
        }
        // Preserved verdicts can still name their old checkout's target/evidence root.
        // The owning probe and adjudication directory names retain the portable suffix.
        for ancestor in directory
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(self.root))
        {
            let Some(name) = ancestor.file_name() else {
                continue;
            };
            if let Some(index) = parts.iter().rposition(|part| part.as_os_str() == name) {
                let rebased = ancestor.join(parts.iter().skip(index + 1).collect::<PathBuf>());
                if rebased.exists() {
                    return Ok(rebased);
                }
            }
        }
        if let Some(index) = parts
            .iter()
            .position(|part| part.as_os_str() == "helm-schema")
        {
            let cases = self.root.join("cases");
            for ancestor in directory.ancestors() {
                if ancestor.parent() == Some(cases.as_path()) {
                    let rebased = ancestor.join(parts.iter().skip(index + 1).collect::<PathBuf>());
                    if rebased.exists() {
                        return Ok(rebased);
                    }
                }
            }
        }
        Err(ReplayError::Input(format!(
            "cannot locate saved evidence {} from {}",
            path.display(),
            directory.display()
        )))
    }
}

fn canonical(path: &Path) -> Result<PathBuf, ReplayError> {
    path.canonicalize().map_err(|source| ReplayError::Io {
        path: path.into(),
        source,
    })
}

fn saved_path(root: &Path, directory: &Path, path: &Path) -> Result<PathBuf, ReplayError> {
    PathResolver::new(root).resolve(directory, path)
}

fn files(directory: &Path, found: &mut BTreeSet<PathBuf>) -> Result<(), ReplayError> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(directory).map_err(|source| ReplayError::Io {
        path: directory.into(),
        source,
    })? {
        let entry = entry.map_err(|source| ReplayError::Io {
            path: directory.into(),
            source,
        })?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|source| ReplayError::Io {
            path: path.clone(),
            source,
        })?;
        if kind.is_dir() {
            // Preserved charts and inputs are render inputs, not saved acceptance documents.
            if entry.file_name() != "charts" && entry.file_name() != "inputs" {
                files(&path, found)?;
            }
        } else if kind.is_file()
            && matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("coalesced.json" | "schema-verdicts.json")
            )
        {
            found.insert(
                path.parent()
                    .ok_or_else(|| ReplayError::Input(path.display().to_string()))?
                    .into(),
            );
        }
    }
    Ok(())
}

pub(super) fn documents(
    root: &Path,
    chart: &str,
    kubernetes: &OfflineKubernetesValidator,
) -> Result<Evidence, ReplayError> {
    let mut directories = BTreeSet::new();
    files(
        &root.join("cases").join(format!("chart-{chart}")),
        &mut directories,
    )?;
    let mut resolver = PathResolver::new(root);
    let mut missing = BTreeSet::new();
    let indexed = rejection_index(root, chart, &mut directories, &mut missing, &mut resolver)?;
    let mut result = BTreeMap::new();
    let mut evidence_reader = Reader::default();
    for directory in directories {
        let verdict_path = directory.join("schema-verdicts.json");
        let verdict = optional_json(&verdict_path)?;
        let oracle = oracle(
            &mut resolver,
            &directory,
            &verdict,
            indexed.get(&directory).map(String::as_str),
            &mut evidence_reader,
            kubernetes,
        )?;
        let path = directory.join("coalesced.json");
        let has_coalesced = evidence_reader.documents.contains_key(&path) || path.exists();
        if has_coalesced {
            insert(
                &mut result,
                Document {
                    source: path.display().to_string(),
                    value: evidence_reader.document(&path)?,
                    oracle,
                },
            )?;
        }
        if let Some(value) = verdict.get("document") {
            let source = format!("{}#/document", verdict_path.display());
            insert(
                &mut result,
                Document {
                    source,
                    value: Arc::new(value.clone()),
                    oracle,
                },
            )?;
        }
        if !has_coalesced && verdict.get("document").is_none() {
            return Err(ReplayError::Input(format!(
                "saved probe has no document: {}",
                directory.display()
            )));
        }
        for control in verdict
            .get("controls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let render = control
                .get("render_evidence")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ReplayError::Input(format!(
                        "control has no render evidence: {}",
                        verdict_path.display()
                    ))
                })?;
            let path = resolver
                .resolve(&directory, Path::new(render))?
                .join("coalesced.json");
            let value = evidence_reader.document(&path)?;
            if control.get("render_success").and_then(Value::as_bool) == Some(true)
                && control.get("schema_free_lint").and_then(Value::as_str) == Some("Pass")
            {
                let source = path.display().to_string();
                insert(
                    &mut result,
                    Document {
                        source,
                        value,
                        oracle: Oracle::Valid,
                    },
                )?;
            }
        }
    }
    Ok(Evidence {
        documents: result.into_values().collect(),
        unresolved_index_references: missing.into_iter().collect(),
    })
}

fn rejection_index(
    root: &Path,
    chart: &str,
    directories: &mut BTreeSet<PathBuf>,
    missing: &mut BTreeSet<MissingReference>,
    path_cache: &mut PathResolver<'_>,
) -> Result<BTreeMap<PathBuf, String>, ReplayError> {
    let mut indexed = BTreeMap::new();
    let chart_root = root.join("cases").join(format!("chart-{chart}"));
    for suffix in [
        "new-false-acceptances",
        "false-rejections",
        "new-undecided",
        "unlisted-hard-failures",
    ] {
        let index_path = root.join(format!("chart-{chart}-{suffix}.json"));
        if index_path.exists() {
            let rows: Vec<Value> = json(&index_path)?;
            for row in rows {
                if let Some(reference) = row.get("evidence").and_then(Value::as_str) {
                    let recorded = Path::new(reference);
                    let owner = if recorded.has_root() {
                        &chart_root
                    } else {
                        root
                    };
                    let resolved = match path_cache.resolve(owner, recorded) {
                        Ok(target) => Some(target),
                        Err(ReplayError::Input(_)) => None,
                        Err(err) => return Err(err),
                    };
                    let Some(path) = resolved.filter(|path| path.is_dir()) else {
                        missing.insert(MissingReference {
                            index: index_path.display().to_string(),
                            reference: reference.to_owned(),
                            case: row.get("case").and_then(Value::as_str).map(str::to_owned),
                        });
                        continue;
                    };
                    directories.insert(path.clone());
                    if let Some(rejection) = row.get("rejection").and_then(Value::as_str) {
                        indexed.insert(path, rejection.to_owned());
                    }
                }
            }
        }
    }
    Ok(indexed)
}

fn insert(
    documents: &mut BTreeMap<String, Document>,
    document: Document,
) -> Result<(), ReplayError> {
    if let Some(previous) = documents.get_mut(&document.source) {
        if !Arc::ptr_eq(&previous.value, &document.value) && previous.value != document.value {
            return Err(ReplayError::Input(format!(
                "conflicting saved documents at {}",
                document.source
            )));
        }
        // A later scan must not erase a control's independently saved successful result.
        if document.oracle == Oracle::Rejects || previous.oracle == Oracle::Unknown {
            previous.oracle = document.oracle;
        }
    } else {
        documents.insert(document.source.clone(), document);
    }
    Ok(())
}

fn status(path: &Path) -> Result<Option<bool>, ReplayError> {
    let bytes = match read(path) {
        Ok(bytes) => bytes,
        Err(ReplayError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let text = String::from_utf8_lossy(&bytes);
    // Saved statuses are either an exit integer or a labelled exit integer.
    let exit = text
        .trim()
        .rsplit(':')
        .next()
        .and_then(|exit| exit.trim().parse::<i32>().ok());
    Ok(exit.map(|exit| exit != 0))
}

fn oracle(
    resolver: &mut PathResolver<'_>,
    directory: &Path,
    verdict: &Value,
    indexed: Option<&str>,
    evidence_reader: &mut Reader,
    kubernetes: &OfflineKubernetesValidator,
) -> Result<Oracle, ReplayError> {
    let reading = KubernetesReading::of(verdict, evidence_reader, kubernetes);
    match indexed {
        Some("HelmAborts" | "LintRejects") => return Ok(Oracle::Rejects),
        // The index repeats the verdict's own reading, which may rest on a stale violation.
        Some("KubernetesRejects") if !reading.stale => return Ok(Oracle::Rejects),
        _ => {}
    }
    let mut outcomes = Vec::new();
    if let Some(exit) = verdict.get("helm_exit").and_then(Value::as_i64) {
        outcomes.push(exit != 0);
    }
    for name in ["render.status", "lint-schema-free.status"] {
        outcomes.extend(evidence_reader.status(&directory.join(name))?);
    }
    if let Some(path) = verdict.get("render_evidence").and_then(Value::as_str) {
        outcomes.extend(
            evidence_reader.status(
                &resolver
                    .resolve(directory, Path::new(path))?
                    .join("render.status"),
            )?,
        );
    }
    if outcomes.contains(&true) || reading.rejects {
        Ok(Oracle::Rejects)
    } else if outcomes.contains(&false) && !reading.undecided {
        Ok(Oracle::Valid)
    } else {
        Ok(Oracle::Unknown)
    }
}

/// A saved Kubernetes verdict as the current oracle reads it (ADR 0053).
#[derive(Default)]
struct KubernetesReading {
    /// A new violation the current oracle still stands behind.
    rejects: bool,
    /// Some rendered resource was left undecided: recorded uncertainty, or a stale violation.
    undecided: bool,
    /// A saved violation calls a kind unserved that the current oracle serves; that resource
    /// was never validated.
    stale: bool,
}

impl KubernetesReading {
    fn of(verdict: &Value, reader: &mut Reader, kubernetes: &OfflineKubernetesValidator) -> Self {
        let mut reading = Self::default();
        let contexts = verdict
            .get("kubernetes_contexts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for context in std::iter::once(verdict).chain(contexts) {
            let entries = |key: &str| {
                context
                    .get(key)
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice)
            };
            reading.undecided |= !entries("kubernetes_uncertainty").is_empty();
            for error in entries("inherited_kubernetes_errors") {
                reading.stale |= reader.stale(error, kubernetes);
            }
            for error in entries("new_kubernetes_errors") {
                if reader.stale(error, kubernetes) {
                    reading.stale = true;
                } else {
                    reading.rejects = true;
                }
            }
        }
        reading.undecided |= reading.stale;
        reading
    }
}
