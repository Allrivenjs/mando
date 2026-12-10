//! Por dónde se habla con un guardián.
//!
//! En Unix, un socket en su carpeta: solo entra quien puede abrir el
//! archivo. Donde no hay sockets de archivo (Windows), un puerto de esta
//! misma máquina: en el lugar del socket queda un archivo que dice cuál es
//! y la clave que hay que decir al entrar, y ese archivo solo lo lee su
//! dueño. Lo que se habla por uno y por otro es lo mismo.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

/// Largo de la clave, en letras.
const KEY_LEN: usize = 32;
/// Cuánto se espera a que quien llega diga la clave.
const KEY_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Con esto empieza el archivo que anota un puerto.
const PORT_MARK: &str = "tcp";
/// Extensión del archivo mientras se escribe.
const OPENING: &str = "abriendo";

/// Una conexión con un guardián, o de un guardián con quien lo mira.
pub enum Wire {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// El puerto y la clave anotados en ese texto.
fn port_note(text: &str) -> Option<(SocketAddr, &str)> {
    let mut words = text.split_whitespace();
    let (mark, addr, key) = (words.next()?, words.next()?, words.next()?);
    (mark == PORT_MARK && key.len() == KEY_LEN).then_some((addr.parse().ok()?, key))
}

impl Wire {
    /// Se conecta con el guardián de `path`: un socket, o el archivo que
    /// anota su puerto.
    pub fn connect(path: &Path) -> io::Result<Wire> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if std::fs::metadata(path)?.file_type().is_socket() {
                return UnixStream::connect(path).map(Wire::Unix);
            }
        }
        let text = std::fs::read_to_string(path)?;
        let (addr, key) = port_note(&text).ok_or_else(|| invalid("no es la nota de un puerto"))?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        // Las teclas son mensajes mínimos: que no esperen a juntarse.
        stream.set_nodelay(true)?;
        stream.write_all(key.as_bytes())?;
        Ok(Wire::Tcp(stream))
    }

    pub fn try_clone(&self) -> io::Result<Wire> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.try_clone().map(Wire::Unix),
            Wire::Tcp(stream) => stream.try_clone().map(Wire::Tcp),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.set_write_timeout(timeout),
            Wire::Tcp(stream) => stream.set_write_timeout(timeout),
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.set_read_timeout(timeout),
            Wire::Tcp(stream) => stream.set_read_timeout(timeout),
        }
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.shutdown(how),
            Wire::Tcp(stream) => stream.shutdown(how),
        }
    }
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.read(buf),
            Wire::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.write(buf),
            Wire::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Wire::Unix(stream) => stream.flush(),
            Wire::Tcp(stream) => stream.flush(),
        }
    }
}

enum Listener {
    #[cfg(unix)]
    Unix(UnixListener),
    Tcp(TcpListener),
}

/// Por donde un guardián recibe a quien quiera verlo.
pub struct Door {
    listener: Listener,
    /// La clave que hay que decir al entrar por un puerto.
    key: Option<String>,
}

/// Una clave que nadie adivina. La biblioteca estándar siembra cada tabla
/// de dispersión con azar del sistema: de ahí sale.
fn fresh_key() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let word = |salt: u32| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", word(std::process::id()), word(1))
}

/// Escribe un archivo que solo lee su dueño. En Windows eso lo da la
/// carpeta, que está dentro de su perfil.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

impl Door {
    /// Abre la entrada del guardián y deja en `path` cómo llegar: el socket
    /// mismo o, con `port` (y siempre donde no hay sockets de archivo), la
    /// nota de un puerto. `path` aparece ya listo para conectarse.
    pub fn open(path: &Path, port: bool) -> io::Result<Door> {
        let _ = std::fs::remove_file(path);
        #[cfg(unix)]
        if !port {
            return Ok(Door { listener: Listener::Unix(UnixListener::bind(path)?), key: None });
        }
        #[cfg(not(unix))]
        let _ = port;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let key = fresh_key();
        let note = format!("{PORT_MARK} {} {key}\n", listener.local_addr()?);
        let fresh = path.with_extension(OPENING);
        write_private(&fresh, &note)?;
        std::fs::rename(&fresh, path)?;
        Ok(Door { listener: Listener::Tcp(listener), key: Some(key) })
    }

