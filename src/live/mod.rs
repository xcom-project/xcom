//! What a run shows and records while it runs: typed events, the state they
//! fold into, the run directory that keeps them, and the views of that state
//! (`docs/live-view.md`).

pub mod detach;
pub mod event;
pub mod hub;
pub mod render;
pub mod rundir;
pub mod state;
pub mod terminal;
