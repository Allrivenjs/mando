//! Las dos terminales a la vez: las ventanas de kitty y los paneles de la
//! ventana de mando. Cada pedido va a la que tiene esa ventana; lo nuevo se
//! abre en la que se eligió.

use crate::kitty::KittyHost;
use crate::panes::PaneHost;
use anyhow::{Result, bail};
use mando_core::host::{
    Control, Gathered, HostWindow, OpenRequest, TermColors, TerminalHost, WindowRef,
};

pub struct Hosts {
    kitty: KittyHost,
    panes: PaneHost,
    /// Lo nuevo se abre embebido, en un panel de la ventana de mando.
    embedded: bool,
}

impl Hosts {
    pub fn new(embedded: bool) -> Hosts {
        Hosts { kitty: KittyHost::new(), panes: PaneHost::new(), embedded }
    }
}

impl TerminalHost for Hosts {
    fn id(&self) -> &'static str {
        if self.embedded { self.panes.id() } else { self.kitty.id() }
    }

    fn control(&self) -> Control {
        if self.embedded { self.panes.control() } else { self.kitty.control() }
    }

    fn adopt_hint(&self, host_pid: u32) -> Option<String> {
        self.kitty.adopt_hint(host_pid)
    }

    fn colors(&self) -> Option<TermColors> {
        self.kitty.colors()
    }

    fn own_window(&self) -> Option<WindowRef> {
        self.kitty.own_window()
    }

    fn mark_home(&self, on: bool) {
        if !self.embedded {
            self.kitty.mark_home(on);
        }
    }

    fn gather(&self, window: WindowRef) -> Result<Gathered> {
        if self.panes.owns(window) {
            return self.panes.gather(window);
        }
        // Una ventana de kitty no se puede meter en un panel sin cerrarla.
        if self.embedded { Ok(Gathered::Elsewhere) } else { self.kitty.gather(window) }
    }

    fn attach_side(&self, window: WindowRef, argv: &[String], columns: u16) -> Result<WindowRef> {
        if self.panes.owns(window) {
            return self.panes.attach_side(window, argv, columns);
        }
        self.kitty.attach_side(window, argv, columns)
    }

    fn resize_side(&self, side: WindowRef, columns: u16) -> Result<()> {
        self.kitty.resize_side(side, columns)
    }

    fn reaches(&self, window: WindowRef) -> bool {
        self.panes.owns(window) || self.kitty.reaches(window)
    }

    fn open(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        if self.embedded { self.panes.open(req) } else { self.kitty.open(req) }
    }

    fn open_outer(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        self.kitty.open(req)
    }

    fn list(&self) -> Result<Vec<HostWindow>> {
        let mut windows = match self.kitty.list() {
            Ok(windows) => windows,
            // Sin kitty a mano quedan los paneles, que no dependen de él.
            Err(_) if self.embedded => Vec::new(),
            Err(e) => return Err(e),
        };
        windows.extend(self.panes.list()?);
        Ok(windows)
    }

    fn focus(&self, window: WindowRef) -> Result<()> {
        if !self.panes.owns(window) {
            return self.kitty.focus(window);
        }
        self.panes.focus(window)?;
        // Pedido desde fuera de la ventana de mando: se trae al frente.
        match self.panes.ui() {
            Some(ui) if ui.pid != std::process::id() => {
                if let Some(outer) = ui.outer {
                    let _ = self.kitty.focus(outer);
                }
                Ok(())
            }
            Some(_) => Ok(()),
            None => bail!("ese panel se ve en la ventana de mando: ábrela con `mando ventana`"),
        }
    }

    fn send_text(&self, window: WindowRef, text: &str) -> Result<()> {
        if self.panes.owns(window) {
            return self.panes.send_text(window, text);
        }
        self.kitty.send_text(window, text)
    }

    fn read_text(&self, window: WindowRef, scrollback: bool) -> Result<String> {
        if self.panes.owns(window) {
            return self.panes.read_text(window, scrollback);
        }
        self.kitty.read_text(window, scrollback)
    }

    fn close(&self, window: WindowRef) -> Result<()> {
        if self.panes.owns(window) {
            return self.panes.close(window);
        }
        self.kitty.close(window)
    }
}
