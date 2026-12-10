//! El guardián de un programa embebido: un proceso aparte que es dueño de
//! su PTY y de su pantalla, y que atiende por un socket a quien quiera
//! verlo o escribirle (donde no hay sockets de archivo, por un puerto de
//! esta máquina: ver [`crate::wire`]).
//!
//! Así el programa no depende de la ventana que lo muestra: cerrar mando, o
//! actualizarlo, no lo cierra. Quien se conecta recibe primero la pantalla
//! tal como va ([`Screen::replay`]) y después, tal cual, lo que el programa
//! siga escribiendo.
//!
//! Las preguntas que el programa le hace a su terminal las contesta el
//! guardián, que siempre está; las ventanas solo miran.

use crate::keys;
use crate::pty::Pty;
use crate::screen::{Colors, Screen};
use crate::wire::{Door, Wire, admitted};
use alacritty_terminal::term::TermMode;
use anyhow::{Context, Result, anyhow, bail};
use ratatui::crossterm::event::Event;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// El único panel de cada guardián.
pub const PANE_ID: u64 = 1;
/// Versión de lo que se habla por el socket.
pub const VERSION: u8 = 1;

/// Qué es cada mensaje. En mayúscula, lo que pide una ventana; el resto es
/// lo que contesta o avisa el guardián.
pub mod kind {
    /// Quedarse mirando: tamaño y colores de quien llega.
    pub const ATTACH: u8 = b'A';
    /// Bytes para el programa, como si se teclearan.
    pub const INPUT: u8 = b'I';
    /// Tamaño nuevo: columnas y renglones.
    pub const RESIZE: u8 = b'R';
    /// Pide el texto de la pantalla; con un 1, también lo de atrás.
    pub const TEXT: u8 = b'T';
    /// Pide los datos del panel.
    pub const INFO: u8 = b'N';
    /// Termina el programa.
    pub const KILL: u8 = b'K';
    /// Quien miraba se va. Decirlo no depende de que cerrar la conexión se
    /// note al otro lado, que en Windows puede tardar.
    pub const DETACH: u8 = b'D';
    /// La pantalla entera: tamaño y lo que la reproduce.
    pub const SCREEN: u8 = b'S';
    /// Lo que el programa acaba de escribir.
    pub const OUTPUT: u8 = b'O';
    /// El tamaño cambió, justo en este punto de lo escrito.
    pub const SIZE: u8 = b'Z';
    /// El programa terminó, con este código.
    pub const EXIT: u8 = b'X';
    pub const TEXT_REPLY: u8 = b't';
    pub const INFO_REPLY: u8 = b'n';
}

/// Un mensaje más grande que esto es un error, no una pantalla.
const FRAME_MAX: usize = 64 * 1024 * 1024;
/// Con más que esto sin leer, una ventana se da por colgada y se suelta:
/// el programa no puede quedarse esperando a quien no lee.
const BACKLOG_MAX: usize = 16 * 1024 * 1024;
/// Cada cuánto se mira si el programa terminó cuando no escribe nada.
const IDLE: Duration = Duration::from_millis(500);
/// Y mientras tiene a medias una actualización en bloque.
const SYNC_STEP: Duration = Duration::from_millis(20);
/// Cuánto se espera una escritura hacia una ventana.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Cuánto se espera la respuesta a una pregunta suelta.
const ASK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Margen para leer lo último que escribió un programa que ya terminó.
const LAST_WORDS: Duration = Duration::from_millis(40);
/// Cuánto se espera antes de volver a escuchar si falló recibir a alguien.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);
/// Código de salida todavía desconocido.
const NO_CODE: i32 = i32::MIN;

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(payload.len() + 5);
    bytes.push(kind);
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn read_frame(reader: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    reader.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > FRAME_MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "mensaje demasiado grande"));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

fn size_bytes(cols: u16, rows: u16) -> [u8; 4] {
    let (c, r) = (cols.to_le_bytes(), rows.to_le_bytes());
    [c[0], c[1], r[0], r[1]]
}

fn size_of(payload: &[u8]) -> Option<(u16, u16)> {
    let cols = u16::from_le_bytes([*payload.first()?, *payload.get(1)?]);
    let rows = u16::from_le_bytes([*payload.get(2)?, *payload.get(3)?]);
    (cols > 0 && rows > 0).then_some((cols, rows))
}

