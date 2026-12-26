use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bstr::ByteSlice;
use flate2::read::MultiGzDecoder;
use vfs::VfsPath;

use super::{directory::Directory, inputs::Inputs};
use crate::error::{CliError, EngineResult};

/// Helm 4.3.3 `pkg/chart/loader/archive/archive.go`: aggregate decompressed chart size (300 MiB).
pub(super) const MAX_CHART_SIZE: usize = 300 * 1024 * 1024;
/// Helm 4.3.3 `pkg/chart/loader/archive/archive.go`: cumulative tar entries across a chart tree.
pub(super) const MAX_CHART_TAR_ENTRIES: usize = 50_000;
/// Helm 4.3.3 `pkg/chart/loader/archive/archive.go`: maximum subchart nesting depth (root is 0).
pub(super) const MAX_CHART_DEPENDENCY_DEPTH: usize = 30;

/// Shared size and tar-entry budget threaded through one Helm 4.3.3 chart tree load
/// (`pkg/chart/loader/archive/budget.go`).
#[derive(Debug, Clone, Copy)]
pub(super) struct ChartLoadBudget {
    max_bytes: usize,
    remaining_bytes: usize,
    max_tar_entries: usize,
    remaining_tar_entries: usize,
}

impl Default for ChartLoadBudget {
    fn default() -> Self {
        Self::new(MAX_CHART_SIZE, MAX_CHART_TAR_ENTRIES)
    }
}

impl ChartLoadBudget {
    pub(super) const fn new(max_bytes: usize, max_tar_entries: usize) -> Self {
        Self {
            max_bytes,
            remaining_bytes: max_bytes,
            max_tar_entries,
            remaining_tar_entries: max_tar_entries,
        }
    }

    pub(super) fn count_tar_entry(&mut self, archive: &str) -> EngineResult<()> {
        let Some(remaining) = self.remaining_tar_entries.checked_sub(1) else {
            return Err(CliError::ChartTarEntryLimitExceeded {
                archive: archive.to_owned(),
                limit: self.max_tar_entries,
            });
        };
        self.remaining_tar_entries = remaining;
        Ok(())
    }

    fn budget_exceeded(&self, subject: impl FnOnce() -> String) -> CliError {
        CliError::LoadBudgetExceeded {
            subject: subject(),
            limit_bytes: self.max_bytes,
        }
    }

    pub(super) fn charge_bytes(
        &mut self,
        len: usize,
        subject: impl FnOnce() -> String,
    ) -> EngineResult<()> {
        let Some(remaining) = self.remaining_bytes.checked_sub(len) else {
            return Err(self.budget_exceeded(subject));
        };
        self.remaining_bytes = remaining;
        Ok(())
    }

