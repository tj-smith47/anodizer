//! Iru (formerly Kandji) publisher: uploads macOS `.pkg`, `.dmg` and `.zip`
//! artifacts to an Iru library as Custom Apps.
//!
//! Per artifact: ask Iru for a pre-signed upload location, send the file
//! there, then create a Custom App library item or point the one named by
//! `library_item_id` at the new file.

pub(crate) mod api;
pub(crate) mod publish;
pub mod publisher;

#[cfg(test)]
mod tests;

pub use publish::PACKS;
pub use publisher::IruPublisher;
