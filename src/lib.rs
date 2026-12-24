//! Spooled Backend Library
//!
//! This library exposes the core components for testing and embedding.

// Allow dead code in library - components are prepared for future use by SDKs
#![allow(dead_code)]

pub mod announce;
pub mod api;
pub mod cache;
pub mod config;
pub mod db;
pub mod deletions;
pub mod error;
/// gRPC module - provides worker-backend communication
/// Now properly exposed (was inconsistently commented out)
pub mod grpc;
pub mod models;
pub mod observability;
pub mod outgoing_webhooks;
pub mod queue;
pub mod scheduler;
/// Security module - URL validation, SSRF protection, etc.
pub mod security;
pub mod shutdown;
pub mod webhook;
