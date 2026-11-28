//! Core data types for `beads_rust`.
//!
//! This module defines the fundamental types used throughout the application:
//! - `Issue` - The core work item
//! - `Status` - Issue lifecycle states
//! - `IssueType` - Categories of issues
//! - `Dependency` - Relationships between issues
//! - `Comment` - Issue comments
//! - `Event` - Audit log entries

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(b: &bool) -> bool {
    !*b
}

/// Deserialize an optional metadata string, coercing a degenerate empty (or
/// whitespace-only) string to `None`.
///
/// Legacy JSONL written by older `br`/`bd` versions serialized absent
/// dependency metadata as `"metadata":""` rather than omitting the field or
/// writing `"{}"`. The empty string is not valid JSON, so downstream consumers
/// that parse `metadata` as JSON (e.g. the JSONL → SQLite rebuild/import path)
/// would reject such records with an opaque `EOF while parsing` error.
///
/// Treating `""` as absent is lossless: a present-but-empty metadata field
/// carries no information, and the import path already materializes `None` as
/// the empty JSON object `"{}"`. Genuine metadata (any non-blank string) is
/// preserved verbatim so real data is never discarded.
fn deserialize_optional_metadata<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(match value {
        Some(s) if s.trim().is_empty() => None,
        other => other,
    })
}

/// Issue lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Open,
    InProgress,
    Blocked,
    Deferred,
    Draft,
    Closed,
    #[serde(rename = "tombstone")]
    Tombstone,
    #[serde(rename = "pinned")]
    Pinned,
    /// Claimed by an agent for exclusive execution (Go parity).
    /// Agent-claimed issues are excluded from `br ready` and have
    /// claim-protection semantics — no other agent may claim them.
    Hooked,
    #[serde(untagged)]
    Custom(String),
}

impl<'de> Deserialize<'de> for Status {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(match Self::known_value(&value) {
            Some(status) => status,
            None => Self::Custom(value.to_lowercase()),
        })
    }
}

impl Status {
    fn known_value(value: &str) -> Option<Self> {
        Some(match value.to_lowercase().as_str() {
            "open" => Self::Open,
            "in_progress" | "inprogress" => Self::InProgress,
            "blocked" => Self::Blocked,
            "deferred" => Self::Deferred,
            "draft" => Self::Draft,
            "closed" => Self::Closed,
            "tombstone" => Self::Tombstone,
            "pinned" => Self::Pinned,
            "hooked" => Self::Hooked,
            _ => return None,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Deferred => "deferred",
            Self::Draft => "draft",
            Self::Closed => "closed",
            Self::Tombstone => "tombstone",
            Self::Pinned => "pinned",
            Self::Hooked => "hooked",
            Self::Custom(value) => value,
        }
    }

    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Closed | Self::Tombstone)
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Open | Self::InProgress | Self::Hooked)
    }

    /// Returns true if the issue is in draft state (not yet ready for execution).
    #[must_use]
    pub const fn is_draft(&self) -> bool {
        matches!(self, Self::Draft)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for Status {
    type Err = crate::error::BeadsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::known_value(s).unwrap_or_else(|| Self::Custom(s.to_lowercase())))
    }
}

/// Issue priority (0=Critical, 4=Backlog).
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, JsonSchema,
)]
#[serde(transparent)]
pub struct Priority(pub i32);

impl Default for Priority {
    fn default() -> Self {
        Self::MEDIUM
    }
}

impl Priority {
    pub const CRITICAL: Self = Self(0);
    pub const HIGH: Self = Self(1);
    pub const MEDIUM: Self = Self(2);
    pub const LOW: Self = Self(3);
    pub const BACKLOG: Self = Self(4);
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "P{}", self.0)
    }
}

impl FromStr for Priority {
    type Err = crate::error::BeadsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_uppercase();
        let val = s.strip_prefix('P').unwrap_or(&s);

        match val.parse::<i32>() {
            Ok(p) if (0..=4).contains(&p) => Ok(Self(p)),
            Ok(p) => Err(crate::error::BeadsError::InvalidPriority {
                priority: p.to_string(),
            }),
            Err(_) => Err(crate::error::BeadsError::InvalidPriority {
                priority: val.to_string(),
            }),
        }
    }
}

/// Issue type category.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueType {
    #[default]
    Task,
    Bug,
    Feature,
    Epic,
    Chore,
    Docs,
    Question,
    Decision,
    Message,
    Molecule,
    Gate,
    Spike,
    Story,
    Milestone,
    Event,
    #[serde(untagged)]
    Custom(String),
}

impl<'de> Deserialize<'de> for IssueType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(match Self::known_value(&value) {
            Some(issue_type) => issue_type,
            None => Self::Custom(value.to_lowercase()),
        })
    }
}

impl IssueType {
    fn known_value(value: &str) -> Option<Self> {
        Some(match value.to_lowercase().as_str() {
            "task" => Self::Task,
            "bug" => Self::Bug,
            "feature" => Self::Feature,
            "epic" => Self::Epic,
            "chore" => Self::Chore,
            "docs" => Self::Docs,
            "question" => Self::Question,
            "decision" => Self::Decision,
            "message" => Self::Message,
            "molecule" => Self::Molecule,
            "gate" => Self::Gate,
            "spike" => Self::Spike,
            "story" => Self::Story,
            "milestone" => Self::Milestone,
            "event" => Self::Event,
            _ => return None,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Task => "task",
            Self::Bug => "bug",
            Self::Feature => "feature",
            Self::Epic => "epic",
            Self::Chore => "chore",
            Self::Docs => "docs",
            Self::Question => "question",
            Self::Decision => "decision",
            Self::Message => "message",
            Self::Molecule => "molecule",
            Self::Gate => "gate",
            Self::Spike => "spike",
            Self::Story => "story",
            Self::Milestone => "milestone",
            Self::Event => "event",
            Self::Custom(value) => value,
        }
    }

    /// Returns true if this is a standard (non-custom) issue type.
    #[must_use]
    pub const fn is_standard(&self) -> bool {
        !matches!(self, Self::Custom(_))
    }

    /// Returns true if this is a built-in type (core + system-internal).
    /// System-internal types like Event are accepted without extra config.
    #[must_use]
    pub const fn is_built_in(&self) -> bool {
        matches!(
            self,
            Self::Task
                | Self::Bug
                | Self::Feature
                | Self::Epic
                | Self::Chore
                | Self::Docs
                | Self::Question
                | Self::Decision
                | Self::Message
                | Self::Molecule
                | Self::Gate
                | Self::Spike
                | Self::Story
                | Self::Milestone
                | Self::Event
        )
    }
}

impl fmt::Display for IssueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for IssueType {
    type Err = crate::error::BeadsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::known_value(s).unwrap_or_else(|| Self::Custom(s.to_lowercase())))
    }
}

/// Dependency relationship type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DependencyType {
    /// A blocks B (B cannot proceed until A is closed).
    Blocks,
    /// A is a parent of B (B cannot be closed until A is closed).
    ParentChild,
    /// B runs only if A fails.
    ConditionalBlocks,
    /// Fanout gate: wait for dynamic children.
    WaitsFor,
    /// A is related to B (informational).
    Related,
    /// B was discovered from A (tracing).
    DiscoveredFrom,
    /// B is a reply to A (conversation threading).
    RepliesTo,
    /// B relates to A (loose knowledge graph edge).
    RelatesTo,
    /// B duplicates A (deduplication link).
    Duplicates,
    /// B supersedes A (version chain link).
    Supersedes,
    /// A is authored by B (creator relationship).
    AuthoredBy,
    /// A is assigned to B (assignment relationship).
    AssignedTo,
    /// A is approved by B (approval relationship).
    ApprovedBy,
    /// A attests that B has a given skill/attribute.
    Attests,
    /// A tracks B (convoy → issue tracking, non-blocking).
    Tracks,
    /// A is active until B closes (e.g., muted until issue resolved).
    Until,
    /// A is caused by B (triggered by target, audit trail).
    CausedBy,
    /// A validates B (approval/validation relationship).
    Validates,
    /// A is delegated from B (work handoff).
    DelegatedFrom,
    #[serde(untagged)]
    Custom(String),
}

impl<'de> Deserialize<'de> for DependencyType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(match value.to_lowercase().as_str() {
            "blocks" => Self::Blocks,
            "parent-child" => Self::ParentChild,
            "conditional-blocks" => Self::ConditionalBlocks,
            "waits-for" => Self::WaitsFor,
            "related" => Self::Related,
            "discovered-from" => Self::DiscoveredFrom,
            "replies-to" => Self::RepliesTo,
            "relates-to" => Self::RelatesTo,
            "duplicates" => Self::Duplicates,
            "supersedes" => Self::Supersedes,
            "caused-by" => Self::CausedBy,
            "authored-by" => Self::AuthoredBy,
            "assigned-to" => Self::AssignedTo,
            "approved-by" => Self::ApprovedBy,
            "attests" => Self::Attests,
            "tracks" => Self::Tracks,
            "until" => Self::Until,
            "validates" => Self::Validates,
            "delegated-from" => Self::DelegatedFrom,
            _ => Self::Custom(value.to_lowercase()),
        })
    }
}

