use std::collections::BTreeMap;

use helm_schema_core::ValuesPath;

/// How `range` iterates one values path.
///
/// A default (all-false) mode means the path carries no range facts; absent
/// map entries and default modes are interchangeable, so queries never need
/// to distinguish "no entry" from "entry with no flags".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RangeMode {
    /// The iterable itself is this values path (`range .Values.x`).
    pub(crate) input_identity: bool,
    /// Members visited by the iterable originate from this values path.
    ///
    /// A derived collection can retain member identity without using the
    /// path itself as the range input, for example a merged map whose
    /// values-backed layer supplies some of the visited members.
    pub(crate) member_identity: bool,
    /// The iterated values came through JSON decoding.
    pub(crate) json_decoded: bool,
    /// Iterated with key and value variables (`range $k, $v := …`):
    /// integers iterate single-variable ranges only ("can't use 2 to
    /// iterate over more than one variable").
    pub(crate) destructured: bool,
}

/// The per-path range facts of one scope (an interpreter run, a helper
/// summary, a fail capture, a contract graph): one map instead of three
/// parallel path sets, so merging, remapping, and copying cannot leave one
/// flavor behind.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RangeModes {
    modes: BTreeMap<ValuesPath, RangeMode>,
}

impl RangeModes {
    /// The mode recorded for a path; all-false when nothing was recorded.
    pub(crate) fn mode(&self, path: &ValuesPath) -> RangeMode {
        self.modes.get(path).copied().unwrap_or_default()
    }

    pub(crate) fn mark_input_identity(&mut self, path: &ValuesPath) {
        self.entry(path, |mode| mode.input_identity = true);
    }

    pub(crate) fn mark_member_identity(&mut self, path: &ValuesPath) {
        self.entry(path, |mode| mode.member_identity = true);
    }

    pub(crate) fn mark_json_decoded(&mut self, path: &ValuesPath) {
        self.entry(path, |mode| mode.json_decoded = true);
    }

    pub(crate) fn mark_destructured(&mut self, path: &ValuesPath) {
        self.entry(path, |mode| mode.destructured = true);
    }

    /// Union the flags of both scopes per path.
    pub(crate) fn merge(&mut self, other: &RangeModes) {
        for (path, mode) in &other.modes {
            let merged = self.modes.entry(path.clone()).or_default();
            merged.input_identity |= mode.input_identity;
            merged.member_identity |= mode.member_identity;
            merged.json_decoded |= mode.json_decoded;
            merged.destructured |= mode.destructured;
        }
    }

    /// Union the flags of both scopes per path, taking ownership of `other`.
    pub(crate) fn merge_owned(&mut self, other: Self) {
        if self.modes.is_empty() {
            self.modes = other.modes;
            return;
        }
        for (path, mode) in other.modes {
            let merged = self.modes.entry(path).or_default();
            merged.input_identity |= mode.input_identity;
            merged.member_identity |= mode.member_identity;
            merged.json_decoded |= mode.json_decoded;
            merged.destructured |= mode.destructured;
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&ValuesPath, RangeMode)> {
        self.modes.iter().map(|(path, mode)| (path, *mode))
    }

    pub(crate) fn remove(&mut self, path: &ValuesPath) -> Option<RangeMode> {
        self.modes.remove(path)
    }

    pub(crate) fn merge_mode(&mut self, path: &ValuesPath, mode: RangeMode) {
        let merged = self.modes.entry(path.clone()).or_default();
        merged.input_identity |= mode.input_identity;
        merged.member_identity |= mode.member_identity;
        merged.json_decoded |= mode.json_decoded;
        merged.destructured |= mode.destructured;
    }

    /// Rewrite every path, unioning modes that collapse onto one target.
    pub(crate) fn map_value_paths<F>(&mut self, map: &mut F)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let mut mapped = RangeModes::default();
        for (path, mode) in &self.modes {
            let target = map(path.clone());
            let merged = mapped.modes.entry(target).or_default();
            merged.input_identity |= mode.input_identity;
            merged.member_identity |= mode.member_identity;
            merged.json_decoded |= mode.json_decoded;
            merged.destructured |= mode.destructured;
        }
        *self = mapped;
    }

    fn entry(&mut self, path: &ValuesPath, set: impl FnOnce(&mut RangeMode)) {
        if path.segments().next().is_none() {
            return;
        }
        set(self.modes.entry(path.clone()).or_default());
    }
}
