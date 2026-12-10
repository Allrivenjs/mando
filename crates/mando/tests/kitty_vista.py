"""Dibuja en una imagen cómo queda la ventana de mando, sin abrirla: corre
`mando ventana` contra el motor de kitty (como `kitty_engine.py`), en carpetas
aparte y con un agente de mentira, y pinta la rejilla que kitty tendría en
pantalla con una fuente y una paleta dadas.

    kitty +runpy "import runpy, sys; sys.argv = ['vista', MANDO, CARPETA_DE_SALIDA, FUENTE_TTF]; \
                  runpy.run_path('kitty_vista.py', run_name='__main__')"

La paleta es la de Catppuccin Mocha; un `kitty` de mentira se la contesta a
mando, que así se pinta con los colores que tendría dentro de un kitty real.
"""
import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata

import kitty.fast_data_types as f
from kitty.options.types import defaults
from PIL import Image, ImageDraw, ImageFont

f.set_options(defaults)
ROWS, COLS = 34, 132
mando, out_dir, font_file = sys.argv[1], sys.argv[2], sys.argv[3]
FG, BG = "#CDD6F4", "#1E1E2E"
BASE = ["#43465A", "#F38BA8", "#A6E3A1", "#F9E2AF", "#87B0F9", "#F5C2E7", "#94E2D5", "#CDD6F4",
        "#43465A", "#F38BA8", "#A6E3A1", "#F9E2AF", "#87B0F9", "#F5C2E7", "#94E2D5", "#A1A8C9"]

world = tempfile.mkdtemp(prefix="mando-vista-")
for name in ("bin", "home", "data", "config", "home/proyectos/tienda", "home/proyectos/api"):
    os.makedirs(os.path.join(world, name))
AGENT = r'''#!/bin/sh
id="00000000-0000-4000-8000-$(printf %012d $$)"
project="$HOME/.claude/projects/$(pwd | sed 's/[^A-Za-z0-9]/-/g')"
mkdir -p "$HOME/.claude/sessions" "$project"
printf '{"type":"user","timestamp":"2026-12-10T08:00:00.000Z","cwd":"%s","message":{"role":"user","content":"%s"}}\n' "$PWD" "${TAREA:-ordenar las pruebas}" > "$project/$id.jsonl"
printf '{"pid":%d,"sessionId":"%s","cwd":"%s","kind":"interactive","status":"idle"}\n' $$ "$id" "$PWD" > "$HOME/.claude/sessions/$$.json"
printf '\033[1m● Agente de prueba\033[0m  \033[2m(no es Claude Code)\033[0m\n\n'
printf '  \033[32m✓\033[0m leí \033[36msrc/lib.rs\033[0m\n  \033[33m…\033[0m corriendo \033[1mcargo test\033[0m\n\n> '
while read line; do printf '  \033[2meco:\033[0m %s\n\n> ' "$line"; done
'''
KITTY = '''#!/bin/sh
case "$*" in
  *get-colors*) printf 'foreground %s\\nbackground %s\\n' ;;
  *" ls"*) echo '[]' ;;
esac
''' % (FG, BG)
for name, script in (("claude", AGENT), ("kitty", KITTY)):
    path = os.path.join(world, "bin", name)
    with open(path, "w") as fh:
        fh.write(script)
    os.chmod(path, 0o755)
with open(os.path.join(world, "config", "config.toml"), "w") as fh:
    fh.write('roots = ["%s/home/proyectos"]\nignore = []\n' % world)


class Kitty:
    master = -1

    def write(self, data):
        os.write(self.master, bytes(data))

    def on_da1(self):
        os.write(self.master, b"\x1b[?62;c")

    def __getattr__(self, name):
        return lambda *args, **kwargs: None


app = Kitty()
screen = f.Screen(app, ROWS, COLS, 200, 10, 20, 0, app)
alive = True


def feed(data):
    data = memoryview(data)
    while data:
        dest = screen.test_create_write_buffer()
        taken = screen.test_commit_write_buffer(data, dest)
        data = data[taken:]
        screen.test_parse_written_data()


def text():
    return "\n".join(str(screen.line(y)) for y in range(ROWS))


def pump(until, wait=10.0):
    global alive
    end = time.monotonic() + wait
    while time.monotonic() < end and alive:
        if until():
            return True
        ready, _, _ = select.select([app.master], [], [], 0.05)
        if not ready:
            continue
        try:
            data = os.read(app.master, 65536)
        except OSError:
            data = b""
        if not data:
            alive = False
            break
        feed(data)
    return until()


