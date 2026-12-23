# mando — tablero y gestor de sesiones para agentes de IA en la terminal

[![CI](https://github.com/Allrivenjs/mando/actions/workflows/ci.yml/badge.svg)](https://github.com/Allrivenjs/mando/actions/workflows/ci.yml)
[![Última versión](https://img.shields.io/github/v/release/Allrivenjs/mando?label=versi%C3%B3n)](https://github.com/Allrivenjs/mando/releases/latest)
[![Licencia MIT](https://img.shields.io/badge/licencia-MIT-blue.svg)](LICENSE)

**Español** · [English](README.en.md)

> **mando** is a terminal dashboard (TUI) and session manager for AI coding
> agents: Claude Code, Codex CLI, opencode, Gemini CLI, Antigravity CLI and
> Cursor Agent. List,
> search and resume every session, restore what was open before a reboot, run
> several agents side by side in one window, and track token usage, cost and
> rate limits. Linux and Windows, written in Rust.
> **[Read this in English →](README.en.md)**

Un tablero para tus terminales con agentes de IA (Claude Code, Codex,
opencode, Gemini CLI, Antigravity CLI y Cursor): qué sesiones tienes, en qué proyecto y grupo
de trabajo, cuáles están abiertas, cuánto han gastado, y un comando para
reabrir lo que tenías abierto antes de apagar. Es un gestor de sesiones hecho
para agentes: una interfaz de terminal (TUI) y una línea de comandos, en Rust,
para Linux y Windows.

![La ventana de mando: la lista de sesiones y dos de ellas a la vista](docs/vista/ventana-4-dos-sesiones.png)

mando lee lo que cada agente ya guarda en disco: no lo ejecuta para
consultarlo y no toca credenciales. La red la usa solo para saber si hay una
versión nueva de mando ([se puede apagar](#actualizar)). Las sesiones se abren de
dos maneras:

- **En la ventana de mando** (`mando ventana`): todas en una sola pantalla,
  con la lista al lado. Corre en cualquier terminal y es la manera de usarlo
  en Windows. Ver [La ventana única](#la-ventana-única).
- **En kitty** (Linux): cada sesión en su ventana o pestaña de kitty, que
  mando abre, enfoca y lee por control remoto.

Lo que hace:

- **Todas tus sesiones en una lista**, de todos los agentes, por proyecto y
  por grupo de trabajo, con búsqueda. Las abiertas, las que te esperan y las
  que se pueden reanudar.
- **Reabrir lo de ayer**: `mando restore` vuelve a abrir lo que estaba abierto
  antes de apagar, cada sesión en su carpeta y con su conversación.
- **Una sola ventana** con la lista a la izquierda y los agentes dentro, que
  se maneja entera con el teclado. Cerrarla no cierra nada: cada sesión
  sigue corriendo y vuelve a aparecer al abrirla.
- **Cuánto gastas**: tokens y costo por sesión, proyecto, grupo y día, la
  memoria que ocupa cada agente y lo que te queda de los cupos de 5 horas y
  semanal.
- **«Continúa» programado**: que mando escriba «continua» en una sesión a una
  hora, o cuando el cupo vuelva a estar disponible.
- **Limpiar lo viejo**: `mando clean` dice cuánto disco ocupan las sesiones
  guardadas y borra las que llevan meses sin usarse, mostrando antes qué se
  iría.
- **Extensible**: complementos (`mando-<nombre>` en `PATH`), atajos propios y
  salidas en JSON para tus guiones.

## Qué funciona en cada sistema

| | Linux | Windows |
| --- | --- | --- |
| Listar, buscar y agrupar sesiones; uso y costo | sí | experimental |
| La ventana de mando, con las sesiones dentro | sí | experimental |
| Sesiones en ventanas de kitty, barra lateral en kitty | sí | no: kitty no existe allí |
| El vigilante que anota qué está abierto | servicio de systemd | arranca con tu sesión |
| Memoria de cada sesión | exacta (PSS) | aproximada |

Linux es donde mando se usa a diario. **Windows es nuevo**: qué está
comprobado y qué no, cómo funciona allí y sus límites están en
[docs/windows.md](docs/windows.md). En macOS debería compilar, pero nadie lo
ha probado y el vigilante habría que lanzarlo a mano (`mando watch`).

## Instalar

Hay binarios ya compilados en cada
[versión](https://github.com/Allrivenjs/mando/releases/latest) (Linux y
Windows, x86_64). Para compilarlo hace falta [Rust](https://rustup.rs) estable
y reciente (se desarrolla con 1.100).

### Linux

```sh
# el binario de la última versión, en ~/.local/bin
mkdir -p ~/.local/bin
curl -L https://github.com/Allrivenjs/mando/releases/latest/download/mando-linux-x86_64.tar.gz \
  | tar xz -C ~/.local/bin mando

mando setup --dry-run   # muestra qué cambiaría
mando setup             # lo aplica
mando doctor            # revisa que todo quedó bien
```

El binario pide glibc 2.34 o posterior (Ubuntu 22.04, Debian 12, Fedora 35 y
los que vinieron después). En un sistema más viejo, o en otra arquitectura,
compílalo: `cargo install --git https://github.com/Allrivenjs/mando mando`
(desde una copia del repositorio, `cargo install --path crates/mando`).

`mando setup` hace tres cosas fuera del proyecto, y `mando setup --remove` las
deshace:

1. Crea `~/.config/mando/config.toml` si no existe.
2. Escribe `~/.config/kitty/mando.conf` (socket de control remoto y la tecla
   `ctrl+shift+f9`) y agrega `include mando.conf` al final de `kitty.conf`.
   Antes guarda una copia en `kitty.conf.antes-de-mando`. El socket solo lo
   crean los kitty que abras después; para los ya abiertos, ver abajo.
3. Instala y arranca `mando.service` (systemd de usuario), que corre
   `mando watch`: cada 20 s anota qué sesiones están abiertas. Sin él, mando
   solo sabe qué había abierto la última vez que lo usaste.

Sin kitty, pon `host = "mando"` en `[terminal]` de la configuración y usa
`mando ventana`.

### Los kitty que ya tenías abiertos

No hace falta cerrarlos. Sus sesiones ya aparecen en mando (se leen del
agente, no de kitty) y se restauran igual. Lo que les falta es el socket:
kitty solo lo crea al arrancar, así que mando no puede leer su pantalla,
escribirles ni saltar a la pestaña exacta. Para dárselo sin cerrarlos, después
de `mando setup`, en una ventana de cada kitty:

1. `ctrl+shift+f5` recarga la configuración;
2. `ctrl+shift+f9` lanza `mando kitty-bridge`, un proceso pequeño que ofrece
   ese socket hasta que el kitty se cierra.

Pulsa la primera antes que la segunda: sin recargar, `ctrl+shift+f9` le llega
al programa de esa ventana. `mando doctor` dice qué kitty siguen sin control.
Si tu escritorio deja libre `ctrl+shift+esc`, también sirve abrir con esa
tecla la consola de kitty y pegar la línea `launch …` de `mando.conf`.

### Windows

En PowerShell (mejor dentro de Windows Terminal):

```powershell
# el binario de la última versión, en %LOCALAPPDATA%\Programs\mando
$dest = "$env:LOCALAPPDATA\Programs\mando"
New-Item -ItemType Directory -Force $dest | Out-Null
Invoke-WebRequest https://github.com/Allrivenjs/mando/releases/latest/download/mando-windows-x86_64.zip -OutFile "$env:TEMP\mando.zip"
Expand-Archive -Force "$env:TEMP\mando.zip" $dest

& "$dest\mando.exe" setup --dry-run   # muestra qué cambiaría
& "$dest\mando.exe" setup             # lo aplica
& "$dest\mando.exe" ventana           # la lista de sesiones y los agentes, en una ventana
```

Agrega esa carpeta a tu `PATH` para escribir solo `mando`. O compilado en tu
máquina, con Rust para MSVC: `cargo install --git https://github.com/Allrivenjs/mando mando`.

Allí `mando setup` crea `%APPDATA%\mando\config.toml` y deja anotado el
vigilante para que arranque al iniciar tu sesión (y lo lanza en el momento,
sin ventana). `mando setup --remove` lo quita. Antes de usarlo, lee
[docs/windows.md](docs/windows.md): dice qué está comprobado y qué no.

## Actualizar

mando avisa cuando hay una versión nueva: el vigilante lo pregunta una vez al
día, y el aviso sale en la barra de sesiones (`↑ mando 0.1.3: mando update`)
y en `mando doctor`.

```sh
mando update           # baja la última versión y la pone en lugar de la instalada
mando update --check   # solo dice si hay una nueva
```

Lo que ya está abierto sigue con la versión anterior hasta que lo reabras; en
Linux el vigilante pasa solo a la nueva. En `config.toml`:

```toml
[update]
check = true    # false: no pregunta nunca (mando deja de usar la red)
auto = false    # true: además de avisar, el vigilante la instala (en Windows solo avisa)
```

La consulta pide la página de la última versión publicada en GitHub y lee su
número: no manda nada tuyo. Hace falta `curl`, que viene con Linux y con
Windows 10 en adelante. Sin el vigilante corriendo (`mando setup` lo deja
instalado) nadie pregunta: ahí queda `mando update --check`. Un mando
compilado desde el código (en `target/…` o instalado con `cargo install`) no
se reemplaza: ese se actualiza con cargo.

## Uso

`mando` sin argumentos abre la interfaz.

| Tecla | Acción |
| --- | --- |
| `↑ ↓` `j k` | moverse por las sesiones |
| `← →` `h l` `tab` | cambiar de grupo |
| `enter` | enfocar la sesión si está abierta; si no, reanudarla |
| `n` | sesión nueva en el proyecto seleccionado |
| `r` | restaurar lo que estaba abierto en el último apagado |
| `c` · `C` | programar que se escriba «continua» en la sesión · quitarlo; ver [Continúa](#continúa) |
| `/` | buscar |
| `a` | filtrar por agente |
| `m` | mover el proyecto a otro grupo |
| `p` · `x` · `H` | fijar arriba · ocultar · ver las ocultas |
| `u` | uso de tokens (`b` cambia el desglose, `t` el período) |
| `d` | tablero de consumo, con gráficas (`t` día, semana o mes; `m` qué se mide) |
| `R` | releer las sesiones del disco |
| `?` · `q` | ayuda · salir |

`●` abierta (verde te espera, amarillo trabaja, rojo pide respuesta) · `◐` por
restaurar · `★` fijada. El color nunca va solo: al lado está la palabra.

Los colores son los de tu terminal: mando usa los 16 colores del tema y, con
kitty, calcula a partir del fondo y del texto los tonos que el tema no trae
(texto secundario, fila elegida, bordes), de modo que el texto secundario
llegue a un contraste de 4,5 a 1 también sobre la fila elegida. Si cambias de
tema, la interfaz cambia con él. Con una terminal angosta se van primero las
columnas de tokens y costo, después grupo, agente y proyecto.

La columna `mem` y la franja de abajo dicen cuánta memoria ocupa cada agente y
cuánto le queda de sus cupos; ver [Memoria y cupos](#memoria-y-cupos).

A la derecha del título de cada sesión abierta va lo que el agente está
usando en ese momento (`▸ vercel deploy 3m`), y debajo, con `↳`, los
subagentes que lanzó; ver [Qué está usando cada agente](#qué-está-usando-cada-agente).

Lo mismo desde la línea de comandos:

```sh
mando ls                      # sesiones recientes
mando ls --live               # las abiertas ahora
mando ls -g andes migración   # busca dentro de un grupo
mando open bec8a5ea           # enfoca o reanuda (basta un prefijo del id)
mando new ~/projects/x -a codex
mando restore                 # reabre lo que estaba abierto al apagar
mando restore giunti --dry-run
mando app                     # la ventana de mando, con todo dentro
mando usage --by model --since 30d
mando clean                   # cuánto disco ocupan las sesiones guardadas
mando clean --older-than 90d  # borra las de más de 90 días (muestra y pregunta antes)
mando mem                     # memoria de cada agente abierto
mando limits                  # cuánto queda de los cupos de 5 horas y semanal
mando peek bec8a5ea           # pantalla de una sesión abierta
mando send bec8a5ea "continúa" --enter
mando close bec8a5ea          # cierra la sesión y su terminal; se puede reanudar
mando continua bec8a5ea 03:30 # escribe «continua» a esa hora (o +2h, o cuando vuelva el cupo)
mando group /ruta/al/proyecto andes
mando agent                   # con qué agente se abre lo nuevo: el de siempre y el de cada carpeta
mando agent codex             # cambia el de siempre
mando agent agy --dir ~/projects/andes   # esa carpeta y lo de dentro abren con otro
mando agent --unset --dir ~/projects/andes
```

**Agente por defecto.** Lo nuevo se abre con el agente de la carpeta, si
tiene uno asignado con `mando agent <agente> --dir <carpeta>` (vale también
para lo que tiene dentro; gana la carpeta más cercana). Si no, con el de
siempre: el elegido con `mando agent <agente>` o, si no se eligió ninguno,
`default_agent` de la configuración. `--unset` quita cualquiera de los dos.
`mando new -a <agente>` y `ctrl+a` en el cuadro de sesión nueva mandan sobre
todo eso para esa vez. El de siempre lo toman las ventanas al abrirse; el de
una carpeta vale al instante.

`ls`, `usage`, `mem`, `limits` y `continua` aceptan `--json`.

### Todo en una ventana

(Esto es con pestañas de kitty. Para tener la barra y el chat en la misma
pantalla, dibujados por mando, ver [La ventana única](#la-ventana-única).)

Para que mando no solo te mande a las consolas sino que las tenga dentro:

```toml
[terminal]
placement = "app"
sidebar = true     # la lista de sesiones al lado de cada consola
```

```sh
mando app    # abre la ventana de mando, o la trae al frente si ya existe
```

La ventana de mando es una ventana de kitty con el panel en una pestaña y cada
sesión en la suya. Las consolas son terminales de kitty de verdad, así que los
agentes se ven y responden igual que siempre. Lo que abras, reanudes o
restaures queda ahí, y `enter` en el panel cambia de pestaña en vez de saltar a
otra ventana. Hay un solo panel: abrir `mando` otra vez te lleva al que ya
existe.

Una sesión que ya estaba abierta en otro lado:

- **en otra ventana del mismo kitty**: `enter` mueve su pestaña a la ventana
  de mando, sin cerrar nada ni interrumpir al agente;
- **en otro kitty, o en otra terminal**: una ventana no puede pasar de un
  proceso de terminal a otro, así que el panel pregunta: `enter` te lleva a
  donde está, `t` la trae: la cierra allá y la reanuda aquí. Si el agente
  estaba en medio de algo, eso se corta; el panel lo avisa antes. En una
  ventana que abriste a mano solo se termina el agente y queda tu shell.

Conviene que el atajo de tu escritorio llame a `mando app`: crea la ventana
dentro del kitty que estés usando, y entonces las sesiones de ese kitty se
pueden traer sin reiniciarlas. Al restaurar varias sesiones, el foco se queda
en el panel.

### La barra lateral

Para tener la lista de sesiones al lado del chat, sin ir y volver del panel:

```toml
[terminal]
sidebar = true
# sidebar_width = 30
```

Con eso, cada sesión que mando abre o enfoca lleva a su izquierda, en la misma
pestaña, una barra angosta con lo que está en uso: abiertas, por restaurar y
fijadas, por grupo. Hay una barra por pestaña y todas muestran la misma lista,
así que al saltar de sesión solo se mueve la marca `▌` de la actual. El foco
queda siempre en el chat.

```sh
mando dock      # la pone en las sesiones que ya están abiertas
mando undock    # las quita todas
```

Se entra a la barra con un clic o con las teclas de kitty para cambiar de
panel (`ctrl+shift+[` y `ctrl+shift+]`).

| Tecla | Acción |
| --- | --- |
| `↑ ↓` `j k` | moverse |
| `enter` o clic | ir a esa sesión; si no está abierta, reanudarla |
| `esc` | volver al chat |
| `n` | sesión nueva en el proyecto y con el agente de la sesión bajo el cursor (en la ventana única pregunta en qué carpeta) |
| `r` | restaurar lo que estaba abierto en el último apagado |
| `c` · `C` | programar «continua» en la sesión elegida · quitarlo |
| `x` | en la ventana única, cerrar la sesión elegida (se puede reanudar) |
| `/` | buscar entre todas las sesiones |
| `t` | alternar entre "en uso" y "recientes" (última semana) |
| `f` | abrir el panel completo en otra pestaña |
| `?` · `q` | ayuda · cerrar la barra |

Cada sesión abierta lleva a la derecha la memoria que ocupa, y abajo de la
barra va, por agente, su memoria total y lo que le queda de los cupos de 5
horas y semanal (ver [Memoria y cupos](#memoria-y-cupos)). Si la barra es muy
baja, ese bloque se oculta para no comerse la lista.

Si arrastras el borde de una barra para cambiarle el ancho, las demás toman
ese ancho en un par de segundos y las que se abran después nacen con él; se
recuerda entre sesiones. Cambiar el tamaño de la ventana entera no cuenta
como elegir un ancho. `sidebar_width` es el ancho mientras no hayas elegido
otro.

La barra se cierra sola cuando se cierra su chat. Necesita un kitty con
control remoto (ver arriba) y pasa esa pestaña al layout `splits` de kitty,
el único que deja elegir el lado; en una pestaña que ya tenías partida en
varios paneles eso los reacomoda.

## Grupos

Cada sesión pertenece al grupo de su carpeta. Se decide en este orden:

1. carpetas de `ignore`: no se muestran;
2. asignación manual (`m` en la interfaz o `mando group`), la más cercana;
3. reglas `[[group]]` del archivo de configuración, la primera que coincide;
4. la primera carpeta bajo una de las `roots`;
5. `otros`.

## Cómo sabe qué restaurar

No depende de un aviso de apagado. `mando watch` anota cada 20 s las sesiones
vivas. Cuando en una lectura ya no queda ninguna, o cambió el arranque del
sistema, las que estaban vivas hasta dos minutos antes pasan a "por
restaurar". Cerrar una sola sesión a mano no la marca.

## Uso y costo

Los tokens salen de las transcripciones de cada agente. El costo es el que el
propio agente anota, sin estimaciones:

- `$12.30` costo completo;
- `$12.30+` falta una parte (el agente lo anotó antes de la última actividad,
  o la suma incluye sesiones sin costo);
- `—` el agente no lo reporta (Codex, Antigravity, Cursor).

### El tablero

Con `d` el panel muestra el consumo en gráficas:

- arriba, las cifras del rango: tokens, costo, sesiones, lo de hoy, el
  promedio por día, el tramo de más consumo y cuánto cambió frente al rango
  anterior de igual largo, y cómo se reparten los tokens por tipo;
- en medio, una columna por día (30), semana (12) o mes (12), apilada por
  agente; `t` cambia la escala;
- abajo, el reparto por agente, por grupo (por proyecto si estás filtrando
  un grupo) y por modelo.

`m` cambia qué se mide: todos los tokens, los tokens sin la lectura de caché
(que es casi todo el volumen y casi nada del trabajo) o el costo. El costo
es solo el que cada agente reporta: uno que no lo dice aparece como "no lo
reporta", no como cero. `a` y `← →` limitan el tablero a un agente o a un
grupo, igual que en la tabla de uso.

Cada agente tiene siempre el mismo color, que no depende de quién gaste más
ni del filtro. Son tonos fijos, medidos para distinguirse entre vecinos
también con daltonismo, y nunca van solos: cada serie lleva su nombre y su
valor.

## Qué está usando cada agente

Para cada sesión abierta mando lee el final de la transcripción del agente y
muestra la llamada que todavía no tiene respuesta: el comando de terminal
(`gcloud run deploy`, `vercel logs`, `gh pr list`), el archivo que lee o
edita, la búsqueda, el servidor MCP o el subagente.

- De un comando queda el programa y hasta dos palabras de subcomando. Las
  opciones y sus valores no se muestran: pueden traer secretos.
- `npx vercel@latest deploy` es `vercel deploy`; `sudo`, `timeout` y
  similares se saltan; una función definida en el mismo comando cuenta como
  lo que envuelve.
- Si la sesión te está esperando, lo que quedó sin respuesta no se muestra
  como en marcha.
- El detalle de la sesión agrega lo que usó antes en ese tramo
  (`vercel · gcloud · gh`).

**Subagentes.** Los que lanza una sesión salen debajo de ella mientras
trabajan, con su tipo, su encargo y lo que usan. En Claude Code se leen de
la carpeta `subagents` de la sesión; en Codex, de los hilos hijos que anota
en su base de estado. Dejan de mostrarse cuando terminan o tras 30 minutos
sin actividad.

`mando ls` agrega una columna `usando` cuando alguna sesión tiene algo en
marcha, y `mando ls --json` trae `activity` con las llamadas y los
subagentes.

Lo saben decir Claude Code y Codex. Gemini, opencode, Antigravity y Cursor no dejan en
disco qué están usando, y sus sesiones salen sin ese dato. Un comando que el
agente dejó corriendo de fondo ya tiene respuesta en la transcripción, así
que no aparece.

## Memoria y cupos

**Memoria.** Para cada sesión abierta se suma el proceso del agente y todo lo
que lanzó (servidores MCP, comandos, subprocesos). Se usa la memoria
proporcional (`Pss` de `/proc/<pid>/smaps_rollup`), que reparte lo compartido
entre quienes lo comparten, así que los totales se pueden sumar sin contar dos
veces. Lo que es del agente pero no cuelga de ninguna sesión va aparte como
"de fondo": en Codex es el `app-server` que comparten todas sus sesiones, y
suele ocupar más que las sesiones mismas.

```
$ mando mem
Memoria de los agentes: 1.2G · 3.9% de 30.6G · libres 20.0G

agente  sesiones  procesos  en sesiones  de fondo  total
claude         3        15         759M       12M   771M
codex          1         6          69M      392M   461M
```

No se cuenta lo que un agente dejó corriendo desligado de él (un servidor que
lanzó en segundo plano y quedó huérfano), ni la memoria de la GPU.

**Cupos.** mando no consulta a ningún servicio ni lee credenciales: muestra la
última lectura que cada agente dejó en disco.

| Agente | De dónde | Se actualiza |
| --- | --- | --- |
| Claude Code | lo que anotan los plugins Sub Meter y `limits-keeper` (`~/.claude/plugins/store/sub-meter_*.json`, `limits-keeper_*.json`) | con cada respuesta de Claude Code |
| Codex | los `rate_limits` de sus sesiones (`~/.codex/sessions`) | con cada respuesta de Codex |

Por eso el número es de la última respuesta del agente en este equipo: lo
gastado después, o desde otra máquina, aparece con la siguiente. Pasados diez
minutos la lectura lleva su edad al lado ("leído hace 25m"), y cuando llega la
hora de renovación la ventana vuelve a 100% sola. Sin ninguno de esos dos
plugins, Claude Code no deja sus cupos en disco y mando no los muestra. La
barra muestra lo que queda: verde, amarillo por debajo de 40% y rojo por
debajo de 15%.

Sub Meter (`/plugin install sub-meter@better-claude` dentro de Claude Code)
guarda dos ventanas, la de 5 horas y la semanal. `limits-keeper`, que viene
con este proyecto en `claude/limits-keeper`, guarda todas las que Claude Code
le entrega a un plugin. Hoy son esas mismas dos: comprobado con una sesión
que usaba Fable (Claude Code 2.1.341), la ventana semanal por modelo no
llega, así que **mando no muestra una barra de Fable**. Si una versión
posterior la entrega (`seven_day_<modelo>`), mando la dibuja como una barra
más, con ese nombre, sin cambiar nada. Mientras tanto `limits-keeper` no
agrega nada a lo que ya da Sub Meter; sirve si no quieres tener Sub Meter.
Se instala desde la carpeta del proyecto:

```sh
claude plugin marketplace add ./claude
claude plugin install limits-keeper@mando
```

Las sesiones de Claude Code ya abiertas lo toman con `/reload-plugins`. Con
los dos plugins puestos, de cada ventana vale la que se renueva más tarde y,
si es la misma ventana, la cifra más alta: lo gastado solo crece, así que una
cifra menor es una lectura vieja, aunque se haya guardado después.
`limits-keeper` no usa la red ni lee credenciales: lo que Claude Code no le
entrega, no hay de dónde sacarlo.

## Limpiar sesiones viejas

Los agentes guardan cada conversación en disco y casi nunca borran nada: con
los meses son gigas. `mando clean` las saca de ahí.

```sh
mando clean                                # cuánto hay guardado y cuánto es viejo; no borra
mando clean --older-than 90d               # las que llevan más de 90 días sin actividad
mando clean --older-than 6m --agent codex  # solo las de un agente
mando clean --dir ~/projects/andes         # las de un proyecto, de cualquier edad
mando clean bec8a5ea                       # una sola, por su id
mando clean --older-than 90d --unlisted    # también lo que mando no lista
mando clean --older-than 90d --dry-run     # solo mostrar qué se iría
```

Antes de borrar muestra qué se iría, por carpeta y con lo que ocupa, y pide
escribir `borrar`. Con `--yes` no pregunta (para guiones); sin `--yes` y sin
nadie delante, no borra. El tiempo va en días (`30d`), semanas (`8w`), meses
(`6m`) o años (`1y`). También se llama `mando limpiar`.

Nunca toca una sesión abierta, pendiente de restaurar, fijada, con un
«continúa» programado o usada en los últimos 15 minutos.

Qué se lleva de cada sesión:

| Agente | Qué borra |
|---|---|
| Claude Code | la conversación, sus subagentes y salidas de herramientas, y lo que guarda aparte bajo su id (copias de los archivos que editó, entorno, tareas) |
| Codex | el archivo de la conversación. Su índice interno no se toca: al listar, Codex pasa por alto las que ya no tienen archivo |
| Gemini CLI | los archivos de la conversación y de sus subagentes |
| opencode, Antigravity, Cursor | nada: mando no borra ahí, se limpian desde el propio agente |

`--unlisted` agrega lo que los agentes guardan y mando no muestra como
sesión: corridas automáticas (`codex exec`), subagentes sueltos, archivos sin
conversación y lo de carpetas que la configuración ignora. Solo entra por
antigüedad.

Borrar no se puede deshacer, pero el consumo no se pierde: lo que gastó una
sesión borrada sigue contando en `mando usage` y en el tablero. Vale igual
para las que quita el propio agente.

## Continúa

Cuando un agente se queda parado porque se le acabó el cupo, mando puede
escribirle «continua» más tarde para que siga con lo que hacía, sin que
tengas que estar ahí.

En el panel o en la barra lateral, `c` sobre una sesión abierta pregunta
cuándo (la barra arranca con la sesión de su pestaña ya elegida, así que desde
el chat es pasar a la barra con `ctrl+shift+[` y pulsar `c`):

- una hora, `03:30`: la próxima vez que el reloj la marque;
- un plazo, `+2h`, `+45m`, `+1h30m`;
- nada (solo `enter`): cuando el agente vuelva a tener cupo. mando toma la
  hora de renovación de la misma lectura que muestra en la franja de cupos y
  escribe un minuto y medio después. Si hay otra ventana agotada (la semanal
  en cero), espera a esa: que vuelva la de 5 horas no alcanza.

La sesión queda marcada con `↪` y la hora, en el panel y en la barra lateral,
y el detalle dice qué se va a escribir. `C` lo quita. Una sesión tiene uno
programado como mucho: el nuevo reemplaza al anterior.

```sh
mando continua bec8a5ea 03:30          # a esa hora
mando continua bec8a5ea +2h            # dentro de dos horas
mando continua codex:019a              # cuando Codex vuelva a tener cupo
mando continua bec8a5ea 06:00 --text "sigue con lo pendiente"
mando continua                         # qué hay programado y qué pasó con lo de hoy
mando continua bec8a5ea --cancel
```

Sin salir del chat: `.` en vez del id es la sesión desde la que se llama a
mando. En Claude Code y en Codex una línea que empieza con `!` ejecuta un
comando, así que basta escribir en la entrada del agente:

```
! mando continua .          # esta sesión, cuando vuelva el cupo
! mando continua . 03:30
! mando continua . --cancel
```

El texto por defecto se cambia en la configuración:

```toml
[continua]
text = "continua"
```

**Quién lo escribe.** El vigilante (`mando watch`, el servicio que instala
`mando setup`), haya o no un panel abierto; el panel también, mientras esté
abierto. Lo toma uno solo, así que no se escribe dos veces. Si el vigilante no
está corriendo con esta versión, mando lo avisa al programar.

**Cómo lo escribe.** Escribe el texto en la terminal de la sesión, mira la
pantalla y pulsa Enter solo si el texto quedó a la vista. Si hay un diálogo
abierto (un permiso, un menú de opciones), lo escrito no aparece y mando no
pulsa Enter: un Enter a ciegas elegiría la opción que esté marcada. En ese
caso queda anotado como no enviado, con el motivo.

Lo que conviene saber:

- La sesión tiene que seguir abierta en kitty a esa hora. Si el agente la
  reanudó o la compactó y cambió de id, mando escribe en la misma ventana
  mientras siga habiendo ahí una sesión del mismo agente.
- Si mando no estaba corriendo a esa hora (el equipo dormía) y pasa más de
  media hora, ya no lo escribe: a esas alturas puede haber alguien usando la
  sesión.
- Si en la entrada del agente había un borrador a medio escribir, el texto se
  le suma y se envía todo junto.
- El cupo es el de la última lectura que el agente dejó en disco: si el
  servicio lo renueva más tarde de lo que dijo, el agente contestará otra vez
  que no tiene cupo y habrá que programarlo de nuevo.

## El equipo: agentes que encargan a otros agentes

Un agente puede repartir trabajo: le encarga una tarea a otro, que la hace en
su propia sesión, y recibe lo que entrega. Esas sesiones son como las demás:
salen en la barra, debajo de la que las encargó, y puedes entrar en
cualquiera. También puedes encargar tú.

```sh
mando lanzar "explica cómo se calcula el envío"
mando lanzar -r revisor -a codex "revisa el último commit"
mando lanzar -r autor --aparte "agrega el filtro por fecha"   # en su propia copia de git
mando flujo desarrollo "agrega el filtro por fecha"           # plan → código → pruebas → revisión
mando esperar                    # hasta que entreguen, y muestra qué
mando equipo                     # cómo va cada una y cuánto lleva gastado
mando tarea 12                   # lo que entregó (--encargo: lo que recibió; --pantalla: lo que se ve)
mando pedir 12 "corrige lo que dijo la revisión"
mando cancelar 12
mando reintentar 12
mando equipo cerrar              # cierra las sesiones de las que terminaron
```

Para que tus agentes sepan hacerlo, `mando guia --instalar` les deja una skill
en el proyecto (`.claude/skills` y `.agents/skills`); con `--global`, en tu
carpeta personal. Sin instalar nada basta con pedirles que lean `mando guia`.

Límites:

- Las tareas terminadas se olvidan a los 30 días; sus sesiones, no.
- Trabajan cuatro a la vez; el resto espera en cola, también si falta memoria.
  La cola avanza cuando alguien encarga, espera o entrega: mando no abre
  agentes por su cuenta, tampoco tras un reinicio.
- Quien hace una tarea no puede encargar otras.
- La primera vez en una carpeta, el agente pregunta si confías en ella antes de
  empezar. La tarea sale como «sin empezar» en la barra: entra y respóndele.
- mando no se salta los permisos de ningún agente. Si una tarea pide uno, sale
  como «te espera» y lo respondes tú. Eso incluye el `mando listo` con que
  entrega: en Claude Code puedes permitirlo con `Bash(mando listo:*)`. No
  permitas `mando` entero: ahí cabe `mando clean`.
- Codex corre sus órdenes encerradas en la carpeta y no puede escribir en los
  datos de mando. Su entrega queda en `.mando/entregas` de esa carpeta y mando
  la recoge cuando alguien la espera. Si es Codex quien encarga, tendrá que
  pedirte permiso para correr `mando lanzar` fuera de su encierro.
- Las copias aparte quedan en `.mando/aparte/<nº>`, en su rama. mando no las
  fusiona ni las borra (`git worktree remove <carpeta>`).
- Solo Claude Code dice si está ocupado, quieto o esperando. De los demás se
  sabe si siguen abiertos y si entregaron.

```toml
[equipo]
max = 4              # cuántas trabajan a la vez
min_free_mb = 2048   # RAM que tiene que quedar libre para abrir otra
```

### Roles, formatos y flujos

`mando equipo definiciones` muestra los que valen en la carpeta y
`mando equipo iniciar` crea `.mando/equipo.toml` para escribir los del
proyecto. Los que quieras en todos van en `~/.config/mando/equipo.toml`. Con el
nombre de uno de fábrica, el tuyo lo reemplaza.

```toml
[rol.backend]
about = "Escribe el código del servidor"
agents = ["codex", "claude"]            # en orden: el primero instalado y con cupo
model = "…"                             # vale para el primero de la lista
skills = ["api-smoke-testing", "docs/estilo.md"]   # por nombre, o un archivo del proyecto
format = "corto"
apart = true                            # en su propia copia de git
text = """
Cómo trabaja, qué cuida y qué no hace."""

[formato.corto]
text = "Qué hiciste, cómo lo comprobaste y qué falta. Un renglón cada uno."

[flujo.arreglo]
about = "Arregla y revisa"
step = [
  { id = "codigo", role = "backend" },
  { id = "revision", role = "revisor", after = ["codigo"], in = "codigo", task = "Revisa el arreglo de: {encargo}" },
]
```

`after` es lo que tiene que estar listo antes (cada paso recibe lo que
entregaron) e `in` lo pone a trabajar en la carpeta de otro paso. En estos
archivos solo hay texto y nombres: nada se ejecuta ni se le pasa como opción a
un agente, salvo el modelo. Pero el texto sí le llega como instrucción: en un
proyecto ajeno, léelo antes de usarlo, como harías con su `CLAUDE.md`.

## La ventana única

Con kitty como anfitrión, la barra de mando y el chat son dos ventanas de
kitty, y mando le pide a kitty lo que necesita. En la ventana única mando es
el dueño de la terminal del agente: lanza el programa en un PTY propio,
interpreta lo que escribe y lo dibuja en un panel suyo, con la barra de
sesiones al lado. Todo vive en una sola pantalla, y mando puede dibujar
encima, quedarse con teclas y escribirle al agente sin intermediarios.

```sh
mando ventana        # o `mando win`, en cualquier terminal
```

No toca lo que tengas abierto en kitty: esas sesiones siguen en la barra y
`↵` salta a su ventana como siempre. Lo que se abra desde la ventana única
(`n`, `r`, restaurar un grupo) queda embebido en ella.

Para que sea lo normal, en `~/.config/mando/config.toml`:

```toml
[terminal]
host = "mando"
```

Con eso `mando` a secas abre la ventana única, `mando app` (y el atajo que
`mando setup` dejó en Hyprland) la abre o la trae al frente, y `mando open`,
`mando restore` y compañía abren embebido aunque se llamen desde otra
terminal (y abren la ventana si no la había). Con `host = "kitty"` todo
sigue como antes y `mando ventana` es opcional.

### Teclas y ratón

`ctrl+espacio` es la tecla de mando. Desde el chat o desde la barra, abre
la lista de todos los atajos y espera una tecla más; `esc` la cierra. No
usa la fila de funciones, así que sirve igual en un teclado que no la
tiene. Cómo se ve: `docs/vista/ventana-6-atajos.png`.

| Tras `ctrl+espacio` | Directo | Hace |
| --- | --- | --- |
| `b` | `F2` | pasa de la barra al chat y vuelta |
| `j` o `↓` · `k` o `↑` | `alt+↓` · `alt+↑` | sesión siguiente · anterior, en el orden de la barra |
| `1`…`9` | `alt+1`…`alt+9` | la sesión con ese número |
| `o` | `F3` | con dos sesiones a la vista, pasa el teclado a la otra |
| `n` | | sesión nueva: pregunta en qué carpeta |
| `t` | | terminal suelta, en la carpeta de la sesión que se muestra |
| `c` | | programar «continúa» en esta sesión |
| `x` | `alt+x` | cerrar esta sesión: el agente y su terminal. Si el agente no está quieto, o no lo dice, pregunta antes |
| `d` | | ver dos sesiones a la vez, o volver a una |
| `/` · `y` | | buscar en lo escrito · copiar todo lo escrito |
| `p` | | el panel completo: grupos, consumo y cupos |
| `l` | | pasar la próxima tecla al programa |
| `:` | `F1` | la lista de comandos, que se filtra escribiendo |
| `q` | | salir de mando; lo abierto sigue corriendo |
| `?` | | pasa a las teclas de la barra y del chat, si no caben al lado |

Cerrar una sesión no borra la conversación: se reanuda desde la barra o con
`mando open`. Con el teclado en la barra, `x` y `alt+x` cierran la que está bajo
el cursor sin entrar en ella.

El número de cada sesión abierta va en la barra, al final de su título, y
en la franja de arriba del chat (`2/4`). `ctrl+AvPág` y `ctrl+RePág` también
cambian de sesión, y `mayús+RePág` y `mayús+AvPág` suben y bajan por lo ya
escrito.

La tecla de mando se cambia en la configuración (`ctrl+b`, `alt+m`, `f12`…;
una letra sola no vale, se comería lo que se escribe):

```toml
[terminal]
leader = "ctrl+space"
```

Todo lo demás llega al programa tal cual, incluido `mayús+enter` si la
terminal de fuera habla el teclado moderno (kitty lo hace). Si el programa
usa una de las teclas de mando (Codex abre sus avisos con `F2`), el comando
«Pasar la próxima tecla al programa» se la entrega esa vez.

En la barra valen sus teclas de siempre; `?` las lista junto con todas las
demás. `f` abre el panel completo encima y `q` sale de la ventana, después
de preguntar. Con el teclado en la barra el borde se enciende y la franja
del chat lo dice; ahí una letra que no hace nada, o `ctrl+c`, no cierra ni
abre nada: recuerda que `esc` vuelve al chat.

Con el ratón: un clic lleva el foco a la barra o al chat; arrastrar sobre el
chat selecciona y copia al portapapeles (doble clic, la palabra; triple, el
renglón); la rueda mueve lo ya escrito; arrastrar la línea divisoria cambia
el ancho de la barra, que se recuerda. Si el programa pidió el ratón (vim,
htop), los clics son para él: con `mayús` se los queda mando.

Los comandos de `F1`: sesión nueva, terminal suelta en la carpeta de la
sesión que se muestra, programar «continúa» para ella, buscar en lo escrito
(`↵` o `↑` van al hallazgo anterior, `↓` al siguiente), copiar todo lo
escrito, ver dos sesiones a la vez, el panel completo, cerrar la sesión y
salir.

**Sesión nueva** (`n` en la barra, o `ctrl+espacio` y `n`) pregunta en qué
carpeta. El agente es el asignado a la carpeta elegida (`mando agent`) o, si
no tiene, el de la sesión desde la que se pide; `ctrl+a` pasa al siguiente
agente instalado:

- Sin escribir nada, lo primero es la carpeta de esa sesión: `↵` abre ahí,
  como antes. Debajo, las carpetas donde ya hubo sesiones, como un árbol
  sencillo: cada una cuelga de la que la contiene, las vecinas se juntan
  bajo su carpeta, y en cada nivel va primero la más usada. A la derecha,
  cuántas sesiones tuvo y cuándo fue la última.
- Al escribir se filtran las conocidas: `andes api` deja las que llevan las
  dos palabras en la ruta.
- Una ruta (`~/…` o `/…`, escrita o pegada) lista lo que hay en el disco,
  se haya usado o no; `tab` entra en la carpeta elegida y muestra lo de
  dentro. Las ocultas aparecen al escribir su punto.
- `↑` `↓` eligen, `↵` abre, `ctrl+u` borra lo escrito y `esc` cierra sin
  abrir nada.

«Ver dos sesiones a la vez» parte el lado del chat: la que se muestra se
queda con el teclado y la siguiente aparece al lado (o debajo, si la
pantalla no da para dos columnas de 40). `F3` o un clic pasan el teclado a
la otra sin mover ninguna de su sitio; `ctrl+AvPág` cambia la sesión de la
mitad que tiene el teclado; elegir en la barra una que ya está a la vista
solo lleva el teclado allá. El mismo comando vuelve a una sola.

En una pantalla de menos de 70 columnas se ve la barra o el chat, no los
dos: `ctrl+espacio` y `b`, o `F2`, alternan.

### Lo abierto no depende de la ventana

Cada programa embebido corre bajo un proceso guardián propio (`mando hold`,
que no se llama a mano): es el dueño del PTY, guarda la pantalla y lo ya
escrito, y atiende por un socket en `$XDG_RUNTIME_DIR/mando/`. La ventana
solo se conecta a ellos. Por eso:

- cerrar la ventana (o que se caiga) no cierra nada: al reabrirla, cada
  sesión está como quedó, también un editor a pantalla completa;
- `mando send`, `mando continua` y el vigilante le escriben a una sesión
  embebida aunque no haya ventana abierta;
- un panel se cierra cuando termina su programa, o con «Cerrar este panel».

Solo hay una ventana a la vez por instancia: una segunda trae la primera al
frente. Los guardianes no sobreviven a cerrar la sesión del escritorio ni a
reiniciar el equipo; ahí lo que queda es lo de siempre, `mando restore`.

### Qué está comprobado

Cada cosa dice cómo se comprobó: con pruebas automáticas, que corren sin
pantalla y no tocan tus sesiones, o a mano en una terminal de verdad con
agentes de verdad. La lista completa, con fechas y capturas, está en
[docs/comprobado.md](docs/comprobado.md).

## Agentes

| Agente | Lee de | Reanuda con | Estado |
| --- | --- | --- | --- |
| Claude Code | `~/.claude/projects/**/*.jsonl` | `claude --resume <id>` | probado con datos reales |
| Codex | `~/.codex/sessions/**/rollout-*.jsonl` | `codex resume <id>` | probado con datos reales |
| opencode | `~/.local/share/opencode/opencode.db` | `opencode --session <id>` | probado con datos reales |
| Gemini CLI | `~/.gemini/tmp/<proyecto>/chats/` | `gemini --resume <id>` | lectura probada; reanudar sin ejecutar |
| Antigravity CLI (`agy`) | `~/.gemini/antigravity-cli/conversation_summaries.db` y `conversations/<id>.db` | `agy --conversation <id>` | lectura probada con datos reales de la 1.5.11; reanudar sin ejecutar |
| Cursor | `<raíz>/chats/<hash>/<id>/meta.json` | `cursor-agent --resume <id>` | formato sin verificar con datos reales |

Todo se abre en solo lectura. mando nunca ejecuta un agente para consultarlo:
solo lo lanza cuando abres o reanudas una sesión.

Claude Code puede pasar una conversación a un trabajo de fondo y dejar la
terminal como su vista (el proceso de la terminal pasa a ser `claude attach
<trabajo>`). mando la sigue mostrando en esa ventana, con la sesión y el
estado del trabajo, y cuenta la memoria de ese trabajo como «de fondo» de
Claude.

## Extender

- **Complementos**: un ejecutable `mando-<nombre>` en `PATH` se usa como
  `mando <nombre>`. Recibe `MANDO_BIN` con la ruta de mando; con
  `mando ls --json`, `mando usage --json`, `mando mem --json` y
  `mando limits --json` tiene los datos.
- **Atajos**: `[[action]]` en la configuración liga una tecla de la interfaz a
  un comando con `{cwd} {id} {agent} {group} {title}`.
- **Otro agente**: implementar `AgentAdapter` (`crates/mando-core/src/adapter.rs`)
  en `crates/mando-adapters`, detrás de una feature de Cargo, y agregarlo en
  `all()`. `limits()` y `owns_process()` son opcionales: cupos y procesos de
  fondo del agente.
- **Otra terminal**: implementar `TerminalHost` (`crates/mando-core/src/host.rs`)
  en `crates/mando-hosts` y registrarlo en `by_name`.

## Estructura

```
crates/mando-core      modelo, configuración, grupos, índice SQLite, sesiones vivas, memoria, cupos
crates/mando-adapters  un módulo por agente
crates/mando-hosts     kitty, su puente para instancias ya abiertas, Hyprland y los paneles propios
crates/mando-term      terminal embebida: PTY, emulador, copia de pantalla y guardián
crates/mando           línea de comandos e interfaz
```

Datos en `~/.local/share/mando/mando.db` (en Windows,
`%LOCALAPPDATA%\mando\mando.db`). El índice de sesiones es una caché que se
reconstruye sola; grupos manuales, fijadas y ocultas viven en la misma base y
se conservan. `MANDO_CONFIG_DIR` y `MANDO_DATA_DIR` cambian las rutas.

## Varias instancias

`mando --instance pruebas` (o `MANDO_INSTANCE=pruebas`) es otro mando que
convive con el principal:

- tiene sus datos aparte, en `~/.local/share/mando/instances/pruebas`, y usa
  la configuración principal salvo que exista
  `~/.config/mando/instances/pruebas/config.toml`;
- tiene su propia ventana (clase `mando-pruebas`) y su propio panel: abrir
  uno no trae al frente ni reemplaza el de otra instancia;
- marca en kitty lo que abre, y lo que lleva la marca de otra instancia se
  deja como está: se puede ver y enfocar, pero no se mueve a otra ventana,
  no se le pone barra y `undock` no lo cierra;
- sus barras laterales y su panel heredan la instancia.

Las sesiones de los agentes son las mismas para todas: están en el disco de
cada agente, no en mando. Una instancia nueva las lee completas la primera
vez. El nombre admite hasta 24 letras minúsculas, dígitos, `-` y `_`.

Sin `--instance`, un segundo `mando` no abre otro panel ni cierra nada: trae
al frente el que ya está abierto.

## Pruebas

```sh
cargo test --workspace
cargo test --workspace -- --ignored   # lee tus sesiones reales, sin modificarlas
```

Las pruebas de la ventana única corren `mando` de verdad, pero en carpetas
aparte y dentro de un terminal emulado: no abren ventanas ni tocan lo que
tengas corriendo. Algunas usan `vim`, `python3` y `kitty` si están
instalados (de kitty, solo su intérprete, sin ventana) y se saltan si no.

En cada cambio, GitHub corre formato, clippy y las pruebas en Linux, y
compila y prueba en Windows (`.github/workflows/ci.yml`). La prueba de humo
(`crates/mando/tests/humo.rs`) es la que corre igual en los dos sistemas:
arranca `mando` de verdad, abre una sesión dentro de la ventana, le escribe y
comprueba que sigue viva al cerrarla.

## Contribuir

Los reportes de error y las ideas van en los
[issues](https://github.com/Allrivenjs/mando/issues); cómo preparar un cambio
y qué se le pide está en [CONTRIBUTING.md](CONTRIBUTING.md). Lo que más ayuda
ahora mismo: probar mando en Windows y contar qué pasó.

## Licencia

[MIT](LICENSE).
