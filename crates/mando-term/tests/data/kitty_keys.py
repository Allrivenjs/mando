"""Genera `kitty_keys.tsv`: lo que kitty le manda a un programa por cada tecla,
según el teclado que el programa haya pedido. Sale del codificador del propio
kitty, sin abrir ninguna ventana:

    kitty +runpy "import runpy; runpy.run_path('kitty_keys.py', run_name='__main__')" > kitty_keys.tsv

Columnas: modos del teclado moderno, flechas en modo aplicación, tecla,
modificadores (s, c, a), tipo de pulsación y los bytes en hexadecimal.
"""
import kitty.fast_data_types as f

KEYS = {name: getattr(f, "GLFW_FKEY_" + name.upper()) for name in (
    "enter tab backspace escape up down left right home end page_up page_down insert delete "
    + " ".join("f%d" % n for n in range(1, 13))).split()}
MODS = {"s": f.GLFW_MOD_SHIFT, "c": f.GLFW_MOD_CONTROL, "a": f.GLFW_MOD_ALT}
ACTIONS = {"press": f.GLFW_PRESS, "repeat": f.GLFW_REPEAT, "release": f.GLFW_RELEASE}


def encode(flags, app_cursor, key, mods, action):
    bits = 0
    for letter in mods:
        bits |= MODS[letter]
    args = dict(mods=bits, action=ACTIONS[action], key_encoding_flags=flags, cursor_key_mode=app_cursor)
    if key in KEYS:
        return f.encode_key_for_tty(key=KEYS[key], **args)
    char = " " if key == "space" else key
    shifted = ord(char.upper()) if "s" in mods and char != " " else 0
    # Solo o con mayúsculas escribe; con ctrl o alt, no.
    text = "" if set(mods) - {"s"} or action == "release" else (chr(shifted) if shifted else char)
    return f.encode_key_for_tty(key=ord(char), shifted_key=shifted, text=text, **args)


from kitty.constants import str_version

print("# Generado con kitty_keys.py y kitty %s. No editar a mano." % str_version)
# 5 es lo que pide Claude Code y 7 lo que pide Codex (visto con los de verdad).
for flags in (0, 1, 3, 5, 7, 9, 15):
    for app_cursor in ((False, True) if flags == 0 else (False,)):
        for key in ["a", "space"] + list(KEYS):
            for mods in ("", "s", "c", "a", "cs", "ca", "sa"):
                for action in (("press", "repeat", "release") if flags & 2 else ("press",)):
                    data = encode(flags, app_cursor, key, mods, action)
                    print("\t".join([str(flags), str(int(app_cursor)), key, mods, action, data.encode().hex()]))
