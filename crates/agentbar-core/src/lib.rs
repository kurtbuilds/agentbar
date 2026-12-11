//! AgentBar core: discovers local AI coding-agent logs, parses token usage,
//! archives it in SQLite, prices it and aggregates it for the CLI and app.
//!
//! Module ownership (see PLAN.md):
//! - [`model`], [`parser`], [`time`], [`query`] — shared contracts (F2). Changes
//!   here affect every stack; keep them additive.
//! - `sources::*` — one parser per provider (Stack B).
//! - `store`, `ingest`, `pricing`, `aggregate`, `gauge` — engine (Stack A).

pub mod aggregate;
pub mod archive;
pub mod gauge;
pub mod ingest;
pub mod model;
pub mod parser;
pub mod pricing;
pub mod query;
pub mod settings;
pub mod sources;
pub mod store;
pub mod time;

pub use archive::{
    ArchiveError, ArchiveProbe, ArchiveSink, ArchiveStatus, FolderSink, GetOutcome, MachineInfo,
    ObjectMeta, PullIssue, PullReport, PushReport,
};
pub use ingest::{
    DetectedSource, Engine, IngestError, IngestIssue, IngestIssueKind, IngestReport,
    SourceIngestReport,
};
pub use model::{SourceKind, TokenBreakdown, UsageEvent};
pub use parser::{Env, FileKind, ParseError, ParseOutput, Resume, SourceParser};
pub use pricing::Pricing;
pub use query::{
    Amount, DateRange, DayPoint, Filter, Gauge, GaugeMode, HeatCell, Metric, ProjectRow,
    SourceAmount, Summary, WeekPoint, WeekdayPoint,
};
pub use settings::Settings;
pub use store::{Origin, Queries, Reader, Store, StoreError};
pub use time::DayBoundary;