/// El socket del guardián con ese pid.
pub fn socket_of(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.sock"))
}

/// El pid del guardián dueño de ese socket.
pub fn pid_of(socket: &Path) -> Option<u32> {
    socket.file_name()?.to_str()?.strip_suffix(".sock")?.parse().ok()
}

/// Saca al proceso de la sesión de quien lo lanzó: cerrar esa terminal ya no
/// lo alcanza.
#[cfg(unix)]
pub fn detach() {
    let _ = rustix::process::setsid();
}

/// En Windows un proceso no se sale de su consola después de nacer: quien
/// lanza al guardián ya lo hace sin ella (ver los paneles de mando).
#[cfg(not(unix))]
pub fn detach() {}

/// Crea la carpeta de los guardianes, solo para su dueño. En Windows eso lo
/// da el sitio donde está, dentro de su perfil.
fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Qué corre un guardián y cómo se lo reconoce.
#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Variables de más para el programa.
    pub env: Vec<(String, String)>,
    /// Nombre del panel mientras el programa no le ponga título.
    pub title: String,
    /// `agente:id` de la sesión que corre, si es una.
    pub tag: Option<String>,
    pub group: Option<String>,
    /// Carpeta donde deja su socket.
    pub dir: PathBuf,
    pub cols: u16,
    pub rows: u16,
    /// Atiende por un puerto de esta máquina en vez de por un socket de
    /// archivo. Donde no hay de esos (Windows) es así siempre.
    pub port: bool,
}

/// Los datos de un panel, como los cuenta su guardián.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    pub version: u8,
    /// El programa que corre dentro.
    pub pid: u32,
    pub tag: Option<String>,
    pub group: Option<String>,
    pub cwd: PathBuf,
    pub name: String,
    /// El título que le puso el programa.
    pub title: Option<String>,
    pub cols: u16,
    pub rows: u16,
    /// Cuántas ventanas lo están mirando.
    pub attached: usize,
}

/// Un valor en un renglón: sin saltos ni tabuladores.
fn plain(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

impl Info {
    fn encode(&self) -> String {
        let mut lines = vec![
            format!("version\t{}", self.version),
            format!("pid\t{}", self.pid),
            format!("cwd\t{}", plain(&self.cwd.to_string_lossy())),
            format!("name\t{}", plain(&self.name)),
            format!("cols\t{}", self.cols),
            format!("rows\t{}", self.rows),
            format!("attached\t{}", self.attached),
        ];
        let optional = [("tag", &self.tag), ("group", &self.group), ("title", &self.title)];
        for (key, value) in optional {
            if let Some(value) = value {
                lines.push(format!("{key}\t{}", plain(value)));
            }
        }
        lines.join("\n")
    }

    fn decode(text: &str) -> Info {
        let mut info = Info::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('\t')) {
            match key {
                "version" => info.version = value.parse().unwrap_or(0),
                "pid" => info.pid = value.parse().unwrap_or(0),
                "cwd" => info.cwd = PathBuf::from(value),
                "name" => info.name = value.to_string(),
                "cols" => info.cols = value.parse().unwrap_or(0),
                "rows" => info.rows = value.parse().unwrap_or(0),
                "attached" => info.attached = value.parse().unwrap_or(0),
                "tag" => info.tag = Some(value.to_string()),
                "group" => info.group = Some(value.to_string()),
                "title" => info.title = Some(value.to_string()),
                _ => {}
            }
        }
        info
    }
}

// ---- el guardián -------------------------------------------------------------

enum Msg {
    /// El programa escribió algo, o terminó.
    Output,
    Joined(u64, Wire),
    Frame(u64, u8, Vec<u8>),
    Left(u64),
}

/// Una ventana conectada. Lo que se le manda sale por un hilo suyo: si deja
/// de leer, la que se atrasa es ella y no el programa.
struct Client {
    queue: Sender<Vec<u8>>,
    backlog: Arc<AtomicUsize>,
    writer: Option<JoinHandle<()>>,
    /// Se quedó mirando: recibe lo que el programa escriba.
    attached: bool,
}

