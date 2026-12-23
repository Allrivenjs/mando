# Cambios

Lo notable de cada versión. El formato sigue
[Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/).

## Sin publicar

## 0.1.5 — 2026-12-23

### Agregado

- Cerrar una sesión con una tecla: `alt+x` cierra la que se ve y `x` en la barra
  la que está bajo el cursor, con su terminal. Solo pregunta si el agente está
  haciendo algo o no dice cómo está. También `mando close <sesión>` (o `mando
  cerrar`). La conversación queda en disco y se puede reanudar.

## 0.1.4 — 2026-12-23

### Agregado

- El equipo: un agente les encarga tareas a otros y las administra desde su
  terminal. `mando lanzar` abre una sesión con el encargo, `mando esperar`
  recibe lo que entrega, `mando pedir` le pide algo más en la misma sesión, y
  están `mando equipo`, `tarea`, `cancelar` y `reintentar`. Quien la hace
  entrega con `mando listo`. Trabajan cuatro a la vez (`[equipo] max`), el
  resto espera en cola, y quien hace una tarea no puede encargar otras.
- `--aparte` le da a una tarea su propia copia de git, con su rama, en
  `.mando/aparte`. mando no la fusiona ni la borra.
- Roles, formatos de entrega y flujos en `.mando/equipo.toml` (el proyecto) o
  en `equipo.toml` junto a la configuración (todos). `mando flujo desarrollo
  "…"` encadena plan, código, pruebas y revisión.
- `mando guia` les explica a los agentes cómo repartir trabajo, y con
  `--instalar` lo deja como skill del proyecto.
- En la barra, la sesión de una tarea va debajo de la que la encargó, con su
  número y cómo va.

### Corregido

- `mando send` y `mando peek` llegan también a una sesión recién abierta, que
  todavía no tiene ningún mensaje.
- Un agente abierto desde la terminal de otro, dentro de la ventana de mando,
  ya no hereda las variables de esa conversación.

## 0.1.3 — 2026-12-22

### Agregado

- Aviso de versión nueva y `mando update`. El vigilante pregunta una vez al
  día cuál es la última versión publicada y, si es posterior a la instalada,
  lo dicen la barra de sesiones y `mando doctor`. `mando update` la baja,
  compara su suma con la publicada, comprueba que arranca y la pone en lugar
  de la instalada; `mando update --check` solo pregunta. Con `[update] auto
  = true` el vigilante la instala él mismo (en Windows solo avisa), y con
  `check = false` no se pregunta nunca. Es el único uso que mando hace de la
  red; las versiones publican ahora también el binario suelto, que es lo que
  se baja.

- Antigravity CLI (`agy`) como un agente más: sus conversaciones salen en la
  lista, se reanudan con `agy --conversation <id>`, se abren nuevas con
  `mando new -a agy` y su consumo en tokens entra en `mando usage` y en el
  tablero, por modelo. agy no anota costo, así que ese dato sale como `—`.
  `mando clean` no borra ahí.
- En el cuadro de la sesión nueva, `ctrl+a` pasa al siguiente agente
  instalado: ya no hace falta estar parado en una sesión de ese agente.
- `mando agent`: el agente con que se abre lo nuevo, editable sin tocar la
  configuración. `mando agent codex` cambia el de siempre y
  `mando agent agy --dir <carpeta>` le da uno propio a una carpeta y a lo que
  tiene dentro; `--unset` lo quita y sin argumentos muestra los elegidos.
  `mando new` y el cuadro de la sesión nueva lo respetan.

## 0.1.2 — 2026-12-11

### Agregado

- `mando clean` (o `mando limpiar`): dice cuánto disco ocupan las sesiones
  guardadas y borra las viejas (`--older-than 90d`), las de un proyecto
  (`--dir`) o una por su id. Muestra antes qué se iría y pide confirmar;
  `--dry-run` solo muestra y `--yes` no pregunta. No toca lo abierto, lo
  fijado, lo pendiente de restaurar ni lo recién usado. Borra en Claude
  Code, Codex y Gemini CLI; en opencode y Cursor no.

### Cambiado

- El consumo de una sesión se sigue contando en `mando usage` y en el tablero
  aunque la sesión ya no esté en disco, la haya borrado `mando clean` o el
  propio agente. Antes desaparecía con ella.
- En la ventana única, la sesión nueva (`n`) ya no se abre sin más en la
  carpeta de la sesión que se muestra: pregunta en cuál. Ofrece primero esa
  carpeta, luego las ya usadas como un árbol sencillo con la más usada por
  delante, filtra al escribir, y con una ruta lista cualquier carpeta del
  disco (`tab` entra en ella).

## 0.1.1 — 2026-12-11

### Corregido

- El binario de Windows ya no necesita el «Visual C++ Redistributable»: el de
  la 0.1.0 pedía `VCRUNTIME140.dll`, que un Windows recién instalado no trae,
  y ahí no arrancaba. Ahora lleva dentro esa biblioteca, y CI comprueba en
  cada cambio que `mando.exe` no pida nada que el sistema no tenga.
- `mando setup --dry-run | head` termina en silencio en vez de con un pánico.

## 0.1.0 — 2026-12-10

Primera versión pública.

### Agregado

- Lista de sesiones de Claude Code, Codex, opencode, Gemini CLI y Cursor, por
  proyecto y grupo de trabajo, con búsqueda, uso y costo.
- Restaurar lo que estaba abierto antes de apagar, con un vigilante que lo
  anota.
- Sesiones en ventanas de kitty (Linux), con barra lateral, y la ventana de
  mando, que embebe a los agentes en una sola pantalla.
- Memoria por sesión y por agente, cupos de la suscripción y «continúa»
  programado.
- Atajos sin teclas de función: `ctrl+espacio` y una tecla, `alt+↑/↓`,
  `alt+1…9`, y la lista de atajos a la vista.
- Windows, experimental: la ventana de mando sobre ConPTY, PowerShell como
  shell, el vigilante al iniciar la sesión y guardianes por un puerto local.
  Probado en cada cambio sobre Windows de verdad, con un agente de mentira;
  falta el uso con agentes reales. Ver `docs/windows.md`.
- Binarios para Linux y Windows (x86_64) en cada versión.