    pub(super) fn read_with_budget(
        &mut self,
        reader: &mut impl Read,
        declared_size: u64,
        subject: impl FnOnce() -> String,
    ) -> EngineResult<Vec<u8>> {
        if declared_size > u64::try_from(self.remaining_bytes).unwrap_or(u64::MAX) {
            return Err(self.budget_exceeded(subject));
        }
        let bytes = crate::load_budget::read_to_end_within(
            reader,
            self.remaining_bytes,
            self.max_bytes,
            subject(),
        )?;
        self.remaining_bytes = self.remaining_bytes.saturating_sub(bytes.len());
        Ok(bytes)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum FileRole {
    ManifestTemplate,
    DefineIndexTemplate,
    StaticCrd,
    FilesGetSource,
    NotesTemplate,
}

#[derive(Debug, Clone)]
pub(crate) struct LoadedChart {
    entries: Arc<LoadedEntries>,
    directory: Option<Arc<Directory>>,
    pub(crate) path: String,
    include_tests: bool,
    last: Arc<BTreeMap<Vec<u8>, usize>>,
    decoded: Arc<Inputs>,
}

#[derive(Debug, Default)]
pub(crate) struct LoadedEntries {
    files: Vec<Entry>,
    mounts: BTreeMap<Vec<u8>, Vec<Entry>>,
    remaining_budget: ChartLoadBudget,
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub(super) file: LoadedFile,
    pub(super) source: SourcePath,
}

#[derive(Debug, Clone)]
pub(crate) struct LoadedFile {
    pub(crate) name: Vec<u8>,
    pub(crate) path: String,
    pub(crate) bytes: Arc<[u8]>,
}

impl LoadedFile {
    pub(super) fn new(name: Vec<u8>, path: String, bytes: Arc<[u8]>) -> Self {
        let stripped = strip_bom(&bytes);
        let bytes = if stripped.len() == bytes.len() {
            bytes
        } else {
            Arc::from(stripped)
        };
        Self { name, path, bytes }
    }

    pub(crate) fn text_name(&self) -> Option<&str> {
        std::str::from_utf8(&self.name).ok()
    }

    /// The name Helm registers a template under. Go keeps a name's bytes as they are, so each byte
    /// that is not UTF-8 maps to its own supplementary private-use character: names stay distinct
    /// and such bytes still sort after every ASCII byte, as they do in Go.
    pub(crate) fn template_name(&self) -> std::borrow::Cow<'_, str> {
        if let Ok(name) = std::str::from_utf8(&self.name) {
            return std::borrow::Cow::Borrowed(name);
        }
        let mut name = String::with_capacity(self.name.len());
        for chunk in self.name.utf8_chunks() {
            name.push_str(chunk.valid());
            name.extend(
                chunk
                    .invalid()
                    .iter()
                    .filter_map(|byte| char::from_u32(0x0010_FF00 + u32::from(*byte))),
            );
        }
        std::borrow::Cow::Owned(name)
    }

    pub(crate) fn source(&self) -> EngineResult<&str> {
        std::str::from_utf8(&self.bytes).map_err(|_| CliError::NonUtf8ChartSource {
            path: self.path.clone(),
        })
    }

    pub(crate) fn yaml_text(&self) -> EngineResult<&str> {
        std::str::from_utf8(&self.bytes).map_err(|_| yaml_utf8_error(&self.path))
    }
}

pub(super) fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

pub(super) fn yaml_utf8_error(path: &str) -> CliError {
    let error = Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8");
    vfs::VfsError::from(error)
        .with_context(|| format!("Could not read path '{path}'"))
        .into()
}

#[derive(Debug, Clone)]
pub(crate) enum SourcePath {
    Native(PathBuf),
    Virtual(VfsPath),
    ArchiveMember {
        archive: Arc<Self>,
        original_name: Box<[u8]>,
    },
}

impl SourcePath {
    fn label(&self) -> String {
        match self {
            Self::Native(path) => path.display().to_string(),
            Self::Virtual(path) => path.as_str().to_owned(),
            Self::ArchiveMember {
                archive,
                original_name,
            } => format!("{}:{}", archive.label(), original_name.as_bstr()),
        }
    }
}

impl LoadedChart {
    pub(crate) fn read_directory(
        directory: Arc<Directory>,
        include_tests: bool,
    ) -> EngineResult<Self> {
        let mut budget = ChartLoadBudget::default();
        let path = directory.path().to_owned();
        let entries = Arc::new(LoadedEntries::new(directory.entries(&mut budget)?, budget));
        let lint = directory.lint_values();
        Self::finish(
            entries,
            path,
            Some(directory),
            include_tests,
            lint.as_deref(),
        )
    }

    pub(super) fn read_archive_with_budget(
        input: impl Read,
        source: SourcePath,
        include_tests: bool,
        budget: &mut ChartLoadBudget,
    ) -> EngineResult<Self> {
        Self::finish_archive(
            LoadedEntries::capture_archive_with_budget(input, source, budget)?,
            include_tests,
        )
    }

    pub(super) fn remaining_budget(&self) -> ChartLoadBudget {
        self.entries.remaining_budget
    }

    pub(crate) fn finish_archive(
        entries: Arc<LoadedEntries>,
        include_tests: bool,
    ) -> EngineResult<Self> {
        Self::finish(entries, String::new(), None, include_tests, None)
    }

