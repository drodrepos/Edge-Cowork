//! edge-mockoai: a scriptable mock OpenAI-compatible server for tests.

pub mod script;
pub mod server;

pub use script::{MockTurn, SseChunk};
pub use server::MockServer;