impl DependencyType {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Blocks => "blocks",
            Self::ParentChild => "parent-child",
            Self::ConditionalBlocks => "conditional-blocks",
            Self::WaitsFor => "waits-for",
            Self::Related => "related",
            Self::DiscoveredFrom => "discovered-from",
            Self::RepliesTo => "replies-to",
            Self::RelatesTo => "relates-to",
            Self::Duplicates => "duplicates",
            Self::Supersedes => "supersedes",
            Self::CausedBy => "caused-by",
            Self::AuthoredBy => "authored-by",
            Self::AssignedTo => "assigned-to",
            Self::ApprovedBy => "approved-by",
            Self::Attests => "attests",
            Self::Tracks => "tracks",
            Self::Until => "until",
            Self::Validates => "validates",
            Self::DelegatedFrom => "delegated-from",
            Self::Custom(value) => value,
        }
    }

    #[must_use]
    pub const fn affects_ready_work(&self) -> bool {
        matches!(
            self,
            Self::Blocks | Self::ConditionalBlocks | Self::WaitsFor
        )
    }

    #[must_use]
    /// Returns `true` if this dependency type is treated as a blocker for
    /// ready/cycle purposes.
    ///
    /// Only `Blocks` edges are blocking. `ParentChild` edges affect epic
    /// closure ordering, not the ready-work filter — matching Go `bd`'s
    /// `IsBlockingEdge()` behavior.
    pub const fn is_blocking(&self) -> bool {
        matches!(self, Self::Blocks)
    }
}

impl fmt::Display for DependencyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for DependencyType {
    type Err = crate::error::BeadsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "blocks" => Ok(Self::Blocks),
            "parent-child" => Ok(Self::ParentChild),
            "conditional-blocks" => Ok(Self::ConditionalBlocks),
            "waits-for" => Ok(Self::WaitsFor),
            "related" => Ok(Self::Related),
            "discovered-from" => Ok(Self::DiscoveredFrom),
            "replies-to" => Ok(Self::RepliesTo),
            "relates-to" => Ok(Self::RelatesTo),
            "duplicates" => Ok(Self::Duplicates),
            "supersedes" => Ok(Self::Supersedes),
            "caused-by" => Ok(Self::CausedBy),
            "authored-by" => Ok(Self::AuthoredBy),
            "assigned-to" => Ok(Self::AssignedTo),
            "approved-by" => Ok(Self::ApprovedBy),
            "attests" => Ok(Self::Attests),
            "tracks" => Ok(Self::Tracks),
            "until" => Ok(Self::Until),
            "validates" => Ok(Self::Validates),
            "delegated-from" => Ok(Self::DelegatedFrom),
            other => Ok(Self::Custom(other.to_string())),
        }
    }
}

/// Audit event type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EventType {
    Created,
    Updated,
    StatusChanged,
    PriorityChanged,
    AssigneeChanged,
    Commented,
    Closed,
    Reopened,
    DependencyAdded,
    DependencyRemoved,
    LabelAdded,
    LabelRemoved,
    Compacted,
    Deleted,
    Restored,
    Custom(String),
}

impl EventType {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::StatusChanged => "status_changed",
            Self::PriorityChanged => "priority_changed",
            Self::AssigneeChanged => "assignee_changed",
            Self::Commented => "commented",
            Self::Closed => "closed",
            Self::Reopened => "reopened",
            Self::DependencyAdded => "dependency_added",
            Self::DependencyRemoved => "dependency_removed",
            Self::LabelAdded => "label_added",
            Self::LabelRemoved => "label_removed",
            Self::Compacted => "compacted",
            Self::Deleted => "deleted",
            Self::Restored => "restored",
            Self::Custom(value) => value,
        }
    }
}

impl Serialize for EventType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EventType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let event_type = match value.to_lowercase().as_str() {
            "created" => Self::Created,
            "updated" => Self::Updated,
            "status_changed" => Self::StatusChanged,
            "priority_changed" => Self::PriorityChanged,
            "assignee_changed" => Self::AssigneeChanged,
            "commented" => Self::Commented,
            "closed" => Self::Closed,
            "reopened" => Self::Reopened,
            "dependency_added" => Self::DependencyAdded,
            "dependency_removed" => Self::DependencyRemoved,
            "label_added" => Self::LabelAdded,
            "label_removed" => Self::LabelRemoved,
            "compacted" => Self::Compacted,
            "deleted" => Self::Deleted,
            "restored" => Self::Restored,
            _ => Self::Custom(value.to_lowercase()),
        };
        Ok(event_type)
    }
}

impl JsonSchema for EventType {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("EventType")
    }

    fn json_schema(generator: &mut schemars::generate::SchemaGenerator) -> schemars::Schema {
        // EventType serializes as a string (see custom Serialize/Deserialize above).
        generator.subschema_for::<String>()
    }
}

/// WispType categorizes ephemeral wisps for TTL-based compaction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WispType {
    /// Default (no specific wisp type).
    None,
    /// Liveness pings (TTL: 6h).
    Heartbeat,
    /// Health check ACKs (TTL: 6h).
    Ping,
    /// Patrol cycle reports (TTL: 24h).
    Patrol,
    /// Garbage collection reports (TTL: 24h).
    GcReport,
    /// Force-kill, recovery actions (TTL: 7d).
    Recovery,
    /// Error reports (TTL: 7d).
    Error,
    /// Human escalations (TTL: 7d).
    Escalation,
    /// User-defined wisp type.
    #[serde(untagged)]
    Custom(String),
    // Unset matches Go `bd`, whose WispType zero value is the empty string.
    // `bd` defines no "none" constant, so writing one here would put a value in
    // the JSONL that the other tool cannot produce. See `MolType::Unset`.
    //
    // The doc comment stays one line on purpose: it is copied verbatim into the
    // generated JSON Schema, which agents consume.
    /// Unset (empty string).
    #[default]
    #[serde(untagged, serialize_with = "serialize_unset_as_empty")]
    #[schemars(with = "String")]
    Unset,
}

impl WispType {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Heartbeat => "heartbeat",
            Self::Ping => "ping",
            Self::Patrol => "patrol",
            Self::GcReport => "gc_report",
            Self::Recovery => "recovery",
            Self::Error => "error",
            Self::Escalation => "escalation",
            Self::Custom(value) => value,
            Self::Unset => "",
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        matches!(
            self,
            Self::None
                | Self::Heartbeat
                | Self::Ping
                | Self::Patrol
                | Self::GcReport
                | Self::Recovery
                | Self::Error
                | Self::Escalation
                | Self::Unset
        )
    }
}

impl fmt::Display for WispType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// MolType categorizes molecule types for swarm coordination.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MolType {
    /// Regular assigned work.
    Work,
    /// Swarm molecule: coordinated multi-worker work.
    Swarm,
    /// Patrol molecule: recurring operational work.
    Patrol,
    /// User-defined mol type.
    #[serde(untagged)]
    Custom(String),
    // The empty variant IS the default. Go `bd` leaves `MolType` unset unless
    // `--mol-type` is passed, so its zero value is the empty string, and
    // `ComputeContentHash` hashes whatever the field holds. Defaulting to
    // `Work` here made every issue hash differently from Go, which is the whole
    // thing the content hash exists to guarantee across the two tools.
    //
    // The doc comment stays one line on purpose: it is copied verbatim into the
    // generated JSON Schema, which agents consume.
    /// Unset (empty string).
    #[default]
    #[serde(untagged, serialize_with = "serialize_unset_as_empty")]
    #[schemars(with = "String")]
    Unset,
}

/// Serialize the unset variant as `""` rather than `null`.
///
/// An untagged unit variant would otherwise encode as JSON `null`, which is a
/// different shape from the `""` that `as_str` returns and from what the JSONL
/// exporter writes. `bd` declares these fields as Go string types, so `""` is
/// the value it both writes and expects to read back.
fn serialize_unset_as_empty<S: serde::Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str("")
}

/// Untagged `Custom(String)` matches `""` before the `Unset` unit variant can,
/// so JSONL round-trips produced `Custom("")` where the DB holds `Unset`.
/// Normalize the empty string back to `Unset` on deserialize.
fn deserialize_mol_type<'de, D>(deserializer: D) -> Result<MolType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    MolType::deserialize(deserializer).map(|v| match v {
        MolType::Custom(ref s) if s.is_empty() => MolType::Unset,
        other => other,
    })
}

fn deserialize_work_type<'de, D>(deserializer: D) -> Result<WorkType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    WorkType::deserialize(deserializer).map(|v| match v {
        WorkType::Custom(ref s) if s.is_empty() => WorkType::Unset,
        other => other,
    })
}

fn deserialize_wisp_type<'de, D>(deserializer: D) -> Result<WispType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    WispType::deserialize(deserializer).map(|v| match v {
        WispType::Custom(ref s) if s.is_empty() => WispType::Unset,
        other => other,
    })
}

impl MolType {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Work => "work",
            Self::Swarm => "swarm",
            Self::Patrol => "patrol",
            Self::Custom(value) => value,
            // Go's zero value. The content hash depends on this being the empty
            // string and not the named default, so it is not spelled "work".
            Self::Unset => "",
        }
    }

    #[must_use]
    /// `Unset` is valid: it is what an issue without `--mol-type` carries.
    pub fn is_valid(&self) -> bool {
        matches!(self, Self::Work | Self::Swarm | Self::Patrol | Self::Unset)
    }
}

impl fmt::Display for MolType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for MolType {
    type Err = crate::error::BeadsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "" => Ok(Self::Unset),
            "work" => Ok(Self::Work),
            "swarm" => Ok(Self::Swarm),
            "patrol" => Ok(Self::Patrol),
            _ => Ok(Self::Custom(s.to_lowercase())),
        }
    }
}

/// WorkType categorizes how work assignment operates for a bead.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkType {
    /// One worker, exclusive assignment.
    Mutex,
    /// Many submit, buyer picks.
    OpenCompetition,
    /// User-defined work type.
    #[serde(untagged)]
    Custom(String),
    /// Unset (empty string). See `MolType::Unset`.
    #[default]
    #[serde(untagged, serialize_with = "serialize_unset_as_empty")]
    #[schemars(with = "String")]
    Unset,
}

