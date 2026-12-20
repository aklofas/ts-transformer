// tst-interop library root.

/// How often `send`/`recv`'s long-running loops emit a one-line
/// progress heartbeat to stderr (→ `soak.sh`'s per-process log files).
/// An hours-long sender failure once left nothing in the send logs
/// but the final panic; a periodic
/// counters-and-bytes line bounds "when did it stop, and how far had it
/// gotten" to one interval without needing RUST_LOG. Short interop
/// matrix cells (seconds long) never reach the first beat, so their
/// logs are unchanged.
pub(crate) const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

pub mod build_info;
pub mod cli;
pub mod corpus;
pub mod corrupt;
pub mod fixtures;
// `gen` is a reserved keyword since the 2024 edition (future generator
// syntax) — the module still lives at `src/gen.rs` / is invoked as the
// `gen` CLI subcommand, just spelled `r#gen` at every Rust use site.
pub mod r#gen;
pub mod impair;
pub mod mux_setup;
pub mod oracles;
pub mod profiles;
pub mod proxy;
pub mod push_es;
#[cfg(test)]
mod rawts_tests;
pub mod recv;
pub mod rejudge;
pub mod report;
pub mod report_types;
pub mod schedule;
pub mod send;
pub mod serve;
pub mod transport;
pub mod verify;
pub mod whep_serve;