impl Client {
    fn new(stream: Wire) -> Client {
        let (queue, frames) = mpsc::channel::<Vec<u8>>();
        let backlog = Arc::new(AtomicUsize::new(0));
        let pending = backlog.clone();
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let writer = thread::Builder::new().name("mando-hold-out".into()).spawn(move || {
            let mut stream = stream;
            for frame in frames {
                let sent = stream.write_all(&frame);
                pending.fetch_sub(frame.len(), Ordering::Relaxed);
                if sent.is_err() {
                    break;
                }
            }
            let _ = stream.shutdown(Shutdown::Both);
        });
        Client { queue, backlog, writer: writer.ok(), attached: false }
    }

    /// Encola un mensaje. `false` si hay que soltar a esta ventana.
    fn send(&self, kind: u8, payload: &[u8]) -> bool {
        let bytes = frame(kind, payload);
        let waiting = self.backlog.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len();
        waiting <= BACKLOG_MAX && self.queue.send(bytes).is_ok()
    }

    /// Espera a que salga lo que quedaba por mandarle.
    fn finish(self) {
        drop(self.queue);
        if let Some(writer) = self.writer {
            let _ = writer.join();
        }
    }
}

/// Borra el socket al terminar, pase lo que pase.
struct Unlink(PathBuf);

impl Drop for Unlink {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Guard {
    spec: Spec,
    pty: Pty,
    screen: Screen,
    clients: HashMap<u64, Client>,
}

impl Guard {
    /// A todas las ventanas que miran. La que no pueda recibirlo se suelta.
    fn broadcast(&mut self, kind: u8, payload: &[u8]) {
        self.clients.retain(|_, client| !client.attached || client.send(kind, payload));
    }

    fn screen_frame(&mut self) -> Vec<u8> {
        let (cols, rows) = self.screen.size();
        let mut payload = size_bytes(cols, rows).to_vec();
        payload.extend_from_slice(&self.screen.replay());
        payload
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if (cols, rows) == self.screen.size() {
            return;
        }
        let _ = self.pty.resize(cols, rows);
        self.screen.resize(cols, rows);
        self.broadcast(kind::SIZE, &size_bytes(cols, rows));
    }

    fn info(&self) -> Info {
        let (cols, rows) = self.screen.size();
        Info {
            version: VERSION,
            pid: self.pty.pid().unwrap_or(0),
            tag: self.spec.tag.clone(),
            group: self.spec.group.clone(),
            cwd: self.spec.cwd.clone().unwrap_or_default(),
            name: self.spec.title.clone(),
            title: self.screen.title().map(str::to_string),
            cols,
            rows,
            attached: self.clients.values().filter(|c| c.attached).count(),
        }
    }

    /// Contesta a una sola ventana. Si no puede recibirlo, se suelta.
    fn reply(&mut self, id: u64, kind: u8, payload: &[u8]) {
        if self.clients.get(&id).is_some_and(|client| !client.send(kind, payload)) {
            self.clients.remove(&id);
        }
    }

    fn on_frame(&mut self, id: u64, kind: u8, payload: &[u8]) {
        match kind {
            kind::ATTACH => {
                if let Some((cols, rows)) = size_of(payload) {
                    self.resize(cols, rows);
                }
                if let [r, g, b, br, bg, bb] = payload.get(4..10).unwrap_or_default() {
                    self.screen.set_colors(Colors { fg: (*r, *g, *b), bg: (*br, *bg, *bb) });
                }
                let screen = self.screen_frame();
                if let Some(client) = self.clients.get_mut(&id) {
                    client.attached = true;
                }
                self.reply(id, kind::SCREEN, &screen);
            }
            kind::INPUT => {
                let _ = self.pty.write(payload);
            }
            kind::RESIZE => {
                if let Some((cols, rows)) = size_of(payload) {
                    self.resize(cols, rows);
                }
            }
            kind::TEXT => {
                let text = match payload.first() {
                    Some(1) => self.screen.full_text(),
                    _ => self.screen.text(),
                };
                self.reply(id, kind::TEXT_REPLY, text.as_bytes());
            }
            kind::INFO => {
                let info = self.info().encode();
                self.reply(id, kind::INFO_REPLY, info.as_bytes());
            }
            kind::KILL => self.pty.kill(),
            _ => {}
        }
    }

