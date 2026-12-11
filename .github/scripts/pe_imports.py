"""Dice qué bibliotecas importa un ejecutable de Windows y falla si alguna no
viene con el sistema.

Un Windows recién instalado no trae las bibliotecas de Visual Studio
(`VCRUNTIME140.dll` y compañía): las instala otro programa, o nadie. Un
`mando.exe` que las pida funciona en la máquina de quien lo compiló y se niega
a arrancar en la de quien lo descarga.

Uso: python pe_imports.py ruta/a/mando.exe
"""

import struct
import sys

# Con qué empiezan los nombres de lo que Windows no trae.
NOT_IN_WINDOWS = ("vcruntime", "msvcp", "msvcr", "vcomp", "concrt", "ucrtbased")


def imports(exe: bytes) -> list[str]:
    """Los nombres de la tabla de importación de un ejecutable PE."""
    pe = struct.unpack_from("<I", exe, 0x3C)[0]
    if exe[pe : pe + 4] != b"PE\0\0":
        raise ValueError("no es un ejecutable de Windows")
    sections = struct.unpack_from("<H", exe, pe + 6)[0]
    optional_size = struct.unpack_from("<H", exe, pe + 20)[0]
    optional = pe + 24
    # Las tablas empiezan más adelante en los ejecutables de 64 bits.
    wide = struct.unpack_from("<H", exe, optional)[0] == 0x20B
    table = struct.unpack_from("<I", exe, optional + (112 if wide else 96) + 8)[0]
    if table == 0:
        return []

    layout = []
    for index in range(sections):
        at = optional + optional_size + 40 * index
        size, address, raw_size, raw = struct.unpack_from("<IIII", exe, at + 8)
        layout.append((address, max(size, raw_size), raw))

    def offset(address: int) -> int:
        for start, size, raw in layout:
            if start <= address < start + size:
                return raw + address - start
        raise ValueError(f"dirección fuera del archivo: {address:#x}")

    names = []
    at = offset(table)
    while True:
        lookup, _, _, name, thunk = struct.unpack_from("<IIIII", exe, at)
        if not (lookup or name or thunk):
            return names
        start = offset(name)
        names.append(exe[start : exe.index(b"\0", start)].decode("ascii"))
        at += 20


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    with open(sys.argv[1], "rb") as file:
        names = sorted(set(imports(file.read())), key=str.lower)
    missing = [name for name in names if name.lower().startswith(NOT_IN_WINDOWS)]
    for name in names:
        print(("FALTA  " if name in missing else "ok     ") + name)
    if missing:
        print(f"{sys.argv[1]} pide bibliotecas que Windows no trae: {', '.join(missing)}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
