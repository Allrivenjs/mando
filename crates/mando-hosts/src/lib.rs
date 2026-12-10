//! Terminales que mando sabe manejar. Ver `mando_core::host::TerminalHost`.
//!
//! Los paneles de la ventana de mando existen en todas partes. kitty y
//! Hyprland, donde los hay: se hablan por sockets de Unix.

use anyhow::{Result, bail};
use mando_core::host::TerminalHost;

#[cfg(unix)]
pub mod both;
#[cfg(unix)]
pub mod hyprland;
#[cfg(unix)]
pub mod kitty;
#[cfg(unix)]
pub mod kitty_bridge;
pub mod panes;

/// Las terminales que se pueden poner en `[terminal] host` en este sistema.
pub const AVAILABLE: &str = if cfg!(unix) { "kitty, mando" } else { "mando" };

/// Terminal configurada en `[terminal] host`: dónde se abre lo nuevo. Sea
/// cual sea, se alcanzan tanto las ventanas de kitty como los paneles de la
/// ventana de mando.
pub fn by_name(name: &str) -> Result<Box<dyn TerminalHost>> {
    match name {
        #[cfg(unix)]
        "kitty" => Ok(Box::new(both::Hosts::new(false))),
        "mando" => Ok(embedded()),
        other => bail!("terminal no soportada: {other} (disponibles: {AVAILABLE})"),
    }
}

/// La de la ventana de mando: lo nuevo se abre embebido, en un panel suyo.
#[cfg(unix)]
pub fn embedded() -> Box<dyn TerminalHost> {
    Box::new(both::Hosts::new(true))
}

/// Donde no hay kitty, los paneles solos.
#[cfg(not(unix))]
pub fn embedded() -> Box<dyn TerminalHost> {
    Box::new(panes::PaneHost::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_of_mando_is_a_host_everywhere() {
        assert_eq!(by_name("mando").map(|host| host.id()).ok(), Some("mando"));
        let unknown = by_name("otra").err().map(|e| e.to_string()).unwrap_or_default();
        assert!(unknown.contains("otra") && unknown.contains(AVAILABLE), "{unknown}");
    }
}