    /// Interpreta lo que el programa haya escrito, le contesta lo que
    /// pregunte y se lo pasa a las ventanas.
    fn pump(&mut self) {
        let was_alternate = self.screen.mode().contains(TermMode::ALT_SCREEN);
        for chunk in self.pty.read() {
            let reply = self.screen.feed(&chunk);
            if !reply.is_empty() {
                let _ = self.pty.write(&reply);
            }
            self.broadcast(kind::OUTPUT, &chunk);
        }
        self.screen.tick();
        // Quien llegó con el programa a pantalla completa no vio lo que
        // había debajo: al salir de ahí se le manda todo otra vez.
        if was_alternate && !self.screen.mode().contains(TermMode::ALT_SCREEN) {
            let screen = self.screen_frame();
            self.broadcast(kind::SCREEN, &screen);
        }
    }
}

/// Corre el programa de `spec` y lo atiende hasta que termine. Devuelve su
/// código de salida.
pub fn serve(spec: Spec) -> Result<i32> {
    private_dir(&spec.dir).with_context(|| format!("no se pudo crear {}", spec.dir.display()))?;
    let (tx, events) = mpsc::channel::<Msg>();
    let wake = tx.clone();
    let notify = Box::new(move || {
        let _ = wake.send(Msg::Output);
    });
    let pty = Pty::spawn_notifying(
        &spec.argv,
        spec.cwd.as_deref(),
        &spec.env,
        spec.cols,
        spec.rows,
        Some(notify),
    )?;
    let screen = Screen::new(spec.cols, spec.rows);
    // El socket aparece cuando el programa ya corre: quien espera por él
    // sabe que no falló al lanzarse.
    let path = socket_of(&spec.dir, std::process::id());
    let door = Door::open(&path, spec.port)
        .with_context(|| format!("no se pudo abrir el socket {}", path.display()))?;
    let _unlink = Unlink(path);

    thread::Builder::new().name("mando-hold-in".into()).spawn(move || {
        let mut id = 0u64;
        loop {
            let Ok(mut stream) = door.accept() else {
                thread::sleep(ACCEPT_RETRY);
                continue;
            };
            id += 1;
            let (tx, key) = (tx.clone(), door.key().map(str::to_string));
            // Cada una en su hilo desde el principio: la que tarde en decir
            // la clave no tiene esperando a las demás.
            let _ = thread::Builder::new().name("mando-hold-in".into()).spawn(move || {
                if !admitted(&mut stream, key.as_deref()) {
                    return;
                }
                let Ok(mut reader) = stream.try_clone() else { return };
                if tx.send(Msg::Joined(id, stream)).is_err() {
                    return;
                }
                while let Ok((kind, payload)) = read_frame(&mut reader) {
                    // Se despidió: no hay más que leerle.
                    if kind == kind::DETACH {
                        break;
                    }
                    if tx.send(Msg::Frame(id, kind, payload)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Msg::Left(id));
            });
        }
    })?;

    let mut guard = Guard { spec, pty, screen, clients: HashMap::new() };
    loop {
        let wait = if guard.screen.sync_pending() { SYNC_STEP } else { IDLE };
        match events.recv_timeout(wait) {
            Ok(Msg::Output) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Msg::Joined(id, stream)) => {
                guard.clients.insert(id, Client::new(stream));
            }
            Ok(Msg::Frame(id, kind, payload)) => guard.on_frame(id, kind, &payload),
            Ok(Msg::Left(id)) => {
                if let Some(client) = guard.clients.remove(&id) {
                    drop(client);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
        guard.pump();
        // El programa pudo terminar dejando el PTY abierto en manos de algo
        // que lanzó: vale que él haya terminado.
        if guard.pty.closed() || guard.pty.exit_code().is_some() {
            thread::sleep(LAST_WORDS);
            guard.pump();
            break;
        }
    }
    let code = guard.pty.exit_code().and_then(|code| i32::try_from(code).ok()).unwrap_or(0);
    guard.broadcast(kind::EXIT, &code.to_le_bytes());
    for (_, client) in guard.clients.drain() {
        client.finish();
    }
    Ok(code)
}

// ---- quien mira ----------------------------------------------------------------

fn locked(screen: &Mutex<Screen>) -> MutexGuard<'_, Screen> {
    screen.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Shared {
    changed: AtomicBool,
    closed: AtomicBool,
    exit: AtomicI32,
}

/// La conexión de una ventana con un programa embebido: su pantalla, al día,
/// y por dónde escribirle.
pub struct Link {
    screen: Arc<Mutex<Screen>>,
    shared: Arc<Shared>,
    writer: Wire,
    /// El último tamaño pedido, para no repetirlo.
    asked: (u16, u16),
}

impl Link {
    /// Se queda mirando el programa del guardián de `socket`, al que le pide
    /// ese tamaño.
    pub fn attach(socket: &Path, cols: u16, rows: u16, colors: Colors) -> Result<Link> {
        let (cols, rows) = (cols.max(1), rows.max(1));
        let stream = Wire::connect(socket)
            .with_context(|| format!("no se pudo conectar con {}", socket.display()))?;
        let mut writer = stream.try_clone()?;
        writer.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut hello = size_bytes(cols, rows).to_vec();
        hello.extend_from_slice(&[colors.fg.0, colors.fg.1, colors.fg.2]);
        hello.extend_from_slice(&[colors.bg.0, colors.bg.1, colors.bg.2]);
        writer.write_all(&frame(kind::ATTACH, &hello))?;

        let screen = Arc::new(Mutex::new(Screen::new(cols, rows)));
        let shared = Arc::new(Shared {
            changed: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            exit: AtomicI32::new(NO_CODE),
        });
        let (theirs, state) = (screen.clone(), shared.clone());
        thread::Builder::new().name("mando-link".into()).spawn(move || {
            let mut reader = stream;
            while let Ok((kind, payload)) = read_frame(&mut reader) {
                match kind {
                    kind::SCREEN => {
                        let Some((cols, rows)) = size_of(&payload) else { continue };
                        let mut fresh = Screen::new(cols, rows);
                        fresh.set_colors(colors);
                        fresh.feed(payload.get(4..).unwrap_or_default());
                        *locked(&theirs) = fresh;
                    }
                    // Lo que el programa pregunte lo contesta su guardián.
                    kind::OUTPUT => drop(locked(&theirs).feed(&payload)),
                    kind::SIZE => {
                        if let Some((cols, rows)) = size_of(&payload) {
                            locked(&theirs).resize(cols, rows);
                        }
                    }
                    kind::EXIT => {
                        let code = payload.first_chunk::<4>().map(|b| i32::from_le_bytes(*b));
                        state.exit.store(code.unwrap_or(0), Ordering::Relaxed);
                        // Es lo último que dice un guardián: no hace falta
                        // esperar a que la conexión se cierre.
                        break;
                    }
                    _ => {}
                }
                state.changed.store(true, Ordering::Relaxed);
            }
            state.closed.store(true, Ordering::Relaxed);
            state.changed.store(true, Ordering::Relaxed);
        })?;
        Ok(Link { screen, shared, writer, asked: (cols, rows) })
    }

    /// La pantalla del programa, tal como va.
    pub fn screen(&self) -> MutexGuard<'_, Screen> {
        locked(&self.screen)
    }

    /// Si la pantalla pudo cambiar desde la última vez que se preguntó.
    pub fn take_changed(&self) -> bool {
        self.shared.changed.swap(false, Ordering::Relaxed)
    }

    /// Le escribe al programa tal cual, y vuelve la vista al final.
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.screen().scroll_to_end();
        self.shared.changed.store(true, Ordering::Relaxed);
        self.tell(bytes)
    }

    /// Lo mismo sin mover la vista: para avisos que no son de la persona,
    /// como que la ventana ganó o perdió el foco.
    pub fn tell(&mut self, bytes: &[u8]) -> Result<()> {
        if !bytes.is_empty() {
            self.writer.write_all(&frame(kind::INPUT, bytes))?;
        }
        Ok(())
    }

    /// Le pasa una tecla, un pegado o el ratón, en la forma que pidió.
    /// `origin` es la esquina del panel donde se dibuja.
    pub fn input(&mut self, event: &Event, origin: (u16, u16)) -> Result<()> {
        let mode = self.screen().mode();
        self.send(&keys::encode(event, mode, origin))
    }

    /// Pide ese tamaño. La pantalla cambia cuando el guardián lo aplica, en
    /// el mismo punto de lo escrito para todos.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        if cols == 0 || rows == 0 || (cols, rows) == self.asked {
            return Ok(());
        }
        self.asked = (cols, rows);
        self.writer.write_all(&frame(kind::RESIZE, &size_bytes(cols, rows)))?;
        Ok(())
    }

