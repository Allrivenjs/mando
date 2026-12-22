# Contribuir a mando

Gracias por querer mejorarlo. Esto es lo que hace falta saber.

## Preparar el entorno

```sh
git clone https://github.com/Allrivenjs/mando
cd mando
cargo build
cargo test --workspace
```

Hace falta Rust estable y reciente. En Windows, el toolchain de MSVC.
Algunas pruebas usan `vim`, `python3` y `kitty` si están instalados y se
saltan si no.

Las pruebas no tocan tus sesiones ni tus ventanas: corren en carpetas aparte.
Las marcadas con `#[ignore]` sí leen tus sesiones reales (sin modificarlas) y
solo corren si las pides: `cargo test --workspace -- --ignored`.

Para probar a mano sin mezclarlo con tu mando de todos los días, usa otra
instancia: `cargo run -- --instance pruebas ventana`.

## Antes de mandar un cambio

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Es lo mismo que corre CI en Linux; en Windows compila y corre las pruebas.

## Cómo está escrito

- **Idioma**: lo que lee la persona (mensajes, ayuda, documentación) y los
  comentarios van en español; los nombres del código, en inglés.
- **Errores**: fuera de las pruebas no hay `unwrap`, `expect` ni `panic!`.
  Lo que puede fallar devuelve `Result` y el mensaje dice qué pasó.
- **Pruebas**: cada comportamiento nuevo llega con su prueba. El nombre de
  la prueba dice qué se espera, como una frase
  (`a_paste_that_arrives_key_by_key_is_put_back_together`).
- **Varios sistemas**: lo que cambia de un sistema a otro se escribe como una
  función que recibe el sistema (`fn default_ignore(windows: bool)`) y se
  prueba para los dos desde cualquiera. `#[cfg(windows)]` queda para lo que
  de verdad solo existe allí. Si tocas algo de Windows y no tienes Windows,
  dilo en el cambio: CI lo compila, pero no lo usa.
- **Colores**: el texto lleva un contraste de 4,5 a 1 o más, y el color nunca
  es la única señal: va con una palabra, una letra o una forma.
- **Dependencias**: pocas. No se usa el crate `regex`.

## Lo que mando no hace

- **No ejecuta agentes para consultarlos.** Lee lo que dejan en disco, en
  solo lectura. Una prueba tampoco debe lanzar un agente de verdad: hay
  agentes de mentira en `crates/mando/tests/`.
- **No lee credenciales, y la red solo para sus propias versiones.** Los
  cupos salen de lo que cada agente ya anotó en disco. La única petición es
  la de `update.rs` (cuál es la última versión, y bajarla si se pide); nada
  más debe usar la red, y ninguna prueba la toca.
- **No cierra lo que no abrió.** Los programas de otra instancia o de la
  persona se dejan como están.

## Agregar un agente o una terminal

- Un agente: implementar `AgentAdapter` (`crates/mando-core/src/adapter.rs`)
  en un módulo de `crates/mando-adapters`, detrás de una feature de Cargo, y
  agregarlo en `all()`. Incluye una prueba con datos de ejemplo (inventados,
  nunca una sesión real) y di en la tabla del README con qué se comprobó.
- Una terminal: implementar `TerminalHost` (`crates/mando-core/src/host.rs`)
  en `crates/mando-hosts` y registrarla en `by_name`.

## Reportar un error

Incluye el sistema, la terminal, el agente y la salida de `mando doctor`.
Revisa antes de pegar nada que no lleve rutas, nombres de proyectos o
títulos de sesiones que no quieras hacer públicos.
