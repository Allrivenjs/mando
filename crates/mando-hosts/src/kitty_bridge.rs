//! Puente de control para un kitty que ya estaba abierto.
//!
//! kitty solo crea su socket de control al arrancar (`listen_on` no se puede
//! cambiar recargando la configuración). Pero a un proceso que él mismo lanza
//! con `launch --type=background --allow-remote-control` le hereda un canal
//! de control propio (`KITTY_LISTEN_ON=fd:N`), valga lo que valga
//! `allow_remote_control`. Este módulo es ese proceso: escucha en el socket
//! donde mando busca a ese kitty (`$XDG_RUNTIME_DIR/kitty-<pid>`) y pasa cada
//! petición por el canal heredado.
//!
//! El canal es uno solo y las respuestas no dicen a qué petición pertenecen,
//! así que se atiende un cliente a la vez. Si un cliente se va sin leer su
//! respuesta, esa respuesta quedaría para el siguiente; antes de atender a
//! otro se manda una petición marcada y se descarta todo hasta su respuesta.

use anyhow::{Context, Result, anyhow, bail};
use mando_core::util::sh_quote;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Nombre del subcomando, para armar la línea que se pega en kitty.
pub const SUBCOMMAND: &str = "kitty-bridge";

const PREFIX: &[u8] = b"\x1bP@kitty-cmd";
const TERMINATOR: &[u8] = b"\x1b\\";
/// Tope de un mensaje: muy por encima de un historial de ventana completo.
const MAX_FRAME: usize = 256 << 20;
/// Un cliente que no envía ni recibe nada en este tiempo se suelta.
const IDLE: Duration = Duration::from_secs(30);
/// Espera de la respuesta a la petición marcada.
const SYNC_TIMEOUT: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Acción de kitty que lanza el puente para ese kitty. Sirve tal cual en un
/// `map` de `kitty.conf` y en la consola de kitty (`kitty_shell`).
pub fn launch_line(mando_exe: &Path) -> String {
    let exe = sh_quote(&mando_exe.to_string_lossy());
    format!("launch --type=background --allow-remote-control {exe} {SUBCOMMAND}")
}

// ---- mensajes ---------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct Malformed;

/// Parte un flujo de bytes en mensajes completos del protocolo de kitty:
/// `ESC P @kitty-cmd <json> ESC \`.
#[derive(Default)]
struct Frames {
    buf: Vec<u8>,
    /// Hasta aquí ya se buscó el terminador sin encontrarlo.
    scanned: usize,
}

impl Frames {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, Malformed> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let head = self.buf.len().min(PREFIX.len());
            if self.buf[..head] != PREFIX[..head] {
                return Err(Malformed);
            }
            let from = self.scanned.saturating_sub(TERMINATOR.len() - 1);
            let Some(at) = find(&self.buf[from..], TERMINATOR) else {
                self.scanned = self.buf.len();
                break;
            };
            let end = from + at + TERMINATOR.len();
            out.push(self.buf.drain(..end).collect());
            self.scanned = 0;
        }
        if self.buf.len() > MAX_FRAME {
            return Err(Malformed);
        }
        Ok(out)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Petición que kitty no conoce: responde con un error que la nombra, y eso
/// basta para reconocer su respuesta entre las atrasadas.
fn sync_frame(marker: &str) -> Vec<u8> {
    let body = serde_json::json!({ "cmd": marker, "version": [0, 14, 2], "no_response": false });
    let mut frame = PREFIX.to_vec();
    frame.extend_from_slice(body.to_string().as_bytes());
    frame.extend_from_slice(TERMINATOR);
    frame
}

// ---- relevo -----------------------------------------------------------------

enum Event {
    /// Mensaje completo que llegó desde kitty.
    Reply(Vec<u8>),
    /// kitty cerró el canal.
    KittyGone,
    /// El cliente de esa sesión envió mensajes, ya reenviados a kitty.
    Requests {
        session: u64,
        count: usize,
    },
    ClientGone {
        session: u64,
    },
}

/// Lado de escritura hacia kitty. Solo escribe la sesión en curso: un hilo de
/// una sesión ya cerrada no puede colar bytes.
struct Upstream {
    stream: UnixStream,
    session: u64,
}

/// Lee del canal de kitty y entrega cada mensaje completo. `on_gone` corre
/// cuando kitty cierra el canal: el bucle principal puede estar esperando a
/// un cliente que ya nunca va a llegar.
fn kitty_reader(mut stream: UnixStream, tx: Sender<Event>, on_gone: impl FnOnce()) {
    let mut frames = Frames::default();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Ok(complete) = frames.push(&chunk[..read]) else { break };
        for frame in complete {
            if tx.send(Event::Reply(frame)).is_err() {
                return;
            }
        }
    }
    let _ = tx.send(Event::KittyGone);
    on_gone();
}

