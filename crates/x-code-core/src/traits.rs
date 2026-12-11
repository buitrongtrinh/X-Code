//! Core traits separating harness representation, text parsing/serialization,
//! IR conversion, and on-disk discovery/persistence.

use std::fmt;

use chrono::{DateTime, Utc};

use crate::error::Result;
use crate::handoff::{self, HandoffPolicy};
use crate::harness::HarnessId;
use crate::ir::{Message, Meta};

/// A transcript parameterized by its harness representation `H`.
pub struct Transcript<H: Harness = Common> {
    pub meta: Meta,
    pub body: H::Body,
}

impl<H: Harness> Transcript<H> {
    #[must_use]
    pub const fn new(meta: Meta, body: H::Body) -> Self {
        Self { meta, body }
    }
}

impl<H: Harness> Clone for Transcript<H>
where
    H::Body: Clone,
{
    fn clone(&self) -> Self {
        Self {
            meta: self.meta.clone(),
            body: self.body.clone(),
        }
    }
}

impl<H: Harness> fmt::Debug for Transcript<H>
where
    H::Body: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transcript")
            .field("harness", &H::NAME)
            .field("meta", &self.meta)
            .field("body", &self.body)
            .finish()
    }
}

impl<H: Harness> PartialEq for Transcript<H>
where
    H::Body: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.meta == other.meta && self.body == other.body
    }
}

/// Marker trait describing a transcript format and its native body type.
pub trait Harness {
    const NAME: &'static str;
    type Body;
}

/// Canonical IR marker (`Transcript<Common>` has `Body = Vec<Message>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Common;

impl Harness for Common {
    const NAME: &'static str = "common";
    type Body = Vec<Message>;
}

/// Parses native text (JSONL or JSON) into a typed native [`Transcript<Self>`]
/// without touching the filesystem or database.
pub trait TextParser: Harness + Sized {
    fn from_text(text: &str) -> Result<Transcript<Self>>;
}

/// Renders a typed native [`Transcript<Self>`] back into its wire text format.
pub trait TextSerializer: Harness + Sized {
    fn to_text(transcript: &Transcript<Self>) -> Result<String>;
}

/// Converts a native [`Transcript<Self>`] into canonical [`Transcript<Common>`].
pub trait ToCommon: Harness + Sized {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>>;
}

/// Builds a native [`Transcript<Self>`] from canonical [`Transcript<Common>`].
pub trait FromCommon: Harness + Sized {
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>>;
}

/// Metadata entry returned by [`SessionReader::discover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered<R> {
    pub harness: HarnessId,
    pub meta: Meta,
    pub updated_at: Option<DateTime<Utc>>,
    pub reference: R,
}

/// Outcome of persisting a session via [`SessionWriter::save`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved<R> {
    /// New session identifier recognized by the target harness.
    pub id: String,
    /// Storage locator (path or database ID) where the session was written.
    pub reference: R,
}

/// Read-side storage abstraction for discovering and loading local sessions.
pub trait SessionReader {
    type H: Harness + ToCommon;
    type Ref;

    /// Cheap metadata scan without parsing full conversation payloads.
    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>>;

    /// Loads and parses a single session into its native representation.
    fn load(&self, reference: &Self::Ref) -> Result<Transcript<Self::H>>;

    /// Convenience helper: loads a native session and converts it into
    /// canonical IR.
    fn load_common(&self, reference: &Self::Ref) -> Result<Transcript<Common>> {
        let native = self.load(reference)?;
        Self::H::to_common(&native)
    }
}

/// Write-side storage abstraction for persisting new native sessions
/// non-destructively.
pub trait SessionWriter {
    type H: Harness + FromCommon;
    type Ref;

    /// Persists `transcript` as a brand-new native session, never overwriting
    /// any existing source session.
    fn save(&self, transcript: &Transcript<Self::H>) -> Result<Saved<Self::Ref>>;

    /// Convenience helper: converts a canonical transcript and persists it.
    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        let native = Self::H::from_common(common)?;
        self.save(&native)
    }
}

/// Converts a transcript from harness `A` to harness `B` through [`Common`]
/// while applying [`HandoffPolicy`].
pub fn convert<A, B>(transcript: &Transcript<A>, policy: &HandoffPolicy) -> Result<Transcript<B>>
where
    A: ToCommon,
    B: FromCommon,
{
    let common = A::to_common(transcript)?;
    let sanitized = handoff::apply(&common, policy);
    B::from_common(&sanitized)
}

/// Converts raw text from harness `A` into native wire text for harness `B`.
pub fn convert_text<A, B>(text: &str, policy: &HandoffPolicy) -> Result<String>
where
    A: TextParser + ToCommon,
    B: FromCommon + TextSerializer,
{
    let source = A::from_text(text)?;
    let target = convert::<A, B>(&source, policy)?;
    B::to_text(&target)
}

/// Parses raw native session text directly into canonical [`Transcript<Common>`].
pub fn parse_to_common<H>(text: &str) -> Result<Transcript<Common>>
where
    H: TextParser + ToCommon,
{
    let native = H::from_text(text)?;
    H::to_common(&native)
}

/// Parses raw native session text and applies [`HandoffPolicy`] for clean
/// cross-agent handoff.
pub fn parse_for_handoff<H>(text: &str, policy: &HandoffPolicy) -> Result<Transcript<Common>>
where
    H: TextParser + ToCommon,
{
    let common = parse_to_common::<H>(text)?;
    Ok(handoff::apply(&common, policy))
}
