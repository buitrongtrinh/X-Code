//! `x-code-core` — Canonical IR, Clean Handoff sanitizer, and full native
//! session codecs & stores for **Claude Code**, **Codex CLI**, **`OpenCode`**,
//! and **Command Code**.

pub mod error;
pub mod handoff;
pub mod harness;
pub mod ir;
pub mod local;
pub mod traits;
pub mod tree;

pub use error::{Error, Result};
pub use handoff::HandoffPolicy;
pub use harness::HarnessId;
pub use ir::{
    Block, EditOp, Message, Meta, QuestionItem, QuestionOption, Role, StopReason, TodoItem, Tool,
    ToolOutput,
};
pub use local::{
    LocalSession, Preview, WrittenSession, discover_all, discover_for_cwd, render_markdown,
    resolve_session, resume_command, write_to_harness,
};
pub use traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript, convert, convert_text, parse_for_handoff,
    parse_to_common,
};
