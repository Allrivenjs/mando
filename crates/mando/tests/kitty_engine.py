"""La ventana de mando contra el motor de kitty de verdad, sin abrir ninguna
ventana: lo que mando escribe lo lee el intérprete de escapes de kitty, y las
teclas van codificadas por el propio kitty según el teclado que mando le pidió.

Lo corre la prueba `the_window_works_on_the_real_kitty_engine`, con el intérprete
de Python que trae kitty (`kitty +runpy`) y las carpetas aparte de la prueba.
Sale con 77 si este kitty no deja usar su motor así.
"""
import base64
import fcntl
import os
import pty
import select
import shutil
import struct
import sys
import termios
import time

try:
    import kitty.fast_data_types as f
    from kitty.options.types import defaults

    f.set_options(defaults)
    for needed in ("test_create_write_buffer", "test_commit_write_buffer", "test_parse_written_data"):
        getattr(f.Screen, needed)
    f.encode_key_for_tty(key=f.GLFW_FKEY_ENTER, key_encoding_flags=1)
except Exception as error:  # noqa: BLE001
    print("este kitty no sirve para la prueba:", repr(error))
    sys.exit(77)

ROWS, COLS = 30, 120
WAIT = 10.0
mando = sys.argv[1]


class Kitty:
    """Lo que el motor le pide a la aplicación: aquí se anota o se contesta."""

    def __init__(self):
        self.master = -1
        self.clipboard = b""
        self.title = ""

    def write(self, data):
        os.write(self.master, bytes(data))

    def on_da1(self):
        os.write(self.master, b"\x1b[?62;c")

    def clipboard_control(self, data, is_partial=False):
        self.clipboard += bytes(data)

    def title_changed(self, title):
        self.title = bytes(title).decode(errors="replace")

    def __getattr__(self, name):
        return lambda *args, **kwargs: None


app = Kitty()
screen = f.Screen(app, ROWS, COLS, 200, 10, 20, 0, app)
errors = []
failed = []
alive = True


def dump(*args):
    if len(args) > 2 and args[1] == "error":
        errors.append(str(args[2]))


def feed(data):
    data = memoryview(data)
    while data:
        dest = screen.test_create_write_buffer()
        taken = screen.test_commit_write_buffer(data, dest)
        data = data[taken:]
        screen.test_parse_written_data(dump)


def text():
    return "\n".join(str(screen.line(y)) for y in range(ROWS))


def pump(until, wait=WAIT):
    """Lee lo que mando escriba hasta que se cumpla `until` o pase el plazo."""
    global alive
    end = time.monotonic() + wait
    while time.monotonic() < end:
        if until():
            return True
        if not alive:
            return until()
        ready, _, _ = select.select([app.master], [], [], 0.05)
        if not ready:
            continue
        try:
            data = os.read(app.master, 65536)
        except OSError:
            data = b""
        if not data:
            alive = False
            continue
        feed(data)
    return until()


def shows(needle):
    return pump(lambda: needle in text())


def check(what, ok):
    print(("ok     " if ok else "FALLA  ") + what)
    if not ok:
        failed.append(what)


def value(name):
    got = getattr(screen, name)
    return got() if callable(got) else got


def press(key, mods=0, text=""):
    """Una tecla, como la mandaría kitty con el teclado que hay pedido ahora."""
    data = f.encode_key_for_tty(
        key=key,
        mods=mods,
        text=text,
        key_encoding_flags=screen.current_key_encoding_flags(),
        cursor_key_mode=bool(value("cursor_key_mode")),
    )
    os.write(app.master, data.encode())
    return data


def write(line):
    for char in line:
        press(ord(char), text=char)


pid, app.master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    env = {k: v for k, v in os.environ.items() if not k.startswith("KITTY_")}
    env["TERM"] = "xterm-kitty"
    os.execve(mando, [mando, "ventana"], env)

ENTER, ESC, F1, F2 = f.GLFW_FKEY_ENTER, f.GLFW_FKEY_ESCAPE, f.GLFW_FKEY_F1, f.GLFW_FKEY_F2

check("la ventana se dibuja", shows("Nada abierto en esta ventana"))
check("kitty concedió el teclado moderno que mando pidió", screen.current_key_encoding_flags() == 1)
check("mando pidió los avisos de foco", bool(value("focus_tracking_enabled")))
check("mando pidió el pegado en bloque", bool(value("in_bracketed_paste_mode")))
check("la ventana usa la pantalla alterna", not value("is_main_linebuf"))
check("el título de la ventana es de mando", "mando" in app.title)

press(ord("n"), text="n")
check("`n` pregunta en qué carpeta", shows("¿en qué carpeta?"))
press(ENTER)
check("enter abre la sesión embebida en la de siempre", shows("agente falso listo"))
write("hola")
check("enter sale como lo de siempre", press(ENTER) == "\r")
check("lo escrito llega al agente", shows("eco: hola"))

check("F2 sale como la manda el teclado moderno", press(F2) == "\x1b[Q")
check("F2 lleva a la barra", shows("teclado en la barra"))
press(F2)
check("F2 vuelve al chat", shows("ctrl+espacio atajos"))
press(F1)
check("F1 abre los comandos", shows("Ir a la barra de sesiones"))
check("esc sale como escape del teclado moderno", press(ESC) == "\x1b[27u")
check("esc cierra los comandos", pump(lambda: "Ir a la barra de sesiones" not in text()))