/// Lee de un cliente y reenvía a kitty solo mensajes completos: uno a medias
/// se pegaría al del cliente siguiente.
fn client_reader(
    mut client: UnixStream,
    session: u64,
    upstream: Arc<Mutex<Upstream>>,
    tx: Sender<Event>,
) {
    let mut frames = Frames::default();
    let mut chunk = vec![0u8; 64 * 1024];
    'read: loop {
        let read = match client.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Ok(complete) = frames.push(&chunk[..read]) else { break };
        if complete.is_empty() {
            continue;
        }
        {
            let Ok(mut up) = upstream.lock() else { break };
            if up.session != session {
                break;
            }
            for frame in &complete {
                if up.stream.write_all(frame).is_err() {
                    break 'read;
                }
            }
        }
        if tx.send(Event::Requests { session, count: complete.len() }).is_err() {
            return;
        }
    }
    let _ = tx.send(Event::ClientGone { session });
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Estado del canal al terminar: `true` si no quedan respuestas en camino.
    Done {
        clean: bool,
    },
    KittyGone,
}

/// Descarta respuestas atrasadas. `Done { clean: false }` si kitty no
/// respondió a tiempo.
fn resync(upstream: &Mutex<Upstream>, rx: &Receiver<Event>, marker: &str) -> Outcome {
    {
        let Ok(mut up) = upstream.lock() else { return Outcome::KittyGone };
        if up.stream.write_all(&sync_frame(marker)).is_err() {
            return Outcome::KittyGone;
        }
    }
    let deadline = Instant::now() + SYNC_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Event::Reply(frame)) if find(&frame, marker.as_bytes()).is_some() => {
                return Outcome::Done { clean: true };
            }
            Ok(Event::KittyGone) => return Outcome::KittyGone,
            Ok(_) => {}
            Err(_) => return Outcome::Done { clean: false },
        }
    }
}

/// Atiende a un cliente hasta que se va. El canal llega limpio.
fn serve(
    client: UnixStream,
    session: u64,
    upstream: &Arc<Mutex<Upstream>>,
    rx: &Receiver<Event>,
    tx: &Sender<Event>,
) -> Outcome {
    let _ = client.set_write_timeout(Some(WRITE_TIMEOUT));
    let Ok(reader) = client.try_clone() else { return Outcome::Done { clean: true } };
    let mut writer = &client;
    {
        let (upstream, tx) = (Arc::clone(upstream), tx.clone());
        thread::spawn(move || client_reader(reader, session, upstream, tx));
    }
    let (mut requests, mut replies) = (0usize, 0usize);
    let outcome = loop {
        match rx.recv_timeout(IDLE) {
            Ok(Event::Reply(frame)) => {
                replies += 1;
                // Si el cliente ya no está, la respuesta se pierde con él.
                let _ = writer.write_all(&frame);
            }
            Ok(Event::Requests { session: s, count }) if s == session => requests += count,
            Ok(Event::ClientGone { session: s }) if s == session => {
                // Sin peticiones, o con una y su respuesta, el canal sigue
                // limpio. En cualquier otro caso (sin respuesta, por partes)
                // no se sabe si falta alguna.
                break Outcome::Done { clean: matches!((requests, replies), (0, 0) | (1, 1)) };
            }
            Ok(Event::KittyGone) => break Outcome::KittyGone,
            // Eventos de una sesión anterior.
            Ok(_) => {}
            Err(_) => break Outcome::Done { clean: false },
        }
    };
    // Suelta al cliente y, con él, a su hilo de lectura.
    let _ = client.shutdown(Shutdown::Both);
    outcome
}