    fn finish(
        entries: Arc<LoadedEntries>,
        path: String,
        directory: Option<Arc<Directory>>,
        include_tests: bool,
        lint: Option<&[u8]>,
    ) -> EngineResult<Self> {
        if !entries.files.iter().any(is_manifest) {
            return Err(missing_manifest(&path));
        }
        let mut last = entries
            .files
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                !matches!(
                    entry.file.name.as_slice(),
                    b"requirements.yaml" | b"requirements.lock"
                )
            })
            .map(|(index, entry)| (entry.file.name.clone(), index))
            .collect();
        let decoded = Arc::new(Inputs::load(&entries.files, &mut last, lint)?);
        Ok(Self {
            entries,
            directory,
            path,
            include_tests,
            last: Arc::new(last),
            decoded,
        })
    }

    pub(super) fn metadata(&self) -> &serde_yaml::Value {
        &self.decoded.metadata
    }

    pub(crate) fn defaults(&self) -> EngineResult<&serde_yaml::Value> {
        self.decoded.defaults()
    }

    pub(crate) fn file_path(&self, name: &str) -> String {
        format!("{}/{name}", self.path)
    }

    pub(crate) fn manifest(&self) -> EngineResult<&LoadedFile> {
        self.file("Chart.yaml")
            .or_else(|| self.file("requirements.yaml"))
            .ok_or_else(|| missing_manifest(&self.path))
    }

    pub(crate) fn file(&self, name: &str) -> Option<&LoadedFile> {
        self.entries.file(name)
    }

    pub(crate) fn load_local_file(&self, path: &Path) -> EngineResult<Option<Arc<[u8]>>> {
        match &self.directory {
            Some(directory) => directory.local_file(path),
            None => Ok(None),
        }
    }

    pub(crate) fn lint_values(&self) -> Option<serde_yaml::Value> {
        self.decoded.lint.clone()
    }

    pub(crate) fn files_with_role(&self, role: FileRole) -> impl Iterator<Item = &LoadedFile> {
        self.entries
            .files
            .iter()
            .enumerate()
            .filter_map(move |(index, entry)| {
                let file = &entry.file;
                let selected = matches!(role, FileRole::StaticCrd)
                    || self.last.get(&file.name) == Some(&index);
                (selected && self.has_role(&file.name, role)).then_some(file)
            })
    }

    fn has_role(&self, name: &[u8], role: FileRole) -> bool {
        let template = name.strip_prefix(b"templates/");
        let enabled =
            || template.is_some_and(|name| self.include_tests || !within_template_tests(name));
        match role {
            FileRole::DefineIndexTemplate => enabled(),
            FileRole::ManifestTemplate | FileRole::NotesTemplate => {
                enabled()
                    && !basename(name).starts_with(b"_")
                    && name.ends_with(b"NOTES.txt") == matches!(role, FileRole::NotesTemplate)
            }
            FileRole::StaticCrd => {
                name.starts_with(b"crds/")
                    && [b".json".as_slice(), b".yaml", b".yml"]
                        .iter()
                        .any(|ext| extension(name).eq_ignore_ascii_case(ext))
            }
            FileRole::FilesGetSource => {
                template.is_none()
                    && !matches!(
                        name,
                        b"Chart.yaml" | b"Chart.lock" | b"values.yaml" | b"values.schema.json"
                    )
            }
        }
    }

    pub(super) fn visit_vendored_charts(
        &self,
        depth: usize,
        budget: &mut ChartLoadBudget,
        mut visit: impl FnMut(Self) -> EngineResult<()>,
    ) -> EngineResult<()> {
        let child_depth = depth + 1;
        for (mount, entries) in &self.entries.mounts {
            let path = self.file_path(&format!("charts/{}", String::from_utf8_lossy(mount)));
            if child_depth > MAX_CHART_DEPENDENCY_DEPTH {
                return Err(CliError::ChartDependencyDepthExceeded {
                    path,
                    limit: MAX_CHART_DEPENDENCY_DEPTH,
                });
            }
            if extension(mount) == b".tgz" {
                let Some(package) = entries.first() else {
                    continue;
                };
                if package.file.name != *mount {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        format!("expected archive {path}, got {}", package.file.path),
                    )
                    .into());
                }
                visit(Self::read_archive_with_budget(
                    package.file.bytes.as_ref(),
                    package.source.clone(),
                    self.include_tests,
                    budget,
                )?)?;
            } else {
                let entries = entries
                    .iter()
                    .filter_map(|entry| {
                        let (_, name) = entry.file.name.split_once_str(b"/")?;
                        let mut entry = entry.clone();
                        entry.file.name = name.to_owned();
                        Some(entry)
                    })
                    .collect();
                visit(Self::finish(
                    Arc::new(LoadedEntries::new(entries, *budget)),
                    path,
                    self.directory.clone(),
                    self.include_tests,
                    None,
                )?)?;
            }
        }
        Ok(())
    }
}

impl LoadedEntries {
    pub(crate) fn capture_archive(input: impl Read, source: SourcePath) -> EngineResult<Arc<Self>> {
        let mut budget = ChartLoadBudget::default();
        Self::capture_archive_with_budget(input, source, &mut budget)
    }

    pub(super) fn capture_archive_with_budget(
        input: impl Read,
        source: SourcePath,
        budget: &mut ChartLoadBudget,
    ) -> EngineResult<Arc<Self>> {
        let path = source.label();
        let entries = archive_entries(input, &path, &Arc::new(source), budget)?;
        if !entries.iter().any(is_manifest) {
            return Err(CliError::NoChartYamlInArchive { archive: path });
        }
        Ok(Arc::new(Self::new(entries, *budget)))
    }

