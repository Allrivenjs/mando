//! Núcleo de mando: modelo, contratos (agentes y terminales), índice y estado.
//!
//! Este crate no sabe nada de ningún agente ni de ninguna terminal concreta.
//! Los agentes entran por [`adapter::AgentAdapter`] y las terminales por
//! [`host::TerminalHost`]; todo lo demás (CLI, TUI, plugins) se apoya en eso.

pub mod activity;
pub mod adapter;
pub mod config;
pub mod groups;
pub mod host;
pub mod index;
pub mod limits;
pub mod live;
pub mod mem;
pub mod model;
pub mod nudge;
pub mod proc;
pub mod shell;
pub mod store;
pub mod task;
pub mod team;
pub mod util;
