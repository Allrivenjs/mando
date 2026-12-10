# Qué está comprobado

> Estas notas son de Linux. Algunas capturas (`vista/charla-*.png`,
> `vista/kitty-real-*.png`) son anteriores a los atajos de hoy y muestran en
> la barra de arriba los de entonces (`F1`, `F2`); los vigentes están en
> `vista/ventana-6-atajos.png` y en el README. Lo de Windows está en
> [windows.md](windows.md).

De dos maneras, y cada punto dice cuál. Las pruebas automáticas corren sin
pantalla y no tocan tus sesiones ni tus ventanas. Aparte, a mano y con
permiso, el 2026-12-10 se vio en una ventana de kitty de verdad y con
Claude Code y Codex de verdad, también con cuenta.

- **La ventana, de punta a punta** (`crates/mando/tests/ventana.rs`): `mando ventana`
  corre de verdad dentro de un terminal emulado, con carpetas aparte y un
  agente de mentira que deja su sesión anotada como Claude Code. Abrir una
  sesión embebida, escribirle, `F2`, los comandos, el panel completo, varias
  sesiones, dos a la vez, salir y reabrir con todo en su sitio, la selección
  con el ratón, la rueda, la búsqueda, y un editor de pantalla completa
  (vim) que sobrevive al cierre y sigue el tamaño de su panel. Y todos los
  atajos sin teclas de función: `ctrl+espacio` y su lista, `alt+↑`/`alt+↓`,
  `alt+1`, el número de la sesión en la barra, y que en la barra ni una
  letra suelta ni `ctrl+c` cierran la ventana.
- **«Continúa» sobre una sesión embebida**: se programa desde el propio chat
  (`! mando continua . +1m`), y al vencer lo escribe la ventana; con la
  ventana cerrada lo escribe el vigilante, que llega al panel por su
  guardián.
- **Contra el motor de kitty** (`tests/kitty_engine.py`): con el intérprete
  que trae kitty (`kitty +runpy`, sin abrir ventana), lo que mando escribe lo
  lee el lector de escapes de kitty, y las teclas van codificadas por kitty.
  Comprueba que kitty entiende todo lo que mando dibuja, que concede el
  teclado moderno y lo recupera al salir, que `F1`, `F2`, `ctrl+espacio`,
  `alt+1`, `alt+↓` y `esc` llegan como kitty las manda, y que lo arrastrado
  llega a su portapapeles.
- **Lo que recibe el programa de dentro** (`tests/data/kitty_keys.tsv`, 2548
  combinaciones sacadas del codificador de kitty): cada tecla, con cada
  modificador y en cada modo de teclado, le llega al programa con los mismos
  bytes que le mandaría kitty. Un programa espía confirma además que recibe
  respuesta a lo que los agentes le preguntan a su terminal, `mayús+enter`
  distinguible, los pegados marcados y los avisos de foco. Y un programa
  hecho con ratatui y crossterm, las piezas de Codex, corre dentro de un
  panel con su teclado moderno y su pantalla alterna.

- **Desde fuera de la ventana**: con un `kitty` de mentira que solo anota
  lo que le piden, ir a una sesión embebida sin ventana abierta le pide a
  kitty una con `mando ventana`, y esa ventana arranca mostrando la sesión
  pedida. Con `host = "mando"`, `mando` a secas es la ventana, `mando app`
  la pide, y `mando new` desde otra terminal abre embebido y la ventana lo
  muestra sola. Con un kitty en marcha (también de mentira: contesta a
  `kitty @` sin abrir nada), `mando app` pide una ventana del sistema con
  la clase de mando; si el panel de antes sigue abierto, la pide como
  pestaña de esa misma ventana; y si la ventana única ya está abierta, no
  abre otra: la trae al frente.
- **Colores y anchos**: los colores de la paleta que usa un programa llegan
  a kitty como colores de la paleta (los dibuja con los de tu tema), los de
  256 y los exactos llegan tal cual, y los caracteres anchos ocupan lo mismo
  dentro que fuera. El texto propio de mando se mide con contraste de 4,5 a
  1 sobre Catppuccin Mocha y Latte.

- **Cómo se ve**: `crates/mando/tests/kitty_vista.py` corre la ventana
  contra el motor de kitty, sin abrirla, y dibuja en `vista/` la
  rejilla que kitty tendría en pantalla, con una fuente y la paleta de
  Catppuccin Mocha: vacía, con una sesión, los comandos, dos sesiones a la
  vez y la barra. Son un dibujo fiel de qué hay en cada celda y de qué
  color; el trazo fino de las letras lo pone kitty.
- **La shell de verdad**: un panel con zsh y su configuración (starship)
  arranca, ejecuta, y encuentra `claude` y `codex`, que contestan a
  `--help`.