impl WorkType {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Mutex => "mutex",
            Self::OpenCompetition => "open_competition",
            Self::Custom(value) => value,
            // Go's zero value; see `MolType::Unset`.
            Self::Unset => "",
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        matches!(self, Self::Mutex | Self::OpenCompetition)
    }
}

impl fmt::Display for WorkType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// StatusCategory defines how a custom status behaves in views and commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusCategory {
    /// Appears in ready and default list.
    #[default]
    Active,
    /// Excluded from ready, visible in default list.
    Wip,
    /// Excluded from ready and default list (completed).
    Done,
    /// Excluded from ready and default list (frozen).
    Frozen,
    /// No category assigned (backward compat).
    Unspecified,
    /// User-defined category.
    #[serde(untagged)]
    Custom(String),
}

impl StatusCategory {
    /// Parse a category name (`active`, `wip`, `done`, `frozen`,
    /// `unspecified`); unknown values become `Custom`.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "active" => Self::Active,
            "wip" => Self::Wip,
            "done" => Self::Done,
            "frozen" => Self::Frozen,
            "unspecified" => Self::Unspecified,
            other => Self::Custom(other.to_string()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Active => "active",
            Self::Wip => "wip",
            Self::Done => "done",
            Self::Frozen => "frozen",
            Self::Unspecified => "unspecified",
            Self::Custom(value) => value,
        }
    }

    /// Whether issues in this category behave like finished work for
    /// lifecycle guards (`done`/`frozen` act like `closed`).
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Frozen)
    }

    /// Whether issues in this category behave like in-flight work.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active | Self::Wip | Self::Unspecified)
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        matches!(
            self,
            Self::Active | Self::Wip | Self::Done | Self::Frozen | Self::Unspecified
        )
    }
}

impl fmt::Display for StatusCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A custom status registered in the database-backed workflow config (Issue #5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct CustomStatus {
    pub name: String,
    pub category: String,
}

impl CustomStatus {
    /// Whether the registered category behaves like finished work
    /// (`done`/`frozen`), i.e. lifecycle guards treat the status as terminal.
    #[must_use]
    pub fn is_terminal_category(&self) -> bool {
        StatusCategory::parse(&self.category).is_terminal()
    }

    /// Whether the registered category behaves like in-flight work
    /// (anything that is not `done`/`frozen`).
    #[must_use]
    pub fn is_active_category(&self) -> bool {
        !self.is_terminal_category()
    }
}

/// A custom type registered in the database-backed workflow config (Issue #5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct CustomType {
    pub name: String,
}

///
/// Records the latest observed modification time and content hash for each
/// JSONL file tracked by the sync engine, enabling incremental re-sync
/// without re-reading files whose mtime hasn't changed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct RepoMtime {
    /// Absolute or canonical path to the repository root.
    pub repo_path: String,
    /// Path to the JSONL file within the repo (relative or absolute).
    pub jsonl_path: String,
    /// Modification time in nanoseconds since Unix epoch.
    pub mtime_ns: i64,
    /// Timestamp of the last sync check against this file.
    #[serde(default = "default_last_checked")]
    pub last_checked: DateTime<Utc>,
}

fn default_last_checked() -> DateTime<Utc> {
    Utc::now()
}

/// BondRef tracks compound molecule lineage.
/// When protos or molecules are bonded together, BondRefs record
/// which sources were combined and how they were attached.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct BondRef {
    /// Source proto or molecule ID.
    pub source_id: String,
    /// Type of bond: sequential, parallel, conditional.
    pub bond_type: String,
    /// Attachment site (issue ID or empty for root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bond_point: Option<String>,
}

/// Route prefix → path mapping (Issue #36).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Route {
    pub prefix: String,
    pub path: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Prefix-based sequential ID counter (Issue #36).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IssueCounter {
    pub prefix: String,
    pub last_id: i64,
}

/// Agent session interaction record (Issue #36).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Interaction {
    pub id: String,
    pub kind: String,
    pub created_at: String,
    pub actor: Option<String>,
    pub issue_id: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub response: Option<String>,
    pub error: Option<String>,
    pub tool_name: Option<String>,
    pub exit_code: Option<i32>,
    pub parent_id: Option<String>,
    pub label: Option<String>,
    pub reason: Option<String>,
    pub extra: Option<String>,
}

/// Federation peer configuration (Issue #36).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FederationPeer {
    pub name: String,
    pub remote_url: String,
    pub username: Option<String>,
    pub password_encrypted: Option<Vec<u8>>,
    pub sovereignty: String,
    pub last_sync: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// The primary issue entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct Issue {
    /// Unique ID (e.g., "bd-abc123").
    pub id: String,

    /// Content hash for deduplication and sync.
    #[serde(skip)]
    pub content_hash: Option<String>,

    /// Title (1-500 chars).
    pub title: String,

    /// Detailed description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Technical design notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<String>,

    /// Acceptance criteria.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_criteria: Option<String>,

    /// Additional notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,

    /// Workflow status.
    #[serde(default)]
    pub status: Status,

    /// Priority (0=Critical, 4=Backlog).
    #[serde(default)]
    pub priority: Priority,

    /// Issue type (bug, feature, etc.).
    #[serde(default)]
    pub issue_type: IssueType,

    /// Assigned user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,

    /// Issue owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,

    /// Estimated effort in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_minutes: Option<i32>,

    /// Creation timestamp.
    pub created_at: DateTime<Utc>,

    /// Creator username.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,

    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,

    /// Closure timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,

    /// Reason for closure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,

    /// Session ID that closed this issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by_session: Option<String>,

    /// Due date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<DateTime<Utc>>,

    /// Defer until date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_until: Option<DateTime<Utc>>,

    /// External reference (e.g., JIRA-123).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<String>,

    /// Source system for imported issues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_system: Option<String>,

    /// Source repository for multi-repo support — basename of the
    /// canonicalized parent of `.beads/`. Stable across clones of the
    /// same repo on different machines (different absolute paths
    /// produce the same basename). See [`canonical_source_repo`] in
    /// `cli::commands::create`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,

    /// Absolute canonical path of the source repository. Distinct from
    /// `source_repo`: this field uniquely identifies the workspace on
    /// the machine that produced the issue, which is what multi-repo
    /// fleet automation needs to route beads back to the right
    /// directory (see beads_rust#289). Two clones of the same repo
    /// under `~/Developer/foo` vs `~/Developer/scratch/foo` collide on
    /// `source_repo` but disagree here. Optional — older databases and
    /// hand-edited JSONL records without this field are valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo_path: Option<String>,

    /// Canonical-JSON governing instructions inherited by descendant
    /// beads (beads_rust#297). When set on an ancestor and the project
    /// has `inherited_context.enabled = true` in `.beads/config.yaml`,
    /// `br update --status in_progress` / `--claim` and `br show` emit
    /// the ancestor's `agent_context` alongside the child's normal
    /// output so the working agent sees the constraints regardless of
    /// context compaction or cold-start lookups.
    ///
    /// Storage: TEXT column holding a JSON document (typically an
    /// object with `skills`, `constraints`, `references`, `workflow`,
    /// `metadata` fields, but the schema is intentionally open).
    /// `None` means "no inherited context"; emission for descendants
    /// silently skips ancestors with `None` (no error, no noise).
    ///
    /// Not displayed in `br list` / `br search` — this is per-bead
    /// governance metadata, not browsable content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_context: Option<String>,

    // Tombstone fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_type: Option<String>,

    // Messaging
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,

    // Messaging
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_history: bool,

    // Context
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_template: bool,

    // Molecule type (swarm coordination)
    #[serde(default, deserialize_with = "deserialize_mol_type")]
    pub mol_type: MolType,

    // Work type (assignment model)
    #[serde(default, deserialize_with = "deserialize_work_type")]
    pub work_type: WorkType,

    // Wisp type (TTL-based compaction)
    #[serde(default, deserialize_with = "deserialize_wisp_type")]
    pub wisp_type: WispType,

    // SpecId (project/component identifier)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,

    // Points (story points for estimation)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<i32>,

    // StartedAt (when work actually started)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,

    // Metadata (arbitrary JSON blob)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,

    // Source formula tracing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_formula: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,

    // Gate fields (async coordination)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub await_type: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub await_id: Option<String>,

    /// Gate timeout in seconds.
    ///
    /// The Go `bd` tool serializes this as `"timeout"` with nanosecond precision.
    /// The `alias` attribute allows br to import bd JSONL with `"timeout"` fields.
    /// Export always uses `"timeout_seconds"` (seconds, not nanoseconds).
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "timeout")]
    pub timeout_seconds: Option<i64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_bead: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_bead: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_type: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rig: Option<String>,

    // Event fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,

    // Quality score
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_score: Option<f64>,

    // Crystallizes flag
    #[serde(default, skip_serializing_if = "is_false")]
    pub crystallizes: bool,

    // BondedFrom (compound molecule lineage)
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub bonded_from: Vec<BondRef>,

    // Relations (for export/display, not always in DB table directly)
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub labels: Vec<String>,
    /// List of issue IDs waiting on this issue (coordination waiters).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiters: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dependencies: Vec<Dependency>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub comments: Vec<Comment>,
}

