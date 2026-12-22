//! The `honist` binary as a child process against real anvil, the real checkout contract, and real
//! Postgres. Every test runs it at the trace log level and checks that no output holds a marker
//! of the settings' URLs and secrets.

mod api;
mod app;
mod contract;
mod durable;
mod e2e;
mod logs;
mod reader;
mod refusals;
mod repair;
mod server;
mod start;
mod support;
mod time_outs;
mod walletconnect;
