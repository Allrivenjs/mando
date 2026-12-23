//! El PTY de un programa: lanzarlo, leer lo que escribe, escribirle y
//! cambiarle el tamaño.

use anyhow::{Context, Result, anyhow};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// Lo que se le dice al programa que es su terminal.
const TERM: &str = "xterm-256color";
/// Variables de la terminal de fuera que no valen dentro: el programa
/// creería que habla con ella directamente.
const OUTER_ENV: [&str; 10] = [
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_LISTEN_ON",
    "KITTY_PUBLIC_KEY",
    "KITTY_INSTALLATION_DIR",
    "TERMINFO",
    "TERM_PROGRAM_VERSION",
    "TMUX",
    "TMUX_PANE",
    "ZELLIJ",
];
/// Lo que un agente le deja dicho de sí mismo a lo que lanza. A otro agente
/// abierto desde ahí no le toca: creería ser parte de esa conversación, y
/// alguna es una llave para hablarle. Las credenciales y la configuración que
/// haya puesto la persona se quedan como están.
const AGENT_ENV: [&str; 18] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
];
/// Cuánto se lee de una vez.
const READ_CHUNK: usize = 16 * 1024;

/// Aviso de que el programa escribió algo, o de que terminó.
pub type Notify = Box<dyn Fn() + Send>;

/// Un programa corriendo en su propio PTY.
pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    output: Receiver<Vec<u8>>,
    open: bool,
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

impl Pty {
    /// Lanza `argv` en un PTY de ese tamaño, con esas variables de más.
    pub fn spawn(
        argv: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
    ) -> Result<Pty> {
        Pty::spawn_notifying(argv, cwd, env, cols, rows, None)
    }

    /// Lo mismo, avisando por `notify` cada vez que hay algo que leer: así
    /// quien lo atiende puede dormir en vez de mirar cada tanto.
    pub fn spawn_notifying(
        argv: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
        notify: Option<Notify>,
    ) -> Result<Pty> {
        let (program, args) = argv.split_first().ok_or_else(|| anyhow!("falta el comando"))?;
        let pair =
            native_pty_system().openpty(size(cols, rows)).context("no se pudo abrir el PTY")?;
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        if let Some(cwd) = cwd {
            cmd.cwd(cwd);
        }
        // El programa ve el entorno de este proceso, como si se lanzara a
        // mano desde aquí. En Windows hay que decirlo: si no, la biblioteca
        // lo rehace con lo guardado en el registro, y se pierde lo que solo
        // vale para esta sesión (un PATH ajustado, por ejemplo).
        for (name, value) in std::env::vars_os() {
            cmd.env(name, value);
        }
        for name in OUTER_ENV.into_iter().chain(AGENT_ENV) {
            cmd.env_remove(name);
        }
        cmd.env("TERM", TERM);
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "mando");
        for (name, value) in env {
            cmd.env(name, value);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("no se pudo lanzar `{program}`"))?;
        // El lado del programa ya es suyo: aquí solo estorba para saber
        // cuándo termina.
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let (tx, output) = mpsc::channel();
        std::thread::Builder::new().name("mando-pty".into()).spawn(move || {
            let mut buf = vec![0u8; READ_CHUNK];
            let wake = || {
                if let Some(notify) = &notify {
                    notify();
                }
            };
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                        wake();
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    // Al terminar el programa la lectura falla: es el final.
                    Err(_) => break,
                }
            }
            drop(tx);
            wake();
        })?;
        Ok(Pty { master: pair.master, writer, child, output, open: true })
    }

    /// Lo que el programa escribió desde la última vez, sin esperar.
    pub fn read(&mut self) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        loop {
            match self.output.try_recv() {
                Ok(chunk) => chunks.push(chunk),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.open = false;
                    break;
                }
            }
        }
        chunks
    }

    /// Le escribe al programa, como si se tecleara.
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master.resize(size(cols, rows))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// El programa terminó y ya se leyó todo lo que escribió.
    pub fn closed(&self) -> bool {
        !self.open
    }

    /// Termina el programa.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// Con qué código terminó, si ya terminó.
    pub fn exit_code(&mut self) -> Option<u32> {
        self.child.try_wait().ok().flatten().map(|status| status.exit_code())
    }
}

impl Drop for Pty {
    /// Cerrar el panel cierra su programa.
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