impl Default for Issue {
    fn default() -> Self {
        Self {
            id: String::new(),
            content_hash: None,
            title: String::new(),
            description: None,
            design: None,
            acceptance_criteria: None,
            notes: None,
            status: Status::default(),
            priority: Priority::default(),
            issue_type: IssueType::default(),
            assignee: None,
            owner: None,
            estimated_minutes: None,
            created_at: Utc::now(),
            created_by: None,
            updated_at: Utc::now(),
            closed_at: None,
            close_reason: None,
            closed_by_session: None,
            due_at: None,
            defer_until: None,
            external_ref: None,
            source_system: None,
            source_repo_path: None,
            agent_context: None,
            source_repo: None,
            deleted_at: None,
            deleted_by: None,
            delete_reason: None,
            original_type: None,
            sender: None,
            ephemeral: false,
            no_history: false,
            pinned: false,
            is_template: false,
            mol_type: MolType::default(),
            work_type: WorkType::default(),
            wisp_type: WispType::default(),
            spec_id: None,
            points: None,
            started_at: None,
            metadata: None,
            source_formula: None,
            source_location: None,
            await_type: None,
            await_id: None,
            timeout_seconds: None,
            holder: None,
            hook_bead: None,
            role_bead: None,
            agent_state: None,
            role_type: None,
            rig: None,
            event_kind: None,
            target: None,
            payload: None,
            quality_score: None,
            crystallizes: false,
            bonded_from: Vec::new(),
            labels: Vec::new(),
            waiters: Vec::new(),
            dependencies: Vec::new(),
            comments: Vec::new(),
        }
    }
}

// SAFETY: `quality_score` is `Option<f64>` and `f64` is not `Eq` (NaN != NaN),
// so we cannot derive `Eq`. However, for the sync merge logic, we want
// `Issue` to be comparable in `MergeResult::Keep(Issue)`. We implement `Eq`
// by comparing only the deterministic, content-bearing fields — specifically
// ignoring `quality_score` since it is derived/audit data, not content.
impl Eq for Issue {}

impl Issue {
    /// Compute the deterministic content hash for this issue.
    ///
    /// Uses the Go bd canonical field order for cross-tool deduplication.
    /// Excludes IDs, timestamps, relations, and tombstone metadata.
    ///
    /// Delegates to [`crate::util::hash::content_hash`] for the canonical implementation.
    #[must_use]
    pub fn compute_content_hash(&self) -> String {
        crate::util::content_hash(self)
    }

    /// Compare two issues using sync semantics instead of raw struct equality.
    ///
    /// This ignores derived or volatile audit fields that would otherwise make
    /// semantically identical issues look different across import/export
    /// boundaries, while still comparing the full synced payload including
    /// labels, dependencies, comments, and user-visible timestamps like `due_at`.
    #[allow(clippy::too_many_lines)]
    #[must_use]
    pub fn sync_equals(&self, other: &Self) -> bool {
        if self.id != other.id
            || self.title != other.title
            || self.description != other.description
            || self.design != other.design
            || self.acceptance_criteria != other.acceptance_criteria
            || self.notes != other.notes
            || self.status != other.status
            || self.priority != other.priority
            || self.issue_type != other.issue_type
            || self.assignee != other.assignee
            || self.owner != other.owner
            || self.estimated_minutes != other.estimated_minutes
            || self.points != other.points
            || self.created_by != other.created_by
            || self.closed_at != other.closed_at
            || self.close_reason != other.close_reason
            || self.closed_by_session != other.closed_by_session
            || self.due_at != other.due_at
            || self.defer_until != other.defer_until
            || self.external_ref != other.external_ref
            || self.source_system != other.source_system
            || self.source_repo != other.source_repo
            || self.source_repo_path != other.source_repo_path
            || self.agent_context != other.agent_context
            || self.deleted_at != other.deleted_at
            || self.deleted_by != other.deleted_by
            || self.delete_reason != other.delete_reason
            || self.original_type != other.original_type
            || self.sender != other.sender
            || self.ephemeral != other.ephemeral
            || self.no_history != other.no_history
            || self.pinned != other.pinned
            || self.is_template != other.is_template
            || self.mol_type != other.mol_type
            || self.work_type != other.work_type
            || self.wisp_type != other.wisp_type
            || self.spec_id != other.spec_id
            || self.started_at != other.started_at
            || self.metadata != other.metadata
            || self.source_formula != other.source_formula
            || self.source_location != other.source_location
            || self.await_type != other.await_type
            || self.await_id != other.await_id
            || self.timeout_seconds != other.timeout_seconds
            || self.holder != other.holder
            || self.hook_bead != other.hook_bead
            || self.role_bead != other.role_bead
            || self.agent_state != other.agent_state
            || self.role_type != other.role_type
            || self.rig != other.rig
            || self.event_kind != other.event_kind
            || self.target != other.target
            || self.payload != other.payload
            || self.crystallizes != other.crystallizes
            || self.bonded_from != other.bonded_from
        {
            return false;
        }

        // Fast path for relations: if lengths differ, they can't be equal
        if self.dependencies.len() != other.dependencies.len()
            || self.comments.len() != other.comments.len()
        {
            return false;
        }

        // Compare labels (order independent)
        let mut self_labels = self.labels.clone();
        self_labels.sort_unstable();
        self_labels.dedup();
        let mut other_labels = other.labels.clone();
        other_labels.sort_unstable();
        other_labels.dedup();
        if self_labels != other_labels {
            return false;
        }

        // Compare waiters (order independent — it is a set of issue IDs)
        let mut self_waiters = self.waiters.clone();
        self_waiters.sort_unstable();
        self_waiters.dedup();
        let mut other_waiters = other.waiters.clone();
        other_waiters.sort_unstable();
        other_waiters.dedup();
        if self_waiters != other_waiters {
            return false;
        }

        // Compare dependencies (order independent)
        let mut self_deps = self.dependencies.clone();
        self_deps.sort_by(|left, right| {
            left.issue_id
                .cmp(&right.issue_id)
                .then_with(|| left.depends_on_id.cmp(&right.depends_on_id))
                .then_with(|| left.dep_type.as_str().cmp(right.dep_type.as_str()))
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.created_by.cmp(&right.created_by))
                .then_with(|| left.metadata.cmp(&right.metadata))
                .then_with(|| left.thread_id.cmp(&right.thread_id))
        });
        let mut other_deps = other.dependencies.clone();
        other_deps.sort_by(|left, right| {
            left.issue_id
                .cmp(&right.issue_id)
                .then_with(|| left.depends_on_id.cmp(&right.depends_on_id))
                .then_with(|| left.dep_type.as_str().cmp(right.dep_type.as_str()))
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.created_by.cmp(&right.created_by))
                .then_with(|| left.metadata.cmp(&right.metadata))
                .then_with(|| left.thread_id.cmp(&right.thread_id))
        });
        if self_deps != other_deps {
            return false;
        }

        // Compare comments (order independent); this is the final check.
        let mut self_comments = self.comments.clone();
        self_comments.sort_by(|left, right| {
            left.issue_id
                .cmp(&right.issue_id)
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.author.cmp(&right.author))
                .then_with(|| left.body.cmp(&right.body))
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut other_comments = other.comments.clone();
        other_comments.sort_by(|left, right| {
            left.issue_id
                .cmp(&right.issue_id)
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.author.cmp(&right.author))
                .then_with(|| left.body.cmp(&right.body))
                .then_with(|| left.id.cmp(&right.id))
        });
        self_comments == other_comments
    }

    /// Check if this issue is a tombstone that has exceeded its TTL.
    #[must_use]
    pub fn is_expired_tombstone(&self, retention_days: Option<u64>) -> bool {
        if self.status != Status::Tombstone {
            return false;
        }

        let Some(days) = retention_days else {
            return false;
        };

        if days == 0 {
            return false; // Keep forever if 0 (though usually means disabled/immediate, assume safe default)
        }

        let Some(deleted_at) = self.deleted_at else {
            return false; // Keep if deletion time is unknown
        };

        // Clamp days to a safe maximum to avoid panic in Duration::days().
        // chrono::Duration can handle up to ~292,000 years, but we'll clamp to
        // something extremely safe for an issue tracker (e.g., 1000 years).
        let max_safe_days = 365_u64 * 1000;
        let days_i64 = i64::try_from(days.min(max_safe_days)).unwrap_or(365_000);
        let expiration_time = deleted_at + chrono::Duration::days(days_i64);
        Utc::now() > expiration_time
    }
}

/// Epic completion status with child counts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct EpicStatus {
    pub epic: Issue,
    pub total_children: usize,
    pub closed_children: usize,
    pub eligible_for_close: bool,
}

/// Relationship between two issues.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Dependency {
    /// The issue that has the dependency (source).
    pub issue_id: String,

    /// The issue being depended on (target).
    pub depends_on_id: String,

    /// Type of dependency.
    #[serde(rename = "type")]
    pub dep_type: DependencyType,

    /// Creation timestamp.
    pub created_at: DateTime<Utc>,

    /// Creator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,

    /// Optional metadata (JSON).
    ///
    /// A degenerate empty (or whitespace-only) string is coerced to `None` on
    /// deserialization to tolerate legacy JSONL that wrote `"metadata":""`
    /// instead of omitting the field. See [`deserialize_optional_metadata`].
    #[serde(
        default,
        deserialize_with = "deserialize_optional_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<String>,

    /// Thread ID for conversation linking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

