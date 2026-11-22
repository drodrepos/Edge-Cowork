//! edge-core: the Edge Cowork agent engine.
//!
//! Zero UI/Tauri dependencies. Everything here is driven by the desktop shell
//! (or by tests) through [`agent::runtime::SessionRuntime`] and the storage layer.

pub mod agent;
pub mod digest;
pub mod disclaimer;
pub mod docengine;
pub mod http;
pub mod keychain;
pub mod office;
pub mod permission;
pub mod protocol;
pub mod provider;
pub mod sandbox;
pub mod search;
pub mod skills;
pub mod storage;
pub mod tools;
