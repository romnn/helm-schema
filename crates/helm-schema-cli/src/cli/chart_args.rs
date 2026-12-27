use std::path::PathBuf;

use clap::{Args, ValueEnum};
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, RootPolicy};

/// Chart discovery, values composition, and requiredness options.
#[derive(Args, Debug, Clone)]
pub struct ChartArgs {
    /// Excludes chart test templates from analysis.
    #[arg(long)]
    pub exclude_tests: bool,

    /// Omits dependency values beneath their subchart keys.
    #[arg(long)]
    pub no_subchart_values: bool,

    /// Additional values files whose comments should be layered into
    /// schema descriptions. These files are documentation metadata only
    /// and do not contribute type hints or accepted value paths.
    #[arg(short = 'f', long = "values", value_name = "VALUES_FILE")]
    pub values_files: Vec<PathBuf>,

    /// Mark paths used in unconditional template guards
    /// (`if .Values.X`/`eq .Values.X "..."` with no enclosing guard) as
    /// `required` on their parent object. Paths reachable via any
    /// `default <expr> .Values.X` fallback are excluded — the fallback
    /// expression can be a literal (`default "x" .Values.X`), an
    /// identifier (`default .Chart.Name .Values.X`), or a parenthesized
    /// expression (`default (printf "%s" .Y) .Values.X`).
    #[arg(long)]
    pub infer_required: bool,

    /// Omits the generated `additionalProperties: false` at the chart values
    /// root, so the schema no longer reports root keys that no template reads
    /// (a misspelled top-level key then passes validation).
    ///
    /// Only the root closure changes: nested structural and Kubernetes
    /// resource closures, member contracts, and requirements are kept.
    /// Dependency instance roots are open carriers under either policy.
    #[arg(long)]
    pub open_root: bool,

    /// Controls whether declared defaults constrain types.
    ///
    /// Helm can print a number and its quoted text identically. By default
    /// `annotate` documents the value and leaves checks to templates and
    /// resource schemas. Use `assert` to catch type changes in opaque text.
    #[arg(long, value_enum)]
    pub declared_types: Option<DeclaredTypesArg>,
}

/// Roles of a chart-declared default accepted by the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeclaredTypesArg {
    /// A declared default asserts its type.
    Assert,
    /// A declared default documents a value without asserting its type.
    Annotate,
}

impl ChartArgs {
    /// The authoring policy these arguments select.
    #[must_use]
    pub fn authoring_policy(&self) -> AuthoringPolicy {
        AuthoringPolicy {
            root: if self.open_root {
                RootPolicy::Open
            } else {
                RootPolicy::Closed
            },
            declared_types: match self.declared_types {
                Some(DeclaredTypesArg::Assert) => DeclaredTypes::Assert,
                Some(DeclaredTypesArg::Annotate) => DeclaredTypes::Annotate,
                None => DeclaredTypes::default(),
            },
        }
    }
}

#[cfg(test)]
#[path = "../tests/chart_args.rs"]
mod tests;