def shows(needle):
    return pump(lambda: needle in text())


def settle(seconds=0.6):
    pump(lambda: False, seconds)


def press(key, mods=0, text=""):
    flags = screen.current_key_encoding_flags()
    os.write(app.master, f.encode_key_for_tty(key=key, mods=mods, text=text, key_encoding_flags=flags).encode())


def write(line):
    for char in line:
        press(ord(char), text=char)


def color(spec, default):
    """El color de un atributo `38:5:n`, `38:2:r:g:b` o de la paleta."""
    parts = spec.split(":")
    if len(parts) >= 5 and parts[1] == "2":
        return "#%02x%02x%02x" % tuple(int(p or 0) for p in parts[-3:])
    if len(parts) == 3 and parts[1] == "5":
        n = int(parts[2])
        if n < 16:
            return BASE[n]
        if n >= 232:
            v = 8 + 10 * (n - 232)
            return "#%02x%02x%02x" % (v, v, v)
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return "#%02x%02x%02x" % (steps[n // 36], steps[n // 6 % 6], steps[n % 6])
    return default


def cells_of(ansi):
    """Las celdas de un renglón: (texto, color, fondo, negrita, subrayado)."""
    out, pen = [], dict(fg=None, bg=None, bold=False, dim=False, rev=False, under=False)
    i = 0
    while i < len(ansi):
        if ansi[i] == "\x1b" and ansi[i + 1 : i + 2] == "[":
            end = ansi.index("m", i)
            for code in ansi[i + 2 : end].split(";"):
                head = code.split(":")[0]
                n = int(head) if head.isdigit() else 0
                if n == 0:
                    pen = dict(fg=None, bg=None, bold=False, dim=False, rev=False, under=False)
                elif n == 1:
                    pen["bold"] = True
                elif n == 2:
                    pen["dim"] = True
                elif n == 22:
                    pen["bold"] = pen["dim"] = False
                elif n == 4:
                    pen["under"] = code != "4:0"
                elif n == 24:
                    pen["under"] = False
                elif n == 7:
                    pen["rev"] = True
                elif n == 27:
                    pen["rev"] = False
                elif 30 <= n <= 37:
                    pen["fg"] = BASE[n - 30]
                elif 90 <= n <= 97:
                    pen["fg"] = BASE[n - 82]
                elif n == 38:
                    pen["fg"] = color(code, None)
                elif n == 39:
                    pen["fg"] = None
                elif 40 <= n <= 47:
                    pen["bg"] = BASE[n - 40]
                elif 100 <= n <= 107:
                    pen["bg"] = BASE[n - 92]
                elif n == 48:
                    pen["bg"] = color(code, None)
                elif n == 49:
                    pen["bg"] = None
            i = end + 1
            continue
        if ansi[i] == "\x1b":  # un enlace u otra secuencia: hasta su final
            end = ansi.find("\x1b\\", i)
            i = end + 2 if end >= 0 else len(ansi)
            continue
        fg, bg = pen["fg"] or FG, pen["bg"] or BG
        if pen["rev"]:
            fg, bg = bg, fg
        if pen["dim"]:
            a, b = Image.new("RGB", (1, 1), fg).getpixel((0, 0)), Image.new("RGB", (1, 1), bg).getpixel((0, 0))
            fg = "#%02x%02x%02x" % tuple((x * 6 + y * 4) // 10 for x, y in zip(a, b))
        wide = unicodedata.east_asian_width(ansi[i]) in ("W", "F")
        out.append((ansi[i], fg, bg, pen["bold"], pen["under"], 2 if wide else 1))
        i += 1
    return out


SIZE = 15
regular = ImageFont.truetype(font_file, SIZE)
bold_file = font_file.replace("-Regular", "-Bold")
bold = ImageFont.truetype(bold_file if os.path.exists(bold_file) else font_file, SIZE)
# Lo que la fuente no trae, kitty lo toma de otra: aquí, de la que diga fontconfig.
from fontTools.ttLib import TTFont

HAS = set(TTFont(font_file).getBestCmap())
spare = {}


def font_for(char, strong):
    if ord(char) in HAS:
        return bold if strong else regular
    if char not in spare:
        found = subprocess.run(["fc-match", "-f", "%{file}", ":charset=%x" % ord(char)], capture_output=True, text=True).stdout
        spare[char] = ImageFont.truetype(found, SIZE) if found else regular
    return spare[char]


CW = round(regular.getlength("M"))
ascent, descent = regular.getmetrics()
CH = ascent + descent + 2


def shot(name):
    settle()
    image = Image.new("RGB", (COLS * CW, ROWS * CH), BG)
    draw = ImageDraw.Draw(image)
    for y in range(ROWS):
        x = 0
        for char, fg, bg, strong, under, width in cells_of(screen.line(y).as_ansi()):
            box = (x * CW, y * CH, (x + width) * CW, (y + 1) * CH)
            if bg != BG:
                draw.rectangle(box, fill=bg)
            if char == "│":  # kitty dibuja él mismo las líneas de caja, de borde a borde
                draw.line((x * CW + CW // 2, y * CH, x * CW + CW // 2, (y + 1) * CH), fill=fg)
            elif char == "─":
                draw.line((x * CW, y * CH + CH // 2, (x + 1) * CW, y * CH + CH // 2), fill=fg)
            elif char not in (" ", "\x00"):
                draw.text((x * CW, y * CH + 1), char, font=font_for(char, strong), fill=fg)
            if under:
                draw.line((box[0], box[3] - 2, box[2], box[3] - 2), fill=fg)
            x += width
    if screen.cursor_visible:
        cx, cy = screen.cursor.x, screen.cursor.y
        draw.rectangle((cx * CW, cy * CH, cx * CW + 1, (cy + 1) * CH), fill="#F5E0DC")
    path = os.path.join(out_dir, name + ".png")
    image.save(path)
    print("imagen:", path)


pid, app.master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    env = {k: v for k, v in os.environ.items() if not k.startswith("KITTY_")}
    env.update(
        TERM="xterm-kitty", HOME=world + "/home", SHELL="/bin/sh",
        MANDO_DATA_DIR=world + "/data", MANDO_CONFIG_DIR=world + "/config",
        PATH=world + "/bin:" + env["PATH"],
        # Un «kitty» alcanzable que es el de mentira de arriba: solo sabe decir sus colores.
        KITTY_PID=str(os.getppid()), KITTY_LISTEN_ON="unix:" + world + "/no-hay", MANDO_KITTY_ONLY=str(os.getppid()),
        WAYLAND_DISPLAY="mando-vista-sin-pantalla", DISPLAY="",
    )
    os.chdir(world + "/home/proyectos/tienda")
    os.execve(mando, [mando, "ventana"], env)

F1, F2, ENTER = f.GLFW_FKEY_F1, f.GLFW_FKEY_F2, f.GLFW_FKEY_ENTER
print("ventana:", shows("Nada abierto en esta ventana"))
shot("ventana-1-vacia")
press(ord("n"), text="n")
print("sesión:", shows("Agente de prueba"))
write("sigue con las pruebas")
press(ENTER)
shows("eco:")
shot("ventana-2-sesion")
press(F1)
shows("Ir a la barra de sesiones")
shot("ventana-3-comandos")
write("terminal")
pump(lambda: "Ir a la barra de sesiones" not in text())
press(ENTER)
print("terminal:", shows("2/2"))
write("ls --color=always -la /usr/share | head -12")
press(ENTER)
settle(1.0)
press(F1)
shows("Ir a la barra de sesiones")
write("dos sesiones")
pump(lambda: "Ir a la barra de sesiones" not in text())
press(ENTER)
print("dos a la vez:", shows("pasar aquí"))
shot("ventana-4-dos-sesiones")
press(F2)
shows("teclado en la barra")
shot("ventana-5-barra")
press(ord(" "), mods=f.GLFW_MOD_CONTROL)
print("atajos:", shows("y después una tecla"))
shot("ventana-6-atajos")
press(f.GLFW_FKEY_ESCAPE)
pump(lambda: "atajos de mando" not in text())
press(ord("q"), text="q")
shows("¿salir de mando?")
press(ord("s"), text="s")
pump(lambda: False, 1.5)

import glob
import signal

for sock in glob.glob(world + "/data/run/*.sock"):
    holder = int(os.path.basename(sock).split(".")[0])
    try:
        with open(f"/proc/{holder}/cmdline", "rb") as fh:
            if b"hold" in fh.read():
                os.kill(holder, signal.SIGTERM)
    except OSError:
        pass