    /// Espera a la próxima conexión. La clave se le pide aparte, con
    /// [`admitted`]: así una que no la dice no tiene esperando a las demás.
    pub fn accept(&self) -> io::Result<Wire> {
        match &self.listener {
            #[cfg(unix)]
            Listener::Unix(listener) => listener.accept().map(|(stream, _)| Wire::Unix(stream)),
            Listener::Tcp(listener) => {
                let (stream, _) = listener.accept()?;
                stream.set_nodelay(true)?;
                Ok(Wire::Tcp(stream))
            }
        }
    }

    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

/// Si quien llegó por `wire` puede quedarse: dijo la clave, o no hace falta
/// porque entró por un socket que ya tuvo que poder abrir.
pub fn admitted(wire: &mut Wire, key: Option<&str>) -> bool {
    let Some(key) = key else {
        return true;
    };
    let mut said = [0u8; KEY_LEN];
    let _ = wire.set_read_timeout(Some(KEY_TIMEOUT));
    let right = wire.read_exact(&mut said).is_ok() && said == key.as_bytes();
    let _ = wire.set_read_timeout(None);
    right
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_lets_in_only_who_says_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("7.sock");
        let door = Door::open(&path, true).unwrap();
        let key = door.key().unwrap().to_string();
        assert_eq!(key.len(), KEY_LEN);
        assert!(!path.with_extension(OPENING).exists());

        // Quien lee la nota entra, y lo que escribe llega.
        let mut client = Wire::connect(&path).unwrap();
        let mut inside = door.accept().unwrap();
        assert!(admitted(&mut inside, door.key()));
        client.write_all(b"hola").unwrap();
        let mut got = [0u8; 4];
        inside.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hola");

        // Quien llega al puerto sin la clave, no.
        let (addr, _) = port_note(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut stranger = TcpStream::connect(addr).unwrap();
        stranger.write_all(&[b'x'; KEY_LEN]).unwrap();
        let mut outside = door.accept().unwrap();
        assert!(!admitted(&mut outside, door.key()));
    }

    #[test]
    fn two_keys_are_never_the_same() {
        let (a, b) = (fresh_key(), fresh_key());
        assert_ne!(a, b);
        assert!(a.len() == KEY_LEN && a.bytes().all(|c| c.is_ascii_hexdigit()));
        // Las dos mitades de una clave tampoco.
        assert_ne!(a[..16], a[16..]);
    }

    #[test]
    fn a_note_that_is_not_one_is_refused() {
        let key = "a".repeat(KEY_LEN);
        let good = format!("tcp 127.0.0.1:4000 {key}\n");
        assert_eq!(port_note(&good), Some(("127.0.0.1:4000".parse().unwrap(), key.as_str())));
        for bad in ["", "tcp 127.0.0.1:4000", "tcp nada clave", "udp 127.0.0.1:4000 x"] {
            assert_eq!(port_note(bad), None, "{bad}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nota");
        std::fs::write(&path, "cualquier cosa").unwrap();
        assert!(Wire::connect(&path).is_err());
        assert!(Wire::connect(&dir.path().join("no-existe")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_the_door_is_a_socket_file_with_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("7.sock");
        let door = Door::open(&path, false).unwrap();
        assert_eq!(door.key(), None);
        let mut client = Wire::connect(&path).unwrap();
        let mut inside = door.accept().unwrap();
        assert!(admitted(&mut inside, door.key()));
        assert!(matches!((&client, &inside), (Wire::Unix(_), Wire::Unix(_))));
        client.write_all(b"x").unwrap();
        let mut got = [0u8; 1];
        inside.read_exact(&mut got).unwrap();
    }
}
