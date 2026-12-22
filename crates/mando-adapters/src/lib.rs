//! Adaptadores de agentes. Ver `mando_core::adapter::AgentAdapter`.

use mando_core::adapter::AgentAdapter;

pub mod common;

#[cfg(feature = "agy")]
pub mod agy;
#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "codex")]
pub mod codex;
#[cfg(feature = "cursor")]
pub mod cursor;
#[cfg(feature = "gemini")]
pub mod gemini;
#[cfg(feature = "opencode")]
pub mod opencode;

/// Todos los adaptadores compilados, en el orden en que se muestran.
// Cada adaptador depende de su feature: no se puede escribir como `vec![]`.
#[allow(clippy::vec_init_then_push)]
pub fn all() -> Vec<Box<dyn AgentAdapter>> {
    #[allow(unused_mut)]
    let mut adapters: Vec<Box<dyn AgentAdapter>> = Vec::new();
    #[cfg(feature = "claude")]
    adapters.push(Box::new(claude::ClaudeAdapter::new()));
    #[cfg(feature = "codex")]
    adapters.push(Box::new(codex::CodexAdapter::new()));
    #[cfg(feature = "gemini")]
    adapters.push(Box::new(gemini::GeminiAdapter::new()));
    #[cfg(feature = "opencode")]
    adapters.push(Box::new(opencode::OpencodeAdapter::new()));
    #[cfg(feature = "cursor")]
    adapters.push(Box::new(cursor::CursorAdapter::new()));
    #[cfg(feature = "agy")]
    adapters.push(Box::new(agy::AgyAdapter::new()));
    adapters
}