# La tecla de mando, para un teclado sin fila de funciones.
check(
    "ctrl+espacio sale como tecla del teclado moderno",
    press(ord(" "), mods=f.GLFW_MOD_CONTROL) == "\x1b[32;5u",
)
check("ctrl+espacio lista los atajos", shows("y después una tecla"))
press(ESC)
check("esc cierra los atajos", pump(lambda: "atajos de mando" not in text()))

press(F1)
shows("Ir a la barra de sesiones")
write("terminal")
pump(lambda: "Ir a la barra de sesiones" not in text())
press(ENTER)
check("una terminal suelta desde los comandos", shows("2/2"))
check("alt+1 sale como tecla del teclado moderno", press(ord("1"), mods=f.GLFW_MOD_ALT) == "\x1b[49;3u")
check("alt+1 lleva a la primera sesión", shows("1/2"))
press(f.GLFW_FKEY_DOWN, mods=f.GLFW_MOD_ALT)
check("alt+↓ lleva a la siguiente", shows("2/2"))

if shutil.which("python3"):
    write("espia")
    press(ENTER)
    check("un programa pide el teclado moderno dentro del panel", shows("espia lista"))
    check("y recibe respuesta a lo que pregunta", shows("^[[?1u") and shows("^[]11;rgb:"))
    press(ENTER, mods=f.GLFW_MOD_SHIFT)
    check("mayús+enter le llega distinguible", shows("rx ^[[13;2u"))
    press(ENTER)
    check("enter le llega como enter", shows("rx <0d>"))
    press(f.GLFW_FKEY_PAGE_UP)
    check("RePág le llega entera", shows("rx ^[[5~") and "rx ^[[5~u" not in text())
    press(ord("c"), mods=f.GLFW_MOD_CONTROL)
    check("ctrl+c le llega como tecla", shows("rx ^[[99;5u"))
    os.write(app.master, b"\x1b[200~pegado\x1b[201~")
    check("un pegado le llega marcado", shows("rx ^[[200~pegado^[[201~"))
    press(ord("q"), text="q")
    check("al salir, el programa deja la terminal como estaba", shows("espia fuera"))

# Lo que un programa pinta llega a kitty como lo pidió: los colores de la
# paleta siguen siendo de la paleta (kitty los dibuja con los del tema que
# tengas), y lo ancho ocupa lo mismo que fuera de mando.
write("printf '\\033[31mrojo\\033[91mvivo\\033[38;5;208mnaranja\\033[38;2;10;20;30mexacto\\033[0;1;4mfuerte\\033[0m\\n'")
press(ENTER)


def row_with(needle):
    return next((y for y in range(ROWS) if needle in str(screen.line(y))), None)


if pump(lambda: row_with("rojovivonaranjaexactofuerte") is not None):
    ansi = screen.line(row_with("rojovivonaranjaexactofuerte")).as_ansi()

    def codes(word):
        """Los atributos que kitty anota justo antes de esa palabra."""
        return ansi.split(word)[0].rsplit("\x1b[", 1)[1].rstrip("m").split(";")

    check("los colores de la paleta llegan como colores de la paleta", "31" in codes("rojo") and codes("vivo") == ["91"])
    check("los de 256 y los exactos llegan tal cual", codes("naranja") == ["38:5:208"] and codes("exacto") == ["38:2:10:20:30"])
    check("negrita y subrayado llegan, y el color vuelve al de siempre", {"1", "4", "39"} <= set(codes("fuerte")))
else:
    check("la terminal embebida pinta con colores", False)

write("printf '日本🙂|\\n123456|\\n'")
press(ENTER)
if pump(lambda: row_with("│日本🙂|") is not None and row_with("│123456|") is not None):
    bar = [[screen.line(row_with(needle))[x] for x in range(COLS)].index("|") for needle in ("│日本🙂|", "│123456|")]
    check(f"lo ancho ocupa lo mismo dentro que fuera (columnas {bar})", bar[0] == bar[1])
else:
    check("la terminal embebida escribe caracteres anchos", False)

write("echo frase para copiar")
press(ENTER)
found = pump(lambda: any(str(screen.line(y)).rstrip().endswith("│frase para copiar") for y in range(ROWS)))
check("la terminal embebida contesta", found)
if found:
    row = next(y for y in range(ROWS) if str(screen.line(y)).rstrip().endswith("│frase para copiar"))
    col = str(screen.line(row)).index("│frase") + 1
    for code, x, last in ((0, col, "M"), (32, col + 5, "M"), (32, col + 9, "M"), (0, col + 9, "m")):
        os.write(app.master, f"\x1b[<{code};{x + 1};{row + 1}{last}".encode())
    pump(lambda: app.clipboard != b"")
    target, _, payload = app.clipboard.partition(b";")
    copied = base64.b64decode(payload).decode(errors="replace") if payload else ""
    check(f"arrastrar copia al portapapeles de kitty (llegó {copied!r})", copied == "frase para")

check("kitty entendió todo lo que mando escribió" + (": " + "; ".join(errors[:3]) if errors else ""), not errors)

press(F2)
shows("teclado en la barra")
press(ord("q"), text="q")
check("salir desde la barra pregunta antes", shows("¿salir de mando?"))
press(ord("s"), text="s")
pump(lambda: not alive)
check("la ventana cierra", not alive)
check("al cerrar devuelve el teclado", screen.current_key_encoding_flags() == 0)
check("y la pantalla de antes", bool(value("is_main_linebuf")))
check("y deja de pedir foco y pegado", not value("focus_tracking_enabled") and not value("in_bracketed_paste_mode"))

try:
    os.waitpid(pid, 0)
except OSError:
    pass
if failed:
    print("\npantalla al terminar:\n" + text())
    sys.exit(1)
