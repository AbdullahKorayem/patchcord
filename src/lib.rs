//! Patchcord: send files between two PCs over an Ethernet cable.
pub mod config;
pub mod discovery;
pub mod engine;
pub mod log;
pub mod paths;
pub mod platform;
pub mod receive;
pub mod send;
pub mod wire;

/// UDP port for finding the other PC and TCP port for transfers.
pub const PORT: u16 = 47810;
