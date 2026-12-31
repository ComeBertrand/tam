//! Git worktree management and repository discovery.
//!
//! This crate provides the library layer for worktree lifecycle (create, delete),
//! repository discovery (scanning directories for them), pretty naming
//! (disambiguated display names), and worktree initialization (copying files,
//! running setup commands). It has no dependency on agents, daemons, or TAM-specific
//! concepts and can be used standalone.

pub mod approval;
pub mod config;
pub mod discovery;
pub mod git;
pub mod init;
pub mod losses;
pub mod pretty;
pub mod snapshot;
pub mod worktree;
pub mod xdg;
