//! Contrato con la terminal que muestra las sesiones.
//!
//! Hoy la única implementación es kitty. El contrato existe para que cambiar
//! de terminal (o pasar a una ventana propia) no toque el resto del código.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Una ventana concreta dentro de una instancia de la terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowRef {
    /// PID del proceso de la terminal (una instancia de kitty).
    pub host_pid: u32,
    /// Id de ventana dentro de esa instancia.
    pub window_id: u64,
}

/// Dónde se abre una sesión.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// Una ventana del sistema por grupo, una pestaña por sesión.
    #[default]
    GroupWindow,
    /// Pestaña nueva en la ventana actual.
    Tab,
    /// Cada sesión en su propia ventana del sistema.
    OsWindow,
    /// Todo en la ventana de mando: el panel en una pestaña y cada sesión
    /// en la suya, con las consolas dentro de la misma ventana.
    App,
}

#[derive(Debug, Clone)]
pub struct OpenRequest {
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub title: String,
    pub group: Option<String>,
    /// `agente:id`, para reconocer la ventana después.
    pub tag: Option<String>,
    pub placement: Placement,
    /// Abrirla sin quitarle el foco a lo que lo tiene ahora.
    pub keep_focus: bool,
    /// Variables que se agregan al entorno de lo que corre dentro.
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct HostWindow {
    pub window: WindowRef,
    pub tab_id: u64,
    pub os_window_id: u64,
    pub title: String,
    pub cwd: PathBuf,
    pub tag: Option<String>,
    pub group: Option<String>,
    pub focused: bool,
    /// Es la ventana activa de su pestaña, tenga o no el foco esa pestaña.
    pub active: bool,
    /// Ancho en columnas.
    pub columns: u16,
    /// Proceso raíz de la ventana.
    pub pid: u32,
    /// Si es una barra lateral de mando, la ventana a la que acompaña.
    pub side_of: Option<u64>,
    /// Es el panel de mando, corriendo ahora.
    pub home: bool,
    /// Vive en la ventana de mando: el panel o una consola que mando puso ahí.
    pub app: bool,
    /// La abrió o la tomó otra instancia de mando: se puede mirar y enfocar,
    /// pero no se mueve, no se cierra y no se le pone barra.
    pub foreign: bool,
}

/// Qué pasó al pedir que una consola viva en la ventana de mando.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gathered {
    /// Ya estaba ahí.
    Here,
    /// Estaba en otra ventana de la misma terminal: se movió su pestaña, sin
    /// cerrar nada.
    Moved,
    /// Está en otra terminal, o no hay ventana de mando: no se puede mover.
    Elsewhere,
}

/// Cuánto se puede hacer con la terminal en este momento.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Abrir, listar, enfocar, leer y escribir.
    Full,
    /// Solo abrir ventanas nuevas; el texto explica qué falta.
    LaunchOnly(String),
    Unavailable(String),
}

/// Colores de fondo y de texto de la terminal. De ellos se derivan los
/// tonos intermedios de la interfaz, para que acompañe al tema que tengas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermColors {
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
}

pub trait TerminalHost: Send + Sync {
    fn id(&self) -> &'static str;
    fn control(&self) -> Control;
    /// Cómo darle a mando el control de una terminal que ya estaba abierta
    /// sin él, sin cerrarla: un paso por línea. `None` si ya lo tiene o si
    /// no hay forma.
    fn adopt_hint(&self, _host_pid: u32) -> Option<String> {
        None
    }
    /// Colores con los que la terminal dibuja ahora, si los puede decir.
    fn colors(&self) -> Option<TermColors> {
        None
    }
    /// La ventana donde corre este proceso, si corre dentro de la terminal.
    fn own_window(&self) -> Option<WindowRef> {
        None
    }
    /// Marca (o desmarca) la ventana propia como el panel de mando, para que
    /// las sesiones que se abran sepan a qué ventana ir.
    fn mark_home(&self, _on: bool) {}
    /// Lleva la pestaña de `window` a la ventana de mando, si se puede sin
    /// cerrarla.
    fn gather(&self, _window: WindowRef) -> Result<Gathered> {
        Ok(Gathered::Elsewhere)
    }
    /// Abre a la izquierda de `window`, en su misma pestaña, un panel de
    /// `columns` columnas que corre `argv`. Si ya tiene uno, devuelve ese.
    fn attach_side(
        &self,
        _window: WindowRef,
        _argv: &[String],
        _columns: u16,
    ) -> Result<WindowRef> {
        anyhow::bail!("{} no sabe abrir una barra lateral", self.id())
    }
    /// Deja la barra lateral `side` de `columns` columnas, moviendo el borde
    /// que comparte con su ventana.
    fn resize_side(&self, _side: WindowRef, _columns: u16) -> Result<()> {
        Ok(())
    }
    /// Si esta terminal puede escribir en esa ventana. Con varias a la vez
    /// (kitty y la ventana de mando), cada una atiende solo las suyas.
    fn reaches(&self, _window: WindowRef) -> bool {
        true
    }
    /// Abre una ventana con el comando. Devuelve su referencia si la terminal
    /// permite seguirla después.
    fn open(&self, req: &OpenRequest) -> Result<Option<WindowRef>>;
    /// Lo mismo, pero siempre en una ventana de la terminal de fuera: es
    /// donde se abre la propia ventana de mando, que no puede ir embebida
    /// en sí misma.
    fn open_outer(&self, req: &OpenRequest) -> Result<Option<WindowRef>> {
        self.open(req)
    }
    fn list(&self) -> Result<Vec<HostWindow>>;
    fn focus(&self, window: WindowRef) -> Result<()>;
    fn send_text(&self, window: WindowRef, text: &str) -> Result<()>;
    fn read_text(&self, window: WindowRef, scrollback: bool) -> Result<String>;
    fn close(&self, window: WindowRef) -> Result<()>;
}
