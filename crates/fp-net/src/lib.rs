//! Sharing: device identity, discovery, pairing, wire protocol, transfer engine.
//!
//! See `node.rs` for the security model and `wire.rs` for the protocol.

pub mod discovery;
pub mod identity;
pub mod node;
pub mod paths;
pub mod selection;
pub mod tls;
pub mod wire;

pub use identity::KeyStore;
pub use node::{Node, NodeConfig, Trash, DEFAULT_PORT};
pub use selection::Selection;