/// A comment on an issue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Comment {
    pub id: i64,
    pub issue_id: String,
    pub author: String,
    #[serde(rename = "text")]
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// An event in the issue's history (audit log).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Event {
    pub id: i64,
    pub issue_id: String,
    pub event_type: EventType,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Tier 1 attribution: self-reported agent name (issue #312, Layer 3
    /// capture-only). Recorded as an audit trail; never gated/enforced on.
    /// `None` when the mutating command supplied no attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Tier 1 attribution: self-reported harness identifier (capture-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Tier 1 attribution: self-reported model identifier (capture-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn status_custom_roundtrip() {
        let status: Status = serde_json::from_str("\"custom_status\"").unwrap();
        assert_eq!(status, Status::Custom("custom_status".to_string()));
        let serialized = serde_json::to_string(&status).unwrap();
        assert_eq!(serialized, "\"custom_status\"");

        let mixed_case: Status = serde_json::from_str("\"QaReview\"").unwrap();
        // Custom values are normalized to lowercase so that
        // `Custom("NEW") == Custom("new")` (EXP-001).
        assert_eq!(mixed_case, Status::Custom("qareview".to_string()));
    }

    #[test]
    fn issue_type_custom_deserialize_preserves_spelling() {
        let issue_type: IssueType = serde_json::from_str("\"Odd_Type\"").unwrap();
        // Custom values are normalized to lowercase (EXP-002).
        assert_eq!(issue_type, IssueType::Custom("odd_type".to_string()));
    }

    #[test]
    fn issue_deserialize_defaults_missing_fields() {
        let json = r#"{
            "id": "bd-123",
            "title": "Test issue",
            "status": "open",
            "priority": 2,
            "issue_type": "task",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }"#;
        let issue: Issue = serde_json::from_str(json).unwrap();
        assert!(issue.description.is_none());
        assert!(issue.labels.is_empty());
        assert!(issue.dependencies.is_empty());
        assert!(issue.comments.is_empty());
    }

    #[test]
    fn dependency_type_affects_ready_work() {
        assert!(DependencyType::Blocks.affects_ready_work());
        assert!(!DependencyType::ParentChild.affects_ready_work());
        assert!(!DependencyType::Related.affects_ready_work());
    }

    #[test]
    fn test_issue_serialization() {
        let issue = Issue {
            id: "bd-123".to_string(),
            content_hash: Some("abc".to_string()),
            title: "Test Issue".to_string(),
            description: Some("Desc".to_string()),
            design: None,
            acceptance_criteria: None,
            notes: None,
            status: Status::Open,
            priority: Priority::MEDIUM,
            issue_type: IssueType::Task,
            assignee: None,
            owner: None,
            estimated_minutes: None,
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            created_by: None,
            updated_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            closed_at: None,
            close_reason: None,
            closed_by_session: None,
            due_at: None,
            defer_until: None,
            external_ref: None,
            source_repo_path: None,
            agent_context: None,
            source_system: None,
            source_repo: None,
            deleted_at: None,
            deleted_by: None,
            delete_reason: None,
            original_type: None,
            sender: None,
            ephemeral: false,
            pinned: false,
            is_template: false,
            ..Default::default()
        };

        let json = serde_json::to_string(&issue).unwrap();
        // Check key fields
        assert!(json.contains("\"id\":\"bd-123\""));
        assert!(json.contains("\"title\":\"Test Issue\""));
        assert!(json.contains("\"status\":\"open\""));
        assert!(json.contains("\"priority\":2"));
        assert!(json.contains("\"issue_type\":\"task\""));
        // Check omission
        assert!(!json.contains("content_hash"));
        assert!(!json.contains("design"));
        assert!(!json.contains("labels")); // empty vec skipped
    }

    #[test]
    fn test_priority_serialization() {
        let p = Priority::CRITICAL;
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, "0");
    }

    #[test]
    fn test_dependency_type_serialization() {
        let d = DependencyType::Blocks;
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(json, "\"blocks\"");

        let d = DependencyType::ParentChild;
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(json, "\"parent-child\"");
    }

    #[test]
    fn test_event_type_serialization() {
        let e = EventType::StatusChanged;
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, "\"status_changed\"");

        let e = EventType::Custom("foobar".to_string());
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, "\"foobar\"");
    }

    // ========================================================================
    // STATUS ENUM TESTS
    // ========================================================================

    #[test]
    fn test_status_from_str_open() {
        assert_eq!(Status::from_str("open").unwrap(), Status::Open);
        assert_eq!(Status::from_str("OPEN").unwrap(), Status::Open);
        assert_eq!(Status::from_str("Open").unwrap(), Status::Open);
    }

    #[test]
    fn test_status_from_str_in_progress() {
        assert_eq!(Status::from_str("in_progress").unwrap(), Status::InProgress);
        assert_eq!(Status::from_str("IN_PROGRESS").unwrap(), Status::InProgress);
        assert_eq!(Status::from_str("inprogress").unwrap(), Status::InProgress);
    }

    #[test]
    fn test_status_from_str_blocked() {
        assert_eq!(Status::from_str("blocked").unwrap(), Status::Blocked);
        assert_eq!(Status::from_str("BLOCKED").unwrap(), Status::Blocked);
    }

    #[test]
    fn test_status_from_str_deferred() {
        assert_eq!(Status::from_str("deferred").unwrap(), Status::Deferred);
        assert_eq!(Status::from_str("DEFERRED").unwrap(), Status::Deferred);
    }

    #[test]
    fn test_status_from_str_closed() {
        assert_eq!(Status::from_str("closed").unwrap(), Status::Closed);
        assert_eq!(Status::from_str("CLOSED").unwrap(), Status::Closed);
    }

    #[test]
    fn test_status_from_str_tombstone() {
        assert_eq!(Status::from_str("tombstone").unwrap(), Status::Tombstone);
        assert_eq!(Status::from_str("TOMBSTONE").unwrap(), Status::Tombstone);
    }

    #[test]
    fn test_status_from_str_pinned() {
        assert_eq!(Status::from_str("pinned").unwrap(), Status::Pinned);
        assert_eq!(Status::from_str("PINNED").unwrap(), Status::Pinned);
    }

    #[test]
    fn test_status_from_str_hooked() {
        assert_eq!(Status::from_str("hooked").unwrap(), Status::Hooked);
        assert_eq!(Status::from_str("HOOKED").unwrap(), Status::Hooked);
    }

    #[test]
    fn test_status_from_str_unknown_becomes_custom() {
        let result = Status::from_str("invalid_status").unwrap();
        assert_eq!(result, Status::Custom("invalid_status".to_string()));

        let mixed_case = Status::from_str("QaReview").unwrap();
        // Custom values are normalized to lowercase (EXP-001).
        assert_eq!(mixed_case, Status::Custom("qareview".to_string()));
    }

    #[test]
    fn test_status_display() {
        assert_eq!(Status::Open.to_string(), "open");
        assert_eq!(Status::InProgress.to_string(), "in_progress");
        assert_eq!(Status::Blocked.to_string(), "blocked");
        assert_eq!(Status::Deferred.to_string(), "deferred");
        assert_eq!(Status::Closed.to_string(), "closed");
        assert_eq!(Status::Tombstone.to_string(), "tombstone");
        assert_eq!(Status::Pinned.to_string(), "pinned");
        assert_eq!(Status::Hooked.to_string(), "hooked");
        assert_eq!(Status::Custom("custom".to_string()).to_string(), "custom");
    }

    #[test]
    fn test_status_is_terminal() {
        assert!(Status::Closed.is_terminal());
        assert!(Status::Tombstone.is_terminal());
        assert!(!Status::Open.is_terminal());
        assert!(!Status::InProgress.is_terminal());
        assert!(!Status::Blocked.is_terminal());
        assert!(!Status::Deferred.is_terminal());
        assert!(!Status::Pinned.is_terminal());
        assert!(!Status::Hooked.is_terminal());
        assert!(!Status::Custom("custom".to_string()).is_terminal());
    }

    #[test]
    fn test_status_is_active() {
        assert!(Status::Open.is_active());
        assert!(Status::InProgress.is_active());
        assert!(Status::Hooked.is_active());
        assert!(!Status::Blocked.is_active());
        assert!(!Status::Deferred.is_active());
        assert!(!Status::Closed.is_active());
        assert!(!Status::Tombstone.is_active());
        assert!(!Status::Pinned.is_active());
        assert!(!Status::Custom("custom".to_string()).is_active());
    }

    #[test]
    fn test_status_as_str() {
        assert_eq!(Status::Open.as_str(), "open");
        assert_eq!(Status::InProgress.as_str(), "in_progress");
        assert_eq!(Status::Blocked.as_str(), "blocked");
        assert_eq!(Status::Deferred.as_str(), "deferred");
        assert_eq!(Status::Closed.as_str(), "closed");
        assert_eq!(Status::Tombstone.as_str(), "tombstone");
        assert_eq!(Status::Pinned.as_str(), "pinned");
        assert_eq!(Status::Hooked.as_str(), "hooked");
        assert_eq!(
            Status::Custom("my_status".to_string()).as_str(),
            "my_status"
        );
    }

    // ========================================================================
    // PRIORITY TESTS
    // ========================================================================

    #[test]
    fn test_priority_from_str_with_p_prefix() {
        assert_eq!(Priority::from_str("P0").unwrap(), Priority::CRITICAL);
        assert_eq!(Priority::from_str("P1").unwrap(), Priority::HIGH);
        assert_eq!(Priority::from_str("P2").unwrap(), Priority::MEDIUM);
        assert_eq!(Priority::from_str("P3").unwrap(), Priority::LOW);
        assert_eq!(Priority::from_str("P4").unwrap(), Priority::BACKLOG);
    }

    #[test]
    fn test_priority_from_str_lowercase_p_prefix() {
        assert_eq!(Priority::from_str("p0").unwrap(), Priority::CRITICAL);
        assert_eq!(Priority::from_str("p1").unwrap(), Priority::HIGH);
        assert_eq!(Priority::from_str("p2").unwrap(), Priority::MEDIUM);
        assert_eq!(Priority::from_str("p3").unwrap(), Priority::LOW);
        assert_eq!(Priority::from_str("p4").unwrap(), Priority::BACKLOG);
    }

    #[test]
    fn test_priority_from_str_without_prefix() {
        assert_eq!(Priority::from_str("0").unwrap(), Priority::CRITICAL);
        assert_eq!(Priority::from_str("1").unwrap(), Priority::HIGH);
        assert_eq!(Priority::from_str("2").unwrap(), Priority::MEDIUM);
        assert_eq!(Priority::from_str("3").unwrap(), Priority::LOW);
        assert_eq!(Priority::from_str("4").unwrap(), Priority::BACKLOG);
    }

    #[test]
    fn test_priority_from_str_invalid_too_high() {
        let result = Priority::from_str("5");
        assert!(result.is_err());
        let result = Priority::from_str("P5");
        assert!(result.is_err());
    }

    #[test]
    fn test_priority_from_str_invalid_negative() {
        let result = Priority::from_str("-1");
        assert!(result.is_err());
    }

    #[test]
    fn test_priority_from_str_invalid_text() {
        let result = Priority::from_str("high");
        assert!(result.is_err());
        let result = Priority::from_str("critical");
        assert!(result.is_err());
    }

    #[test]
    fn test_priority_display() {
        assert_eq!(Priority::CRITICAL.to_string(), "P0");
        assert_eq!(Priority::HIGH.to_string(), "P1");
        assert_eq!(Priority::MEDIUM.to_string(), "P2");
        assert_eq!(Priority::LOW.to_string(), "P3");
        assert_eq!(Priority::BACKLOG.to_string(), "P4");
    }

    #[test]
    fn test_priority_ordering() {
        assert!(Priority::CRITICAL < Priority::HIGH);
        assert!(Priority::HIGH < Priority::MEDIUM);
        assert!(Priority::MEDIUM < Priority::LOW);
        assert!(Priority::LOW < Priority::BACKLOG);
    }

    #[test]
    fn test_priority_default() {
        let p = Priority::default();
        assert_eq!(p, Priority(2));
    }

    // ========================================================================
    // ISSUE TYPE TESTS
    // ========================================================================

    #[test]
    fn test_issue_type_from_str_all_variants() {
        // Only these 5 types are valid via FromStr for bd conformance
        assert_eq!(IssueType::from_str("task").unwrap(), IssueType::Task);
        assert_eq!(IssueType::from_str("bug").unwrap(), IssueType::Bug);
        assert_eq!(IssueType::from_str("feature").unwrap(), IssueType::Feature);
        assert_eq!(IssueType::from_str("epic").unwrap(), IssueType::Epic);
        assert_eq!(IssueType::from_str("chore").unwrap(), IssueType::Chore);
        // docs and question are now accepted
        assert_eq!(IssueType::from_str("docs").unwrap(), IssueType::Docs);
        assert_eq!(
            IssueType::from_str("question").unwrap(),
            IssueType::Question
        );
    }

    #[test]
    fn test_issue_type_from_str_case_insensitive() {
        assert_eq!(IssueType::from_str("TASK").unwrap(), IssueType::Task);
        assert_eq!(IssueType::from_str("BUG").unwrap(), IssueType::Bug);
        assert_eq!(IssueType::from_str("Feature").unwrap(), IssueType::Feature);
    }

    #[test]
    fn test_issue_type_from_str_custom_accepted() {
        // Custom/unknown types are accepted as IssueType::Custom
        let result = IssueType::from_str("custom_type");
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            IssueType::Custom("custom_type".to_string())
        );

        let mixed_case = IssueType::from_str("Odd_Type").unwrap();
        // Custom values are normalized to lowercase (EXP-002).
        assert_eq!(mixed_case, IssueType::Custom("odd_type".to_string()));
    }

    #[test]
    fn test_issue_type_display() {
        assert_eq!(IssueType::Task.to_string(), "task");
        assert_eq!(IssueType::Bug.to_string(), "bug");
        assert_eq!(IssueType::Feature.to_string(), "feature");
        assert_eq!(IssueType::Epic.to_string(), "epic");
        assert_eq!(IssueType::Chore.to_string(), "chore");
        assert_eq!(IssueType::Docs.to_string(), "docs");
        assert_eq!(IssueType::Question.to_string(), "question");
        assert_eq!(
            IssueType::Custom("my_type".to_string()).to_string(),
            "my_type"
        );
    }

    #[test]
    fn test_issue_type_as_str() {
        assert_eq!(IssueType::Task.as_str(), "task");
        assert_eq!(IssueType::Bug.as_str(), "bug");
        assert_eq!(IssueType::Feature.as_str(), "feature");
        assert_eq!(IssueType::Epic.as_str(), "epic");
        assert_eq!(IssueType::Chore.as_str(), "chore");
        assert_eq!(IssueType::Docs.as_str(), "docs");
        assert_eq!(IssueType::Question.as_str(), "question");
        assert_eq!(IssueType::Custom("custom".to_string()).as_str(), "custom");
    }

    #[test]
    fn test_issue_type_default() {
        assert_eq!(IssueType::default(), IssueType::Task);
    }

    // ========================================================================
    // DEPENDENCY TYPE TESTS
    // ========================================================================

    #[test]
    fn test_dependency_type_from_str_all_variants() {
        assert_eq!(
            DependencyType::from_str("blocks").unwrap(),
            DependencyType::Blocks
        );
        assert_eq!(
            DependencyType::from_str("parent-child").unwrap(),
            DependencyType::ParentChild
        );
        assert_eq!(
            DependencyType::from_str("conditional-blocks").unwrap(),
            DependencyType::ConditionalBlocks
        );
        assert_eq!(
            DependencyType::from_str("waits-for").unwrap(),
            DependencyType::WaitsFor
        );
        assert_eq!(
            DependencyType::from_str("related").unwrap(),
            DependencyType::Related
        );
        assert_eq!(
            DependencyType::from_str("discovered-from").unwrap(),
            DependencyType::DiscoveredFrom
        );
        assert_eq!(
            DependencyType::from_str("replies-to").unwrap(),
            DependencyType::RepliesTo
        );
        assert_eq!(
            DependencyType::from_str("relates-to").unwrap(),
            DependencyType::RelatesTo
        );
        assert_eq!(
            DependencyType::from_str("duplicates").unwrap(),
            DependencyType::Duplicates
        );
        assert_eq!(
            DependencyType::from_str("supersedes").unwrap(),
            DependencyType::Supersedes
        );
        assert_eq!(
            DependencyType::from_str("caused-by").unwrap(),
            DependencyType::CausedBy
        );
    }

    #[test]
    fn test_dependency_type_from_str_custom() {
        let result = DependencyType::from_str("my-custom-dep").unwrap();
        assert_eq!(result, DependencyType::Custom("my-custom-dep".to_string()));
    }

    #[test]
    fn test_dependency_type_is_blocking() {
        assert!(DependencyType::Blocks.is_blocking());
        assert!(!DependencyType::ParentChild.is_blocking());
        assert!(!DependencyType::ConditionalBlocks.is_blocking());
        assert!(!DependencyType::WaitsFor.is_blocking());
        assert!(!DependencyType::Related.is_blocking());
        assert!(!DependencyType::DiscoveredFrom.is_blocking());
        assert!(!DependencyType::RepliesTo.is_blocking());
        assert!(!DependencyType::RelatesTo.is_blocking());
        assert!(!DependencyType::Duplicates.is_blocking());
        assert!(!DependencyType::Supersedes.is_blocking());
        assert!(!DependencyType::CausedBy.is_blocking());
        assert!(!DependencyType::Custom("custom".to_string()).is_blocking());
    }

    #[test]
    fn test_dependency_type_affects_ready_work_all() {
        assert!(DependencyType::Blocks.affects_ready_work());
        assert!(!DependencyType::ParentChild.affects_ready_work());
        assert!(DependencyType::ConditionalBlocks.affects_ready_work());
        assert!(DependencyType::WaitsFor.affects_ready_work());
        assert!(!DependencyType::Related.affects_ready_work());
        assert!(!DependencyType::DiscoveredFrom.affects_ready_work());
        assert!(!DependencyType::RepliesTo.affects_ready_work());
        assert!(!DependencyType::RelatesTo.affects_ready_work());
        assert!(!DependencyType::Duplicates.affects_ready_work());
        assert!(!DependencyType::Supersedes.affects_ready_work());
        assert!(!DependencyType::CausedBy.affects_ready_work());
        assert!(!DependencyType::Custom("custom".to_string()).affects_ready_work());
    }

    #[test]
    fn test_dependency_type_display() {
        assert_eq!(DependencyType::Blocks.to_string(), "blocks");
        assert_eq!(DependencyType::ParentChild.to_string(), "parent-child");
        assert_eq!(
            DependencyType::ConditionalBlocks.to_string(),
            "conditional-blocks"
        );
        assert_eq!(DependencyType::WaitsFor.to_string(), "waits-for");
        assert_eq!(DependencyType::Related.to_string(), "related");
        assert_eq!(
            DependencyType::DiscoveredFrom.to_string(),
            "discovered-from"
        );
        assert_eq!(DependencyType::RepliesTo.to_string(), "replies-to");
        assert_eq!(DependencyType::RelatesTo.to_string(), "relates-to");
        assert_eq!(DependencyType::Duplicates.to_string(), "duplicates");
        assert_eq!(DependencyType::Supersedes.to_string(), "supersedes");
        assert_eq!(DependencyType::CausedBy.to_string(), "caused-by");
        assert_eq!(
            DependencyType::Custom("custom".to_string()).to_string(),
            "custom"
        );
    }

    // ========================================================================
    // ISSUE CONTENT HASH TESTS
    // ========================================================================

    fn create_test_issue() -> Issue {
        Issue {
            id: "bd-test".to_string(),
            content_hash: None,
            title: "Test Title".to_string(),
            description: Some("Test Description".to_string()),
            design: None,
            acceptance_criteria: None,
            notes: None,
            status: Status::Open,
            priority: Priority::MEDIUM,
            issue_type: IssueType::Task,
            assignee: None,
            owner: None,
            estimated_minutes: None,
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            created_by: None,
            updated_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            closed_at: None,
            close_reason: None,
            closed_by_session: None,
            due_at: None,
            defer_until: None,
            source_repo_path: None,
            agent_context: None,
            external_ref: None,
            source_system: None,
            source_repo: None,
            deleted_at: None,
            deleted_by: None,
            delete_reason: None,
            original_type: None,
            sender: None,
            ephemeral: false,
            pinned: false,
            is_template: false,
            ..Default::default()
        }
    }

    #[test]
    fn test_issue_content_hash_deterministic() {
        let issue1 = create_test_issue();
        let issue2 = create_test_issue();

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_eq!(hash1, hash2, "Same content should produce same hash");
        assert!(!hash1.is_empty(), "Hash should not be empty");
    }

    #[test]
    fn test_issue_content_hash_changes_on_title_update() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.title = "Different Title".to_string();

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_ne!(
            hash1, hash2,
            "Different title should produce different hash"
        );
    }

    #[test]
    fn test_issue_content_hash_changes_on_description_update() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.description = Some("Different Description".to_string());

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_ne!(
            hash1, hash2,
            "Different description should produce different hash"
        );
    }

    #[test]
    fn test_issue_content_hash_changes_on_status_update() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.status = Status::Closed;

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_ne!(
            hash1, hash2,
            "Different status should produce different hash"
        );
    }

    #[test]
    fn test_issue_content_hash_changes_on_priority_update() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.priority = Priority::CRITICAL;

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_ne!(
            hash1, hash2,
            "Different priority should produce different hash"
        );
    }

    #[test]
    fn test_issue_content_hash_unchanged_by_timestamps() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.created_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        issue2.updated_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_eq!(hash1, hash2, "Different timestamps should NOT change hash");
    }

    #[test]
    fn test_issue_content_hash_unchanged_by_id() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.id = "bd-different".to_string();

        let hash1 = issue1.compute_content_hash();
        let hash2 = issue2.compute_content_hash();

        assert_eq!(hash1, hash2, "Different ID should NOT change hash");
    }

    #[test]
    fn test_issue_sync_equals_ignores_audit_timestamps_and_relation_order() {
        let mut issue1 = create_test_issue();
        issue1.labels = vec!["backend".to_string(), "bug".to_string()];
        issue1.dependencies = vec![
            Dependency {
                issue_id: issue1.id.clone(),
                depends_on_id: "bd-parent".to_string(),
                dep_type: DependencyType::Blocks,
                created_at: Utc.timestamp_opt(1_700_000_100, 0).unwrap(),
                created_by: Some("alice".to_string()),
                metadata: Some("{\"source\":\"cli\"}".to_string()),
                thread_id: Some("br-1".to_string()),
            },
            Dependency {
                issue_id: issue1.id.clone(),
                depends_on_id: "bd-epic".to_string(),
                dep_type: DependencyType::ParentChild,
                created_at: Utc.timestamp_opt(1_700_000_200, 0).unwrap(),
                created_by: Some("alice".to_string()),
                metadata: None,
                thread_id: None,
            },
        ];
        issue1.comments = vec![
            Comment {
                id: 2,
                issue_id: issue1.id.clone(),
                author: "alice".to_string(),
                body: "second".to_string(),
                created_at: Utc.timestamp_opt(1_700_000_200, 0).unwrap(),
            },
            Comment {
                id: 1,
                issue_id: issue1.id.clone(),
                author: "alice".to_string(),
                body: "first".to_string(),
                created_at: Utc.timestamp_opt(1_700_000_100, 0).unwrap(),
            },
        ];

        let mut issue2 = issue1.clone();
        issue2.created_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        issue2.updated_at = Utc.timestamp_opt(1_800_000_500, 0).unwrap();
        issue2.labels.reverse();
        issue2.dependencies.reverse();
        issue2.comments.reverse();
        issue2.content_hash = Some("stale-hash".to_string());

        assert!(issue1.sync_equals(&issue2));
        assert!(issue2.sync_equals(&issue1));
    }

    #[test]
    fn test_issue_sync_equals_detects_semantic_changes() {
        let issue1 = create_test_issue();
        let mut issue2 = create_test_issue();
        issue2.due_at = Some(Utc.timestamp_opt(1_800_000_000, 0).unwrap());

        assert!(!issue1.sync_equals(&issue2));
    }

    #[test]
    fn test_issue_sync_equals_detects_source_repo_path_changes() {
        let mut issue1 = create_test_issue();
        issue1.source_repo = Some("widget_engine".to_string());
        issue1.source_repo_path = Some("/data/projects/widget_engine".to_string());

        let mut issue2 = issue1.clone();
        issue2.source_repo_path = Some("/data/projects/alternate/widget_engine".to_string());

        assert!(!issue1.sync_equals(&issue2));
        assert!(!issue2.sync_equals(&issue1));
    }

    #[test]
    fn test_issue_sync_equals_treats_duplicate_labels_as_equivalent() {
        let mut issue1 = create_test_issue();
        issue1.labels = vec![
            "backend".to_string(),
            "backend".to_string(),
            "urgent".to_string(),
        ];

        let mut issue2 = create_test_issue();
        issue2.labels = vec!["urgent".to_string(), "backend".to_string()];

        assert!(issue1.sync_equals(&issue2));
        assert!(issue2.sync_equals(&issue1));
    }

    #[test]
    fn test_issue_sync_equals_detects_previously_ignored_field_changes() {
        // Regression: sync_equals used to compare only ~30 of the ~60 synced
        // fields, so remote-only edits to fields like `agent_context`,
        // `metadata`, or gate fields were silently dropped during merge.
        let mut issue1 = create_test_issue();
        issue1.agent_context = Some("{\"constraints\":[\"no-foo\"]}".to_string());
        issue1.metadata = Some("{\"k\":\"v\"}".to_string());
        issue1.no_history = true;
        issue1.mol_type = MolType::Swarm;
        issue1.work_type = WorkType::Mutex;
        issue1.wisp_type = WispType::Heartbeat;
        issue1.spec_id = Some("proj.comp".to_string());
        issue1.started_at = Some(Utc.timestamp_opt(1_700_000_000, 0).unwrap());
        issue1.source_formula = Some("f(x)".to_string());
        issue1.source_location = Some("src/lib.rs:10".to_string());
        issue1.await_type = Some("gate".to_string());
        issue1.await_id = Some("br-gate".to_string());
        issue1.timeout_seconds = Some(60);
        issue1.holder = Some("agent-1".to_string());
        issue1.hook_bead = Some("br-hook".to_string());
        issue1.role_bead = Some("br-role".to_string());
        issue1.agent_state = Some("running".to_string());
        issue1.role_type = Some("worker".to_string());
        issue1.rig = Some("rig-a".to_string());
        issue1.event_kind = Some("ping".to_string());
        issue1.target = Some("br-target".to_string());
        issue1.payload = Some("{}".to_string());
        issue1.crystallizes = true;
        issue1.bonded_from = vec![BondRef {
            source_id: "br-src".to_string(),
            bond_type: "sequential".to_string(),
            bond_point: None,
        }];
        issue1.waiters = vec!["br-waiter".to_string()];

        let issue2 = issue1.clone();
        assert!(issue1.sync_equals(&issue2));

        // Each previously-ignored field must now be detected. The mutators
        // are non-capturing, so plain `fn` pointers suffice.
        type FieldMutator = fn(&mut Issue);
        let cases: Vec<(&str, FieldMutator)> = vec![
            ("agent_context", |i| i.agent_context = None),
            ("metadata", |i| i.metadata = None),
            ("no_history", |i| i.no_history = false),
            ("spec_id", |i| i.spec_id = None),
            ("started_at", |i| i.started_at = None),
            ("source_formula", |i| i.source_formula = None),
            ("source_location", |i| i.source_location = None),
            ("await_type", |i| i.await_type = None),
            ("await_id", |i| i.await_id = None),
            ("timeout_seconds", |i| i.timeout_seconds = None),
            ("holder", |i| i.holder = None),
            ("hook_bead", |i| i.hook_bead = None),
            ("role_bead", |i| i.role_bead = None),
            ("agent_state", |i| i.agent_state = None),
            ("role_type", |i| i.role_type = None),
            ("rig", |i| i.rig = None),
            ("event_kind", |i| i.event_kind = None),
            ("target", |i| i.target = None),
            ("payload", |i| i.payload = None),
            ("crystallizes", |i| i.crystallizes = false),
            ("bonded_from", |i| i.bonded_from.clear()),
            ("waiters", |i| i.waiters.clear()),
        ];
        for (field, mutate) in cases {
            let mut changed = issue1.clone();
            mutate(&mut changed);
            assert!(
                !issue1.sync_equals(&changed),
                "sync_equals must detect change to {field}"
            );
        }
        // Type enums too.
        let mut changed_type = issue1.clone();
        changed_type.mol_type = MolType::default();
        assert!(!issue1.sync_equals(&changed_type));
        let mut changed_work = issue1.clone();
        changed_work.work_type = WorkType::default();
        assert!(!issue1.sync_equals(&changed_work));
        let mut changed_wisp = issue1.clone();
        changed_wisp.wisp_type = WispType::default();
        assert!(!issue1.sync_equals(&changed_wisp));
        // Sanity: issue2 untouched still equal.
        assert!(issue1.sync_equals(&issue2));
    }

    // ========================================================================
    // ISSUE TOMBSTONE TESTS
    // ========================================================================

    #[test]
    fn test_is_expired_tombstone_not_tombstone() {
        let issue = create_test_issue();
        assert!(!issue.is_expired_tombstone(Some(30)));
    }

    #[test]
    fn test_is_expired_tombstone_no_retention() {
        let mut issue = create_test_issue();
        issue.status = Status::Tombstone;
        issue.deleted_at = Some(Utc::now() - chrono::Duration::days(100));
        assert!(!issue.is_expired_tombstone(None));
    }

    #[test]
    fn test_is_expired_tombstone_zero_retention() {
        let mut issue = create_test_issue();
        issue.status = Status::Tombstone;
        issue.deleted_at = Some(Utc::now() - chrono::Duration::days(100));
        assert!(!issue.is_expired_tombstone(Some(0)));
    }

    #[test]
    fn test_is_expired_tombstone_no_deleted_at() {
        let mut issue = create_test_issue();
        issue.status = Status::Tombstone;
        assert!(!issue.is_expired_tombstone(Some(30)));
    }

    #[test]
    fn test_is_expired_tombstone_not_expired() {
        let mut issue = create_test_issue();
        issue.status = Status::Tombstone;
        issue.deleted_at = Some(Utc::now() - chrono::Duration::days(10));
        assert!(!issue.is_expired_tombstone(Some(30)));
    }

    #[test]
    fn test_is_expired_tombstone_expired() {
        let mut issue = create_test_issue();
        issue.status = Status::Tombstone;
        issue.deleted_at = Some(Utc::now() - chrono::Duration::days(40));
        assert!(issue.is_expired_tombstone(Some(30)));
    }

    // ========================================================================
    // EVENT TYPE TESTS
    // ========================================================================

    #[test]
    fn test_event_type_as_str() {
        assert_eq!(EventType::Created.as_str(), "created");
        assert_eq!(EventType::Updated.as_str(), "updated");
        assert_eq!(EventType::StatusChanged.as_str(), "status_changed");
        assert_eq!(EventType::PriorityChanged.as_str(), "priority_changed");
        assert_eq!(EventType::AssigneeChanged.as_str(), "assignee_changed");
        assert_eq!(EventType::Commented.as_str(), "commented");
        assert_eq!(EventType::Closed.as_str(), "closed");
        assert_eq!(EventType::Reopened.as_str(), "reopened");
        assert_eq!(EventType::DependencyAdded.as_str(), "dependency_added");
        assert_eq!(EventType::DependencyRemoved.as_str(), "dependency_removed");
        assert_eq!(EventType::LabelAdded.as_str(), "label_added");
        assert_eq!(EventType::LabelRemoved.as_str(), "label_removed");
        assert_eq!(EventType::Compacted.as_str(), "compacted");
        assert_eq!(EventType::Deleted.as_str(), "deleted");
        assert_eq!(EventType::Restored.as_str(), "restored");
        assert_eq!(
            EventType::Custom("my_event".to_string()).as_str(),
            "my_event"
        );
    }

    #[test]
    fn test_event_type_deserialize_all() {
        let events = [
            ("\"created\"", EventType::Created),
            ("\"updated\"", EventType::Updated),
            ("\"status_changed\"", EventType::StatusChanged),
            ("\"priority_changed\"", EventType::PriorityChanged),
            ("\"assignee_changed\"", EventType::AssigneeChanged),
            ("\"commented\"", EventType::Commented),
            ("\"closed\"", EventType::Closed),
            ("\"reopened\"", EventType::Reopened),
            ("\"dependency_added\"", EventType::DependencyAdded),
            ("\"dependency_removed\"", EventType::DependencyRemoved),
            ("\"label_added\"", EventType::LabelAdded),
            ("\"label_removed\"", EventType::LabelRemoved),
            ("\"compacted\"", EventType::Compacted),
            ("\"deleted\"", EventType::Deleted),
            ("\"restored\"", EventType::Restored),
        ];

        for (json, expected) in events {
            let result: EventType = serde_json::from_str(json).unwrap();
            assert_eq!(result, expected, "Failed to deserialize {json}");
        }
    }

    #[test]
    fn test_event_type_deserialize_custom() {
        let result: EventType = serde_json::from_str("\"my_custom_event\"").unwrap();
        assert_eq!(result, EventType::Custom("my_custom_event".to_string()));
    }

    // ========================================================================
    // COMMENT TESTS
    // ========================================================================

    #[test]
    fn test_comment_serialization_roundtrip() {
        let comment = Comment {
            id: 123,
            issue_id: "bd-abc".to_string(),
            author: "testuser".to_string(),
            body: "This is a comment".to_string(),
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
        };

        let json = serde_json::to_string(&comment).unwrap();
        let deserialized: Comment = serde_json::from_str(&json).unwrap();

        assert_eq!(comment, deserialized);
    }

    #[test]
    fn test_comment_text_field_renamed() {
        let json = r#"{"id":1,"issue_id":"bd-123","author":"user","text":"comment body","created_at":"2026-01-01T00:00:00Z"}"#;
        let comment: Comment = serde_json::from_str(json).unwrap();
        assert_eq!(comment.body, "comment body");
    }

    // ========================================================================
    // DEPENDENCY TESTS
    // ========================================================================

    #[test]
    fn test_dependency_serialization_roundtrip() {
        let dep = Dependency {
            issue_id: "bd-abc".to_string(),
            depends_on_id: "bd-xyz".to_string(),
            dep_type: DependencyType::Blocks,
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            created_by: Some("testuser".to_string()),
            metadata: None,
            thread_id: None,
        };

        let json = serde_json::to_string(&dep).unwrap();
        let deserialized: Dependency = serde_json::from_str(&json).unwrap();

        assert_eq!(dep, deserialized);
    }

    #[test]
    fn test_dependency_type_field_renamed() {
        let json = r#"{"issue_id":"bd-1","depends_on_id":"bd-2","type":"blocks","created_at":"2026-01-01T00:00:00Z"}"#;
        let dep: Dependency = serde_json::from_str(json).unwrap();
        assert_eq!(dep.dep_type, DependencyType::Blocks);
    }

    #[test]
    fn dependency_empty_string_metadata_coerced_to_none() {
        // Regression for issue #323: legacy JSONL serialized absent dependency
        // metadata as `"metadata":""`, which is not valid JSON. Deserialization
        // must tolerate it by coercing the degenerate empty string to `None`
        // (lossless: the import path materializes `None` as `"{}"`).
        let json = r#"{
            "issue_id": "example-1",
            "depends_on_id": "example-0",
            "type": "blocks",
            "created_at": "2026-01-01T00:00:00Z",
            "created_by": "user",
            "metadata": "",
            "thread_id": ""
        }"#;
        let dep: Dependency = serde_json::from_str(json).expect("empty metadata must deserialize");
        assert_eq!(
            dep.metadata, None,
            "empty-string metadata should become None"
        );
        // thread_id intentionally has no coercion: only `metadata` is parsed as
        // JSON downstream, so only it needs the empty-string tolerance.
    }

    #[test]
    fn dependency_whitespace_metadata_coerced_to_none() {
        let json = r#"{"issue_id":"a","depends_on_id":"b","type":"blocks","created_at":"2026-01-01T00:00:00Z","metadata":"   "}"#;
        let dep: Dependency = serde_json::from_str(json).unwrap();
        assert_eq!(dep.metadata, None);
    }

    #[test]
    fn dependency_real_metadata_preserved() {
        // Genuine JSON metadata must round-trip unchanged (no data loss).
        let json = r#"{"issue_id":"a","depends_on_id":"b","type":"blocks","created_at":"2026-01-01T00:00:00Z","metadata":"{\"k\":\"v\"}"}"#;
        let dep: Dependency = serde_json::from_str(json).unwrap();
        assert_eq!(dep.metadata.as_deref(), Some(r#"{"k":"v"}"#));
        // And it survives a serialize round-trip.
        let reser = serde_json::to_string(&dep).unwrap();
        let dep2: Dependency = serde_json::from_str(&reser).unwrap();
        assert_eq!(dep, dep2);
    }

    // ========================================================================
    // EVENT TESTS
    // ========================================================================

    #[test]
    fn test_event_serialization_roundtrip() {
        let event = Event {
            id: 456,
            issue_id: "bd-abc".to_string(),
            event_type: EventType::StatusChanged,
            actor: "testuser".to_string(),
            old_value: Some("open".to_string()),
            new_value: Some("closed".to_string()),
            comment: None,
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            agent_name: Some("agent-1".to_string()),
            harness: Some("codex-cli".to_string()),
            model: Some("opus-4".to_string()),
        };

        let json = serde_json::to_string(&event).unwrap();
        let deserialized: Event = serde_json::from_str(&json).unwrap();

        assert_eq!(event, deserialized);
    }

    // ========================================================================
    // EPIC STATUS TESTS
    // ========================================================================

    #[test]
    fn test_epic_status_serialization() {
        let epic_status = EpicStatus {
            epic: create_test_issue(),
            total_children: 10,
            closed_children: 7,
            eligible_for_close: false,
        };

        let json = serde_json::to_string(&epic_status).unwrap();
        assert!(json.contains("\"total_children\":10"));
        assert!(json.contains("\"closed_children\":7"));
        assert!(json.contains("\"eligible_for_close\":false"));
    }
}
