//! NFSv4.1 transport: ONC-RPC over XDR, COMPOUND dispatch, sessions.
//!
//! This crate knows the protocol but nothing about git: it serves any
//! `gitmnt_core::Vfs`.

pub mod nfs4;
pub mod rpc;
pub mod tcp;
pub mod xdr;