    /// Termina el programa.
    pub fn kill(&mut self) {
        let _ = self.writer.write_all(&frame(kind::KILL, &[]));
    }

    /// El programa terminó, o se perdió la conexión con su guardián.
    pub fn closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    /// Con qué código terminó el programa, si terminó.
    pub fn exit_code(&self) -> Option<i32> {
        Some(self.shared.exit.load(Ordering::Relaxed)).filter(|code| *code != NO_CODE)
    }
}

impl Drop for Link {
    /// Dejar de mirar no cierra el programa: solo suelta la conexión. Se
    /// despide antes, y cierra solo su mitad: el guardián cierra la otra al
    /// enterarse, y con eso termina el hilo que leía de él.
    fn drop(&mut self) {
        let _ = self.writer.write_all(&frame(kind::DETACH, &[]));
        let _ = self.writer.shutdown(Shutdown::Write);
    }
}

// ---- recados sueltos -----------------------------------------------------------

/// Le manda un mensaje al guardián sin esperar respuesta.
pub fn tell(socket: &Path, kind: u8, payload: &[u8]) -> Result<()> {
    let mut stream = Wire::connect(socket)
        .with_context(|| format!("no se pudo conectar con {}", socket.display()))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.write_all(&frame(kind, payload))?;
    Ok(())
}