- **Claude Code y Codex de verdad** (una vez, a mano, el 2026-12-10, con
  Claude Code 2.1.341 y Codex 0.175.0, carpetas de configuración temporales
  y sin cuenta): los dos arrancan dentro de un panel, dibujan su pantalla
  de inicio, obedecen a las flechas y salen con ctrl+c. Los dos preguntan
  por el teclado moderno, el panel contesta y lo activan (Claude Code pide
  el modo 5 y Codex el 7); en esos modos mayús+enter les llega como
  `ESC[13;2u`, distinto de enter, igual que desde kitty. También reciben el
  color de fondo y de letra de la terminal de fuera cuando lo preguntan.

- **Con cuenta, sin enviar mensajes** (una vez, a mano, el 2026-12-10):
  Claude Code y Codex con su configuración real dentro de un panel. Las dos
  cajas de chat se dibujan, mayús+enter hace salto de renglón en las dos, y
  la barra reconoce la sesión de Claude Code como «esperándote» con su
  memoria. Codex no aparece en la barra mientras su sesión no tiene
  mensajes. ctrl+c dos veces los cierra y queda la shell del panel.
- **En una ventana de kitty de verdad** (una vez, el 2026-12-10): la
  ventana única con datos de prueba, en un kitty aparte, flotante y sin
  foco, manejada por su propio socket. Sus capturas están en
  `vista/kitty-real-*.png` y coinciden con los dibujos.

- **Una conversación entera, contra un servidor local** (una vez, a mano,
  el 2026-12-10): Claude Code y Codex de verdad, con carpetas aparte,
  hablando con un servidor de mentira en 127.0.0.1
  (`crates/mando/tests/charla_claude.py` y `charla_codex.py`) que contesta
  texto, pide una herramienta y devuelve una respuesta de 120 renglones.
  Dentro del panel, con los dos: la respuesta se dibuja mientras llega, la
  herramienta corre, «continua» programado desde `F1` llega y se envía, y
  una sesión cerrada se reanuda desde la barra con su conversación. RePág
  y la rueda mueven el historial de cada uno, y su sesión sigue viva si la
  ventana muere y se vuelve a abrir. Las dos a la vez están en
  `vista/charla-dos-agentes.png`.

- **Un mensaje real con cuenta** (una vez, a mano y con permiso, el
  2026-12-10): «responde solo: hola» a Claude Code y a Codex dentro de un
  panel. Los dos contestaron, la barra reconoció las dos sesiones con su
  título, y `F2` entregado a Codex con «Pasar la próxima tecla al
  programa» abrió su aviso. Con la versión final, un mensaje más a Codex
  en una carpeta nueva: su sesión apareció sola en la barra a los 7
  segundos de enviarlo, sin vigilante ni `mando ls` en esos datos.

- **Una sesión larga, contra el servidor local** (una vez, a mano, el
  2026-12-10): los dos agentes a la vez, cada uno con unas 1.500
  herramientas seguidas en seis rondas (`charla_*.py` con 300 pasos por
  mensaje). La ventana siguió respondiendo, la memoria no creció (ventana
  unos 15 MB, cada guardián unos 7 MB) y, con la ventana matada a mitad de
  una ronda, los agentes siguieron trabajando y la ventana reabierta los
  retomó. Cómo quedó: `vista/charla-larga.png`.

La comprobación se dio por cerrada el 2026-12-10 sin una jornada de horas
con cuenta: se preguntó y la respuesta fue «No hace falta», porque gasta
cupo, lo largo ya está visto contra el servidor local y la cuenta ya
respondió dentro del panel. Las pruebas automáticas usan un agente de
mentira: mando no ejecuta agentes para probarse ni gasta tu cupo. Las
imágenes dentro del panel no se dibujan.

Dos cosas que se vieron en esa conversación y conviene saber:

- Claude Code y Codex corren a pantalla completa y guardan ellos su
  historial: para volver atrás se usa RePág o la rueda, que les llegan a
  ellos. De un programa así, mando solo tiene lo que está a la vista, así
  que mayús+RePág no mueve nada y «Buscar en lo escrito» y «Copiar todo lo
  escrito» alcanzan solo la pantalla (visto con los dos). En kitty pasa lo
  mismo.
- Codex no dice qué sesión corre cada proceso, así que una sesión suya
  aparece en la barra cuando ya tiene un mensaje. Para no esperar al
  vigilante (que relee el índice cada cinco minutos), la barra mira cada
  10 segundos si hay una conversación nueva en disco y solo entonces
  relee, como mucho cada 30. Lo cubre una prueba automática con un agente
  de mentira que, como Codex, no dice qué sesión corre. Una sesión que
  cierras tú no queda en «en uso»: está en recientes (`t`) o con `/`.

El vigilante (`mando.service`) pasa solo a la versión nueva cuando se
instala una encima. Uno que venga de antes de esta versión no sabe hacerlo
ni conoce las sesiones embebidas: `mando doctor` y `mando continua` lo
avisan, y se arregla con `systemctl --user restart mando`.

`mando term -- <programa>` sigue ahí como banco de pruebas de la pieza
(`crates/mando-term`): un solo programa embebido, sin guardián, que se
cierra con `F12`.
