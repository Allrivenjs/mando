# limits-keeper

Complemento de Claude Code que deja en disco cada ventana de cupo de la
suscripción que Claude Code informa: la de 5 horas, la semanal y, si llegan,
las semanales de un modelo o producto (`seven_day_<nombre>`). No dibuja nada.
Existe para que `mando` muestre esos cupos sin consultar a ningún servicio ni
leer credenciales.

## Qué hace

- Cada vez que Claude Code mide el uso (después de cada turno, o cuando una
  ventana se mueve un punto), guarda lo que recibe en su almacén:
  `~/.claude/plugins/store/limits-keeper_*.json`. Al empezar la sesión no
  guarda nada: lo que la sesión trae en memoria puede ser de hace rato.
- Una respuesta no siempre trae todas las ventanas. La que falta conserva su
  última cifra, con la hora en que se leyó, hasta que llega su renovación.
- Varias sesiones comparten el almacén. De una misma ventana queda la que se
  renueva más tarde y, si es la misma, la cifra más alta: dentro de una
  ventana lo gastado solo crece, así que una cifra menor es una lectura vieja.
- Anota qué tipos de ventana han llegado alguna vez (`kinds`), para saber si
  Claude Code entrega aquí la de un modelo.

Lo que guarda:

```json
{
  "limits": [
    { "kind": "five_hour", "percentUsed": 40, "resetsAt": "2026-12-10T04:00:00.000Z", "at": 1796860800000 },
    { "kind": "seven_day", "percentUsed": 21, "resetsAt": "2026-12-16T07:00:00.000Z", "at": 1796860800000 }
  ],
  "kinds": { "five_hour": 1796860800000, "seven_day": 1796860800000 },
  "at": 1796860800000
}
```

## Qué no hace

No usa la red, no lee credenciales ni archivos, no cambia nada de la sesión:
solo mira las cifras que Claude Code ya le pasa a cualquier complemento
(`session.measure` y `$.session.usage()`). Solo puede guardar las ventanas que
Claude Code le entregue; si la de un modelo no llega por esa vía, no aparece.

Convive con Sub Meter: no lo toca ni lo necesita.

## Instalar

Desde la carpeta del proyecto `mando`:

```sh
claude plugin marketplace add ./claude
claude plugin install limits-keeper@mando
```

Las sesiones de Claude Code que ya están abiertas lo toman con
`/reload-plugins` o al reiniciarlas. Para quitarlo:

```sh
claude plugin uninstall limits-keeper@mando
claude plugin marketplace remove mando
```

## Probar

```sh
claude plugin validate claude/limits-keeper
claude plugin test claude/limits-keeper
```