/// Bucle principal: un cliente a la vez sobre el canal de kitty.
fn relay(
    listener: UnixListener,
    kitty: UnixStream,
    on_gone: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let _ = kitty.set_write_timeout(Some(WRITE_TIMEOUT));
    let upstream = Arc::new(Mutex::new(Upstream {
        stream: kitty.try_clone().context("canal de kitty")?,
        session: 0,
    }));
    {
        let tx = tx.clone();
        thread::spawn(move || kitty_reader(kitty, tx, on_gone));
    }
    let mut clean = true;
    let mut session = 0u64;
    loop {
        let (client, _) = listener.accept().context("el socket del puente dejó de aceptar")?;
        session += 1;
        match upstream.lock() {
            Ok(mut up) => up.session = session,
            Err(_) => bail!("canal de kitty inutilizable"),
        }
        // Lo que llegó sin nadie conectado no es de este cliente.
        loop {
            match rx.try_recv() {
                Ok(Event::KittyGone) => return Ok(()),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if !clean {
            let marker = format!("mando_sync_{}_{session}", std::process::id());
            match resync(&upstream, &rx, &marker) {
                Outcome::KittyGone => return Ok(()),
                // kitty no responde: este cliente no se puede atender.
                Outcome::Done { clean: false } => continue,
                Outcome::Done { clean: true } => {}
            }
        }
        match serve(client, session, &upstream, &rx, &tx) {
            Outcome::KittyGone => return Ok(()),
            Outcome::Done { clean: now } => clean = now,
        }
    }
}

// ---- arranque ---------------------------------------------------------------

/// Descriptor del canal heredado, de `KITTY_LISTEN_ON=fd:N`.
fn inherited_fd(listen_on: Option<&str>) -> Result<RawFd> {
    let how = "este comando no se corre a mano: lo lanza kitty (ver `mando doctor`)";
    let value = listen_on.ok_or_else(|| anyhow!("kitty no pasó un canal de control; {how}"))?;
    value
        .strip_prefix("fd:")
        .and_then(|n| n.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| anyhow!("KITTY_LISTEN_ON={value} no es un canal heredado; {how}"))
}

/// Deja libre la ruta del socket, o avisa que ese kitty ya tiene control.
fn claim(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Err(_) => Ok(true),
        Ok(meta) if !meta.file_type().is_socket() => {
            bail!("{} existe y no es un socket", path.display())
        }
        // Alguien atiende: el propio kitty u otro puente.
        Ok(_) if UnixStream::connect(path).is_ok() => Ok(false),
        Ok(_) => {
            std::fs::remove_file(path)
                .with_context(|| format!("no se pudo quitar el socket viejo {}", path.display()))?;
            Ok(true)
        }
    }
}

/// `mando kitty-bridge`: corre hasta que ese kitty se cierra.
pub fn run() -> Result<()> {
    let fd = inherited_fd(std::env::var("KITTY_LISTEN_ON").ok().as_deref())?;
    let kitty_pid = std::os::unix::process::parent_id();
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("falta XDG_RUNTIME_DIR"))?;
    let path = runtime.join(format!("{}{kitty_pid}", crate::kitty::SOCKET_PREFIX));
    if !claim(&path)? {
        return Ok(());
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("no se pudo crear {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

    // SAFETY: kitty abrió este descriptor para este proceso y lo anunció en
    // KITTY_LISTEN_ON; nada más en el programa lo usa ni lo cierra.
    let kitty = unsafe { UnixStream::from_raw_fd(fd) };
    let socket = path.clone();
    let result = relay(listener, kitty, move || {
        let _ = std::fs::remove_file(&socket);
        std::process::exit(0);
    });
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str) -> Vec<u8> {
        [PREFIX, json.as_bytes(), TERMINATOR].concat()
    }

    #[test]
    fn frames_are_split_wherever_the_bytes_are_cut() {
        let stream = [frame(r#"{"cmd":"ls"}"#), frame(r#"{"ok":true}"#)].concat();
        for cut in 0..=stream.len() {
            let mut frames = Frames::default();
            let mut got = frames.push(&stream[..cut]).unwrap();
            got.extend(frames.push(&stream[cut..]).unwrap());
            assert_eq!(got, [frame(r#"{"cmd":"ls"}"#), frame(r#"{"ok":true}"#)], "corte en {cut}");
            assert!(frames.buf.is_empty());
        }
        // Byte a byte, incluido el terminador partido en dos lecturas.
        let mut frames = Frames::default();
        let got: Vec<Vec<u8>> = stream.iter().flat_map(|b| frames.push(&[*b]).unwrap()).collect();
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn bytes_that_are_not_the_protocol_are_rejected() {
        assert_eq!(Frames::default().push(b"GET / HTTP/1.1\r\n"), Err(Malformed));
        assert_eq!(Frames::default().push(b"\x1bPotra-cosa"), Err(Malformed));
        // Basura pegada después de un mensaje válido.
        let mut frames = Frames::default();
        assert_eq!(frames.push(&[frame("{}"), b"x".to_vec()].concat()), Err(Malformed));
        // Un prefijo a medias todavía puede ser válido.
        assert_eq!(Frames::default().push(b"\x1bP@kit"), Ok(vec![]));
    }

    #[test]
    fn sync_frame_is_one_protocol_message_naming_the_marker() {
        let sync = sync_frame("mando_sync_1_2");
        assert_eq!(Frames::default().push(&sync), Ok(vec![sync.clone()]));
        let json: serde_json::Value =
            serde_json::from_slice(&sync[PREFIX.len()..sync.len() - TERMINATOR.len()]).unwrap();
        assert_eq!(json["cmd"], "mando_sync_1_2");
        assert_eq!(json["no_response"], false);
    }

    #[test]
    fn launch_line_quotes_the_path() {
        assert_eq!(
            launch_line(Path::new("/home/u/.local/bin/mando")),
            "launch --type=background --allow-remote-control /home/u/.local/bin/mando kitty-bridge"
        );
        assert!(launch_line(Path::new("/mi carpeta/mando")).contains(" '/mi carpeta/mando' "));
    }

    #[test]
    fn inherited_fd_only_accepts_what_kitty_passes() {
        assert_eq!(inherited_fd(Some("fd:7")).unwrap(), 7);
        assert!(inherited_fd(None).is_err());
        assert!(inherited_fd(Some("unix:/run/user/1000/kitty-1")).is_err());
        assert!(inherited_fd(Some("fd:1")).is_err());
        assert!(inherited_fd(Some("fd:x")).is_err());
    }

    /// kitty de mentira en el otro extremo del canal: responde a cada
    /// petición con su propio nombre, o como kitty ante una desconocida.
    fn fake_kitty(mut end: UnixStream) {
        thread::spawn(move || {
            let mut frames = Frames::default();
            let mut chunk = [0u8; 4096];
            loop {
                let Ok(read @ 1..) = end.read(&mut chunk) else { return };
                for request in frames.push(&chunk[..read]).unwrap() {
                    let body = &request[PREFIX.len()..request.len() - TERMINATOR.len()];
                    let json: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let cmd = json["cmd"].as_str().unwrap();
                    if json["no_response"] == true {
                        continue;
                    }
                    let reply = if cmd.starts_with("mando_sync_") {
                        format!(r#"{{"ok":false,"error":"Unknown command: {cmd}"}}"#)
                    } else {
                        format!(r#"{{"ok":true,"data":"{cmd}"}}"#)
                    };
                    end.write_all(&frame(&reply)).unwrap();
                }
            }
        });
    }

    fn request(cmd: &str, no_response: bool) -> Vec<u8> {
        frame(&format!(r#"{{"cmd":"{cmd}","version":[0,51,1],"no_response":{no_response}}}"#))
    }

    fn read_reply(client: &mut UnixStream) -> String {
        let mut frames = Frames::default();
        let mut chunk = [0u8; 4096];
        loop {
            let read = client.read(&mut chunk).unwrap();
            assert!(read > 0, "el puente cerró sin responder");
            if let Some(reply) = frames.push(&chunk[..read]).unwrap().pop() {
                return String::from_utf8(
                    reply[PREFIX.len()..reply.len() - TERMINATOR.len()].to_vec(),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn each_client_gets_its_own_reply_even_after_one_leaves_early() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kitty-1");
        let listener = UnixListener::bind(&path).unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        fake_kitty(theirs);
        thread::spawn(move || relay(listener, ours, || {}));
        let ask = |cmd: &str| {
            let mut client = UnixStream::connect(&path).unwrap();
            client.write_all(&request(cmd, false)).unwrap();
            read_reply(&mut client)
        };

        assert_eq!(ask("ls"), r#"{"ok":true,"data":"ls"}"#);

        // Un cliente pregunta y se va sin leer: su respuesta no debe caerle
        // al siguiente.
        let mut gone = UnixStream::connect(&path).unwrap();
        gone.write_all(&request("get-text", false)).unwrap();
        drop(gone);
        assert_eq!(ask("ls"), r#"{"ok":true,"data":"ls"}"#);

        // Uno que no espera respuesta, y uno que solo se conecta.
        let mut quiet = UnixStream::connect(&path).unwrap();
        quiet.write_all(&request("send-text", true)).unwrap();
        drop(quiet);
        drop(UnixStream::connect(&path).unwrap());
        assert_eq!(ask("focus-window"), r#"{"ok":true,"data":"focus-window"}"#);

        // Uno que manda medio mensaje y se va no estropea al siguiente.
        let mut half = UnixStream::connect(&path).unwrap();
        half.write_all(&request("launch", false)[..20]).unwrap();
        drop(half);
        assert_eq!(ask("ls"), r#"{"ok":true,"data":"ls"}"#);

        // Varios a la vez: cada uno recibe lo suyo.
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                thread::spawn(move || {
                    let cmd = format!("cmd{i}");
                    let mut client = UnixStream::connect(&path).unwrap();
                    client.write_all(&request(&cmd, false)).unwrap();
                    assert_eq!(read_reply(&mut client), format!(r#"{{"ok":true,"data":"{cmd}"}}"#));
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn claim_frees_a_dead_socket_and_respects_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kitty-1");
        assert!(claim(&path).unwrap());

        let listener = UnixListener::bind(&path).unwrap();
        assert!(!claim(&path).unwrap(), "con alguien escuchando no se toca");
        drop(listener);
        assert!(path.exists());
        assert!(claim(&path).unwrap(), "sin nadie escuchando se limpia");
        assert!(!path.exists());

        std::fs::write(&path, "no soy un socket").unwrap();
        assert!(claim(&path).is_err());
    }
}
