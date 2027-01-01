//! botwatch: a one-shot select over many event sources, for agents.
//!
//! A run loads a config of sources and a state file, blocks until events arrive or a timeout
//! elapses, writes the new events as JSON lines, saves how far each source got, and returns.

pub mod time;
pub mod duration;
pub mod network;
pub mod source;
pub mod pattern;
pub mod settings;
pub mod rule;
pub mod filter;
pub mod files;
pub mod yaml;
pub mod http;
pub mod gcp;
pub mod adc;
pub mod delay;
pub mod driver;
pub mod config;
pub mod record;
pub mod service;
pub mod registry;
pub mod file;
pub mod git;
pub mod command;
pub mod token;
pub mod pubsub;
pub mod gcp_iam;
pub mod github;
pub mod slack;
pub mod quiet;
pub mod health;
pub mod process;
pub mod state;
pub mod writer;
pub mod wait;
pub mod engine;
pub mod peek;

#[cfg(test)]
mod spec;
