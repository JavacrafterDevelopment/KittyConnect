//! The App's work, one file per area of the app. `App` itself, its
//! messages from the page and its state snapshot are in main.rs.

mod events;
mod game_api;
pub(crate) mod history;
mod hub_tab;
mod mounts;
mod ports;
mod receiving;
mod sharing;
pub(crate) mod swarm_mgr;
pub(crate) mod swap;
