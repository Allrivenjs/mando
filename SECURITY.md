# Seguridad

## Qué toca mando

Saberlo ayuda a juzgar un reporte:

- **Lee** lo que cada agente guarda en disco (sesiones, transcritos, cupos),
  en solo lectura. No lee credenciales ni tokens de ningún agente.
- **Usa la red para una sola cosa:** saber si hay una versión nueva. El
  vigilante le pide una vez al día a GitHub la página de la última versión
  publicada y lee su número; no manda nada de la máquina ni de las sesiones,
  y no hay telemetría. Se apaga con `[update] check = false`. No se actualiza
  solo salvo que se pida (`[update] auto = true`); `mando update` baja el
  binario publicado, compara su suma con `SHA256SUMS` y lo pone en lugar del
  instalado. Esa suma cubre una descarga dañada, no una versión publicada
  con mala intención.
- **Escribe** su configuración y sus datos (`~/.config/mando`,
  `~/.local/share/mando`; en Windows, `%APPDATA%\mando` y
  `%LOCALAPPDATA%\mando`) y, con `mando setup`, lo que ese comando anuncia
  antes con `--dry-run`.
- **Lanza** agentes solo cuando abres o reanudas una sesión, con tu usuario y
  tu entorno.
- **Escucha** solo en tu máquina: en Unix, sockets de archivo en una carpeta
  de tu usuario (`0700`); en Windows, puertos de `127.0.0.1` que piden una
  clave guardada en un archivo de tu perfil. Quien puede hablarle a un
  guardián puede escribir en esa sesión como si tecleara.
- De un comando que corre un agente muestra el programa y el subcomando,
  nunca sus opciones ni valores.

## Reportar una vulnerabilidad

Por favor, **no abras un issue público con los detalles**. Usa el reporte
privado de GitHub: pestaña *Security* del repositorio → *Report a
vulnerability*. Si no está disponible, abre un issue que diga solo que tienes
algo de seguridad que reportar y se te contactará.

Incluye la versión (`mando --version`), el sistema, qué puede hacer un
atacante y cómo reproducirlo. Solo la última versión publicada recibe
correcciones.
