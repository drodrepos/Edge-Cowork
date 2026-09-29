//! The seam to the document engine: libraries that build new files run
//! outside the core, which hands them a spec and gets the file's bytes
//! back. The core never gives the engine a path; it writes what comes back
//! itself, after checking it.

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait DocEngine: Send + Sync {
    /// A new workbook built from `spec`, as the file's bytes. `Err` is a
    /// sentence saying why not.
    async fn xlsx_create(&self, spec: &Value) -> Result<Vec<u8>, String>;
    /// A new Word document built from `spec`, likewise.
    async fn docx_create(&self, spec: &Value) -> Result<Vec<u8>, String>;
    /// A new deck built from `spec`, likewise.
    async fn pptx_create(&self, spec: &Value) -> Result<Vec<u8>, String>;
}