    fn new(entries: Vec<Entry>, remaining_budget: ChartLoadBudget) -> Self {
        let mut loaded = Self {
            remaining_budget,
            ..Self::default()
        };
        for mut entry in entries {
            if let Some(member) = entry.file.name.strip_prefix(b"charts/")
                && extension(member) != b".prov"
            {
                let mount = member.split(|byte| *byte == b'/').next().unwrap_or(member);
                if !matches!(mount.first(), Some(b'_' | b'.')) {
                    let group = loaded.mounts.entry(mount.to_owned()).or_default();
                    entry.file.name = member.to_owned();
                    group.push(entry);
                }
            } else {
                loaded.files.push(entry);
            }
        }
        loaded
    }

    pub(crate) fn file(&self, name: &str) -> Option<&LoadedFile> {
        self.files
            .iter()
            .map(|entry| &entry.file)
            .rfind(|file| file.name == name.as_bytes())
    }
}

fn is_manifest(entry: &Entry) -> bool {
    matches!(
        entry.file.name.as_slice(),
        b"Chart.yaml" | b"requirements.yaml"
    )
}

fn missing_manifest(path: &str) -> CliError {
    vfs::VfsError::from(vfs::error::VfsErrorKind::FileNotFound)
        .with_context(|| format!("Could not read path '{path}/Chart.yaml'"))
        .into()
}

fn archive_entries(
    input: impl Read,
    path: &str,
    source: &Arc<SourcePath>,
    budget: &mut ChartLoadBudget,
) -> EngineResult<Vec<Entry>> {
    let mut archive = tar::Archive::new(MultiGzDecoder::new(input));
    let mut entries = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        // Count every tar entry before skipping directories or PAX headers, matching Helm 4.3.3
        // `pkg/chart/loader/archive/archive.go:LoadArchiveFilesWithBudget`.
        budget.count_tar_entry(path)?;
        let kind = entry.header().entry_type();
        let original_name = entry.path_bytes();
        let old_directory =
            entry.header().as_old().linkflag.first() == Some(&0) && original_name.ends_with(b"/");
        if kind.is_dir()
            || old_directory
            || kind.is_pax_global_extensions()
            || kind.is_pax_local_extensions()
        {
            continue;
        }
        let original_name = original_name.into_owned().into_boxed_slice();
        let name = archive_name(path, &original_name)?;
        let declared_size = entry.size();
        let data = budget.read_with_budget(&mut entry, declared_size, || {
            format!("expanded {path}/{}", name.as_bstr())
        })?;
        entries.push(Entry {
            file: LoadedFile::new(
                name.clone(),
                format!("/{}", name.as_bstr()),
                Arc::from(data),
            ),
            source: SourcePath::ArchiveMember {
                archive: Arc::clone(source),
                original_name,
            },
        });
    }
    Ok(entries)
}

fn archive_name(archive: &str, raw: &[u8]) -> EngineResult<Vec<u8>> {
    let separator = if raw.contains(&b'\\') { b'\\' } else { b'/' };
    let error = || CliError::UnsafeArchiveEntryPath {
        archive: archive.to_owned(),
        entry_path: String::from_utf8_lossy(raw).into_owned(),
    };
    let (wrapper, member) = raw.split_once_str(&[separator]).ok_or_else(error)?;
    if wrapper == b"Chart.yaml"
        || matches!(member.first(), Some(first) if *first == b'/' || *first == separator)
    {
        return Err(error());
    }
    let mut parts = Vec::new();
    for part in member.split(|byte| *byte == separator || *byte == b'/') {
        match part {
            b"." | b"" => {}
            b".." if parts.last().is_some_and(|part| *part != b"..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let name = parts.join(&b'/');
    let drive_path =
        matches!(name.as_slice(), [letter, b':', b'/', ..] if letter.is_ascii_alphabetic());
    if name.is_empty() || name.starts_with(b"..") || drive_path {
        Err(error())
    } else {
        Ok(name)
    }
}

fn basename(name: &[u8]) -> &[u8] {
    name.rsplit(|byte| *byte == b'/').next().unwrap_or(name)
}

fn extension(name: &[u8]) -> &[u8] {
    let basename = basename(name);
    basename
        .rfind(b".")
        .and_then(|dot| basename.get(dot..))
        .unwrap_or_default()
}

fn within_template_tests(template: &[u8]) -> bool {
    let (dirs, _) = template.rsplit_once_str(b"/").unwrap_or((b"", template));
    let mut in_templates = true;
    for dir in dirs.split(|byte| *byte == b'/') {
        if in_templates && dir.eq_ignore_ascii_case(b"tests") {
            return true;
        }
        in_templates = dir.eq_ignore_ascii_case(b"templates");
    }
    false
}

#[cfg(test)]
#[path = "tests/files.rs"]
mod tests;
