# mando en Windows

Windows es nuevo en mando. Esta página dice, sin adornos, qué está
comprobado, qué cambia respecto de Linux y qué no funciona.

## Qué está comprobado

- **Las piezas, con pruebas automáticas** que no dependen del sistema donde
  corren: dónde van la configuración y los datos, cómo se arma el comando para
  PowerShell y para `cmd`, cómo se reconoce a un agente entre los procesos
  (`claude.exe`, `node …\node_modules\@google\gemini-cli\…`), los
  guardianes hablando por un puerto local en vez de un socket de archivo, la
  lectura de procesos y memoria con una biblioteca portable, lo que
  `mando setup` anota para arrancar con la sesión, y el pegado que llega tecla
  por tecla.
- **Que compila y que esas pruebas pasan en Windows**: lo dice la insignia de
  CI del README, que corre en `windows-latest` con cada cambio. Si está en
  rojo, esta página va por delante de la realidad.
- **Por una persona, en una máquina con Windows y agentes de verdad: todavía
  nada.** Quien escribió el port no tenía Windows a mano. Los formatos en
  disco de cada agente se leen igual que en Linux, pero nadie ha confirmado
  que en Windows estén en el mismo sitio y con la misma forma.

Si lo pruebas, cuenta qué pasó en un
[issue](https://github.com/Allrivenjs/mando/issues), con la salida de
`mando doctor`: es lo que más ayuda ahora.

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
- **Las pruebas de punta a punta de la ventana** (`crates/mando/tests/ventana.rs`
  y `term.rs`) usan guiones de `sh` y por ahora solo corren en Unix.
