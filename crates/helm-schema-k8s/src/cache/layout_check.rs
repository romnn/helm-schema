use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;

use crate::diagnostic::{Diagnostic, DiagnosticSink};

use super::layout::{CACHE_LAYOUT_VERSION, layout_marker_path};

/// Outcome of a per-root layout check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutCheckOutcome {
    /// Safe to read and to add entries.
    Ok,
    /// Root carries a marker newer than this binary. Untouched; caller
    /// must skip writes and treat the cache as read-only.
    ForwardIncompatible,
}

/// Per-process gate that ensures a given cache root is only checked
/// once per invocation, even when multiple providers share it.
#[derive(Debug, Default)]
pub struct LayoutChecker {
    seen: Mutex<std::collections::HashMap<std::path::PathBuf, LayoutCheckOutcome>>,
}

impl LayoutChecker {
    /// Creates an empty per-process layout-check gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Check a managed cache root against [`CACHE_LAYOUT_VERSION`].
    ///
    /// A newer marker makes the root [`LayoutCheckOutcome::ForwardIncompatible`]
    /// and pushes [`Diagnostic::CacheLayoutForwardIncompatible`] once per root
    /// per process. A root without a marker gets one.
    ///
    /// Nothing in a root is deleted: the user names the folder, so it may hold
    /// anything. Entries are only looked up under `<root>/<source_id>/`, so
    /// everything beside those folders stays unread.
    pub(crate) fn check_and_prepare(
        &self,
        root: &Path,
        sink: Option<&DiagnosticSink>,
    ) -> LayoutCheckOutcome {
        if let Ok(guard) = self.seen.lock()
            && let Some(prev) = guard.get(root)
        {
            return *prev;
        }

        let outcome = perform_check(root, sink);

        if let Ok(mut guard) = self.seen.lock() {
            guard.insert(root.to_path_buf(), outcome);
        }
        outcome
    }
}

fn perform_check(root: &Path, sink: Option<&DiagnosticSink>) -> LayoutCheckOutcome {
    let marker_path = layout_marker_path(root);
    match read_marker(&marker_path) {
        Some(on_disk_marker) if on_disk_marker > CACHE_LAYOUT_VERSION => {
            if let Some(sink) = sink {
                sink.push(Diagnostic::CacheLayoutForwardIncompatible {
                    cache_root: root.display().to_string(),
                    on_disk_marker,
                    compiled_marker: CACHE_LAYOUT_VERSION,
                });
            }
            LayoutCheckOutcome::ForwardIncompatible
        }
        Some(_) => LayoutCheckOutcome::Ok,
        None => {
            let _ = fs::create_dir_all(root);
            // Never replaces a file: one that is no marker is the user's.
            if let Ok(mut marker) = fs::File::create_new(&marker_path) {
                let _ = writeln!(marker, "{CACHE_LAYOUT_VERSION}");
            }
            LayoutCheckOutcome::Ok
        }
    }
}

fn read_marker(path: &Path) -> Option<u32> {
    let bytes = fs::read(path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    text.trim().parse::<u32>().ok()
}
