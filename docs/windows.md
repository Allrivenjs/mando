# mando en Windows

Windows es nuevo en mando. Esta página dice, sin adornos, qué está
comprobado, qué cambia respecto de Linux y qué no funciona.

## Qué está comprobado

**En un Windows de verdad, con cada cambio.** GitHub compila mando en
`windows-latest` y corre ahí todas las pruebas (la insignia de CI del README
dice si pasan). Entre ellas, las que arrancan el programa entero dentro de
una consola como la de Windows Terminal (ConPTY):

- La línea de comandos: `mando ls`, `mando doctor` (encuentra al agente en
  `PATH`), `mando setup --dry-run`.
- Un programa embebido con `mando term`: se ve, recibe lo que se escribe y
  `F12` sale.
- La ventana única (`mando ventana`): abre, `mando new` desde otra consola
  mete una sesión dentro, lo que se teclea le llega, los atajos responden, y
  al cerrar la ventana la sesión **sigue viva** con todo lo que tenía. Con
  PowerShell y con `cmd` como shell.
- El guardián de cada sesión: escribirle y leerle desde otro proceso, verla
  desde dos ventanas, cambiarle el tamaño, soltarla y cerrarla.
- La instalación: `mando setup` anota el vigilante en el registro y lo lanza
  suelto, `mando doctor` lo ve corriendo, pedirlo otra vez no lanza un
  segundo, y `mando setup --remove` lo borra y lo termina.

Además, las piezas tienen pruebas que no dependen del sistema: dónde van la
configuración y los datos, cómo se arma el comando para cada shell, cómo se
reconoce a un agente entre los procesos (`claude.exe`,
`node …\node_modules\@google\gemini-cli\…`), la lectura de procesos y
memoria, y el pegado que llega tecla por tecla.

**Lo que eso no cubre:**

- **Agentes de verdad.** En esas pruebas el agente es un guion de mentira
  llamado `claude.cmd`. Los formatos en disco de cada agente se leen igual
  que en Linux, pero falta que alguien confirme que en Windows están en el
  mismo sitio y con la misma forma.
- **Una persona al teclado.** Las pruebas escriben por la pseudoconsola; el
  ratón, el portapapeles y cómo se ve en Windows Terminal o en la consola
  clásica solo los puede juzgar quien lo use.

Si lo pruebas, cuenta qué pasó en un
[issue](https://github.com/Allrivenjs/mando/issues), con la salida de
`mando doctor`: es lo que más ayuda ahora.

## Al descargar el binario

- **No hace falta instalar nada más.** `mando.exe` es un solo archivo para
  Windows 10 y 11 de 64 bits y no pide el «Visual C++ Redistributable» (el
  de la versión 0.1.0 sí lo pedía: si te dice que falta `VCRUNTIME140.dll`,
  baja una versión posterior).
- **No está firmado.** Windows puede avisar («Windows protegió su PC») la
  primera vez: *Más información* → *Ejecutar de todas formas*. Si prefieres
  no confiar en un binario ajeno, compílalo: `cargo install --git
  https://github.com/Allrivenjs/mando mando`. Cada versión trae un
  `SHA256SUMS` para comprobar lo descargado (`Get-FileHash`).
- **Al iniciar sesión** puede asomar una consola un instante: es el
  vigilante soltándose de ella.

## Qué cambia respecto de Linux

| | Linux | Windows |
| --- | --- | --- |
| Configuración | `~/.config/mando/config.toml` | `%APPDATA%\mando\config.toml` |
| Datos | `~/.local/share/mando` | `%LOCALAPPDATA%\mando` |
| Dónde se abren las sesiones | kitty o la ventana de mando | la ventana de mando |
| Shell que lanza al agente | `$SHELL` | PowerShell (`pwsh` si está; si no, `powershell`) |
| Vigilante | servicio de systemd | `mando watch --detach`, al iniciar la sesión |
| Guardián de cada sesión | socket de archivo | puerto de `127.0.0.1` con clave |
| Procesos y memoria | `/proc` (PSS) | lo que informa el sistema (memoria de trabajo) |

- **La terminal de cada sesión** es una pseudoconsola (ConPTY): hace falta
  Windows 10 1809 o posterior. Windows Terminal es donde mejor se ve.
- **La shell** se cambia con `shell = "cmd"` (o la ruta de otra) en
  `[terminal]`. Las variables `XDG_CONFIG_HOME` y `XDG_DATA_HOME`, si las
  tienes puestas, mandan también en Windows.
- **El vigilante** queda anotado en la clave `Run` de tu usuario
  (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, valor `mando`).
  No pide permisos de administrador. `mando setup --remove` borra el valor y
  termina el vigilante.
- **El guardián** de cada sesión escucha solo en `127.0.0.1`, en un puerto
  que elige el sistema, y pide una clave de 32 letras que deja en un archivo
  de `%LOCALAPPDATA%\mando\run`, dentro de tu perfil. Otro usuario de la
  misma máquina puede ver que el puerto existe, pero no la clave.

## Lo que no funciona o es distinto

- **kitty y Hyprland no existen en Windows**: `mando dock`, `mando undock`,
  la barra lateral en ventanas de kitty y `host = "kitty"` no aplican.
- **Una sesión abierta fuera de mando** (en otra pestaña de Windows Terminal,
  por ejemplo) se ve en la lista, pero mando no puede traerla al frente,
  leer su pantalla ni escribirle. Ábrela desde mando para tener todo eso.
- **Pegar varias líneas**: la consola de Windows entrega lo pegado tecla por
  tecla. mando lo vuelve a juntar cuando llega de golpe y trae saltos de
  línea, para que no se envíe a medias; un pegado enorme que la terminal
  entregue en trozos puede quedar partido.
- **La memoria** de cada sesión es la memoria de trabajo del proceso, que
  cuenta también lo compartido: suma algo más que en Linux.
- **No se sabe si un proceso tiene terminal**: un agente lanzado por otro
  programa, sin ventana, puede aparecer como una sesión abierta.
- **Actualizar**: Windows no deja reemplazar un programa que está corriendo,
  y tanto el vigilante como el guardián de cada sesión abierta son mando.
  Para instalar una versión nueva: cierra las sesiones, `mando setup
  --remove`, instala y `mando setup`. En Linux el vigilante pasa solo a la
  versión nueva; aquí no.
- **Las pruebas largas de la ventana** (`crates/mando/tests/ventana.rs`
  y `term.rs`) usan guiones de `sh` y solo corren en Unix. En Windows lo
  esencial lo cubre la prueba de humo (`crates/mando/tests/humo.rs`); dos
  sesiones a la vez, el ratón y el «continúa» programado no se prueban allí.
