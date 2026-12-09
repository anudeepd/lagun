//! Lagun server library. The binary in `main.rs` only wires the process up.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(unused_features)]

pub mod api;
pub mod audit;
pub mod auth;
pub mod config;
pub mod connections;
pub mod crypto;
pub mod db;
pub mod error;
#[cfg(feature = "ldap")]
pub mod ldap_gate;
pub mod middleware;
pub mod models;
pub mod presence;
pub mod query_registry;
pub mod sql;
pub mod state;
pub mod store;