/// Le pregunta algo al guardián y espera la respuesta `reply`.
fn ask(socket: &Path, kind: u8, payload: &[u8], reply: u8) -> Result<Vec<u8>> {
    let mut stream = Wire::connect(socket)
        .with_context(|| format!("no se pudo conectar con {}", socket.display()))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_read_timeout(Some(ASK_TIMEOUT))?;
    stream.write_all(&frame(kind, payload))?;
    loop {
        let (got, payload) =
            read_frame(&mut stream).map_err(|e| anyhow!("el panel no contestó: {e}"))?;
        if got == reply {
            return Ok(payload);
        }
        if got == kind::EXIT {
            bail!("el programa de ese panel ya terminó");
        }
    }
}

/// Los datos del panel de ese guardián.
pub fn info(socket: &Path) -> Result<Info> {
    let reply = ask(socket, kind::INFO, &[], kind::INFO_REPLY)?;
    Ok(Info::decode(&String::from_utf8_lossy(&reply)))
}

/// El texto que hay en la pantalla; con `history`, también lo de atrás.
pub fn text(socket: &Path, history: bool) -> Result<String> {
    let reply = ask(socket, kind::TEXT, &[u8::from(history)], kind::TEXT_REPLY)?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const SOON: Duration = Duration::from_secs(5);

    fn until(mut ready: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + SOON;
        while Instant::now() < end {
            if ready() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// El comando de una prueba: un guion de sh o, en Windows, de cmd.
    fn script(unix: &str, windows: &str) -> Vec<String> {
        match cfg!(windows) {
            true => ["cmd", "/v:on", "/c", windows].map(String::from).to_vec(),
            false => ["sh", "-c", unix].map(String::from).to_vec(),
        }
    }

    /// Un guardián corriendo `argv` en un hilo, y su socket.
    fn guard_of(dir: &Path, argv: Vec<String>, port: bool) -> (JoinHandle<Result<i32>>, PathBuf) {
        let spec = Spec {
            argv,
            title: "prueba".into(),
            tag: Some("claude:abc".into()),
            group: Some("casa".into()),
            dir: dir.to_path_buf(),
            cols: 40,
            rows: 8,
            port,
            ..Spec::default()
        };
        let server = thread::spawn(move || serve(spec));
        let socket = socket_of(dir, std::process::id());
        assert!(until(|| socket.exists()), "el guardián no abrió su socket");
        (server, socket)
    }

    #[cfg(unix)]
    fn guard(dir: &Path, script: &str) -> (JoinHandle<Result<i32>>, PathBuf) {
        guard_of(dir, vec!["sh".into(), "-c".into(), script.into()], false)
    }

    fn sees(link: &Link, needle: &str) -> bool {
        until(|| link.screen().text().contains(needle))
    }

    #[test]
    fn a_program_goes_on_with_nobody_watching_and_shows_everything_to_who_comes_back() {
        goes_on_alone(false);
    }

    /// Lo mismo por un puerto de esta máquina, que es como se habla con un
    /// guardián donde no hay sockets de archivo.
    #[test]
    fn a_guardian_behind_a_port_serves_the_same() {
        goes_on_alone(true);
    }

    fn goes_on_alone(port: bool) {
        let dir = tempfile::tempdir().unwrap();
        let argv = script(
            "printf 'listo\\n'; read x; echo \"vino: $x\"; read y; echo \"luego: $y\"; read z",
            "echo listo& set /p x=& echo vino: !x!& set /p y=& echo luego: !y!& set /p z=",
        );
        let (server, socket) = guard_of(dir.path(), argv, port);
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            let is_socket = std::fs::metadata(&socket).unwrap().file_type().is_socket();
            assert_eq!(is_socket, !port);
        }

        let mut link = Link::attach(&socket, 40, 8, Colors::default()).unwrap();
        assert!(sees(&link, "listo"), "{}", link.screen().text());
        link.send(b"hola\r").unwrap();
        assert!(sees(&link, "vino: hola"), "{}", link.screen().text());
        drop(link);

        // Nadie mira: se le puede escribir igual, y el programa sigue.
        tell(&socket, kind::INPUT, b"sin nadie\r").unwrap();
        assert!(until(|| text(&socket, false).is_ok_and(|t| t.contains("luego: sin nadie"))));

        // Otra ventana, de otro tamaño, llega tarde y lo ve todo.
        let mut link = Link::attach(&socket, 50, 10, Colors::default()).unwrap();
        assert!(sees(&link, "luego: sin nadie"), "{}", link.screen().text());
        assert_eq!(link.screen().size(), (50, 10));
        let shown = link.screen().lines();
        // La consola de Windows redibuja a su manera: ahí basta lo de arriba.
        if cfg!(unix) {
            assert_eq!(&shown[..2], ["listo", "hola"], "{shown:#?}");
        }

        let info = info(&socket).unwrap();
        assert_eq!(info.tag.as_deref(), Some("claude:abc"));
        assert_eq!(info.group.as_deref(), Some("casa"));
        assert_eq!((info.name.as_str(), info.cols, info.rows), ("prueba", 50, 10));
        assert_eq!((info.version, info.attached), (VERSION, 1));
        assert!(info.pid > 0);

        // Cerrar el panel termina el programa y se lleva el socket.
        link.kill();
        server.join().unwrap().unwrap();
        assert!(until(|| link.closed()));
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_size_reaches_the_program_and_the_screen_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let (server, socket) = guard(dir.path(), "stty size; read x; stty size; read y");
        let mut link = Link::attach(&socket, 40, 8, Colors::default()).unwrap();
        assert!(sees(&link, "8 40"), "{}", link.screen().text());
        link.resize(30, 6).unwrap();
        assert!(until(|| link.screen().size() == (30, 6)));
        link.send(b"\r").unwrap();
        assert!(sees(&link, "6 30"), "{}", link.screen().text());
        // Al terminar por su cuenta, quien mira se entera.
        link.send(b"\r").unwrap();
        assert_eq!(server.join().unwrap().unwrap(), 0);
        assert!(until(|| link.closed() && link.exit_code() == Some(0)));
    }

    #[cfg(unix)]
    #[test]
    fn who_arrives_during_a_full_screen_program_gets_what_was_under_it_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo antes; printf '\\033[?1049h\\033[Hdentro'; read x; \
                      printf '\\033[?1049l'; echo fuera; read y";
        let (server, socket) = guard(dir.path(), script);
        assert!(until(|| text(&socket, false).is_ok_and(|t| t.contains("dentro"))));

        let mut link = Link::attach(&socket, 40, 8, Colors::default()).unwrap();
        assert!(sees(&link, "dentro"));
        assert!(!link.screen().text().contains("antes"));
        link.send(b"\r").unwrap();
        assert!(sees(&link, "fuera"), "{}", link.screen().text());
        assert_eq!(link.screen().lines()[0], "antes");
        link.kill();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn the_panel_data_survives_odd_characters() {
        let info = Info {
            version: 1,
            pid: 42,
            tag: Some("codex:01a".into()),
            group: None,
            cwd: PathBuf::from("/tmp/una carpeta"),
            name: "con\ttab y\nsalto".into(),
            title: Some("✳ título".into()),
            cols: 80,
            rows: 24,
            attached: 2,
        };
        let back = Info::decode(&info.encode());
        assert_eq!(back.name, "con tab y salto");
        assert_eq!(Info { name: info.name.clone(), ..back }, info);
    }
}
