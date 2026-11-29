//! What fleetd and the fleet hub need of Windows that Unix gives them through the standard
//! library and rustix: a local transport only this user can reach, a way to end a command with
//! everything it started, files only this user can read, and a process's identity. Each wraps a
//! maintained crate's safe API, so neither fleet crate holds unsafe code. The crate is empty
//! elsewhere.
//!
//! `docs/FLEET.md` in the repository, under Windows, is the prose specification.

#![cfg(windows)]
#![forbid(unsafe_code)]

pub mod acl;
pub mod identity;
pub mod job;
pub mod pipe;
