//! Bounded instruction payload types shared across Symbiote provider adapters.

verin::verus! {
    /// Maximum UTF-8 byte length permitted in [`PromptText`] (`128 KiB`).
    pub const MAX_PROMPT_BYTES: usize = 131_072;
}

/// Validated non-empty instruction payload sent to a CLI or HTTP provider (`1..=131_072` bytes).
#[verin::domain(bytes(1..=131_072))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PromptText(String);

#[cfg(test)]
#[path = "../tests/unit/prompt.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/prompt.rs"]
mod proptests;
