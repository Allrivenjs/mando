import type { EngineInterface, Register, SessionRateLimit } from 'claude-code'

/** Una ventana de cupo como queda guardada: su última lectura y cuándo se tomó. */
type Kept = { kind: string; percentUsed: number; resetsAt?: string; at: number }

/** Cuántos tipos de ventana se recuerdan haber visto, como mucho. */
const KINDS_MAX = 40
/** Cuántas veces se vuelve a intentar cuando otra sesión guardó entremedio. */
const TRIES = 4

const isKept = (value: unknown): value is Kept => {
  if (typeof value !== 'object' || value === null) return false
  const { kind, percentUsed, resetsAt, at } = value as Record<string, unknown>
  return (
    typeof kind === 'string' && kind !== '' &&
    typeof percentUsed === 'number' && Number.isFinite(percentUsed) &&
    (resetsAt === undefined || typeof resetsAt === 'string') &&
    typeof at === 'number' && Number.isFinite(at)
  )
}

/** Cuándo se renueva la ventana, en milisegundos; NaN si no lo dice. */
const resetOf = (window: Kept) => (window.resetsAt === undefined ? Number.NaN : Date.parse(window.resetsAt))

/** Si la ventana ya se renovó: su cifra dejó de valer. Sin hora de renovación no se sabe, y se conserva. */
const hasReset = (window: Kept, now: number) => {
  const resets = resetOf(window)
  return Number.isFinite(resets) && resets <= now
}

/** Lo que Claude Code acaba de informar, ventana por ventana, leído en `now`. */
function read (found: readonly SessionRateLimit[], now: number): Kept[] {
  const fresh: Kept[] = []
  for (const limit of found) {
    if (typeof limit.kind !== 'string' || limit.kind === '') continue
    if (typeof limit.percentUsed !== 'number' || !Number.isFinite(limit.percentUsed)) continue
    if (fresh.some(kept => kept.kind === limit.kind)) continue
    const window: Kept = {
      kind: limit.kind,
      percentUsed: limit.percentUsed,
      ...(typeof limit.resetsAt === 'string' ? { resetsAt: limit.resetsAt } : {}),
      at: now
    }
    // Una cifra de una ventana que ya se renovó es de antes: no dice nada de ahora.
    if (!hasReset(window, now)) fresh.push(window)
  }
  return fresh
}

/** Margen para dar por iguales dos horas de renovación, en milisegundos. */
const SAME_RESET_MS = 60_000

/**
 * Si `a` dice más que `b` sobre la misma ventana. La hora en que se guardó no
 * basta: una sesión puede traer una cifra que tenía de antes. La ventana que
 * se renueva más tarde es la vigente, y dentro de una misma ventana lo gastado
 * solo crece, así que la cifra más alta es la más reciente.
 */
function saysMore (a: Kept, b: Kept) {
  const resetsA = resetOf(a)
  const resetsB = resetOf(b)
  if (!Number.isFinite(resetsA) || !Number.isFinite(resetsB)) return a.at > b.at
  if (Math.abs(resetsA - resetsB) > SAME_RESET_MS) return resetsA > resetsB
  return a.percentUsed > b.percentUsed || (a.percentUsed === b.percentUsed && a.at > b.at)
}

/**
 * Une la lectura nueva con lo guardado. Cada respuesta informa solo algunas
 * ventanas (la de un modelo llega cuando se usa ese modelo), así que las que
 * no vienen conservan su última lectura hasta que se renuevan. De una ventana
 * que está en las dos queda la que dice más: nunca baja lo gastado.
 */
function merge (saved: readonly Kept[], fresh: readonly Kept[], now: number): Kept[] {
  const mine = fresh.map(window => {
    const kept = saved.find(other => other.kind === window.kind)
    return kept !== undefined && saysMore(kept, window) ? kept : window
  })
  const others = saved.filter(kept => !mine.some(window => window.kind === kept.kind) && !hasReset(kept, now))
  return [...mine, ...others]
}

/**
 * Qué tipos de ventana han llegado alguna vez y cuándo fue la última: dice si
 * Claude Code entrega aquí la de un modelo, aunque ya se haya renovado.
 */
async function noteKinds ($: EngineInterface, fresh: readonly Kept[]) {
  const seen = await $.store.get('kinds')
  const known = typeof seen === 'object' && seen !== null && !Array.isArray(seen) ? seen as Record<string, unknown> : {}
  const kinds: Record<string, number> = {}
  for (const [kind, at] of Object.entries(known)) if (typeof at === 'number') kinds[kind] = at
  for (const window of fresh) kinds[window.kind] = Math.max(kinds[window.kind] ?? 0, window.at)
  const recent = Object.entries(kinds).sort((a, b) => b[1] - a[1]).slice(0, KINDS_MAX)
  await $.store.set('kinds', Object.fromEntries(recent))
}

/** Deja en el almacén lo que Claude Code acaba de informar. */
async function remember ($: EngineInterface, found: readonly SessionRateLimit[]) {
  if (found.length === 0) return
  const now = await $.clock.now()
  const fresh = read(found, now)
  if (fresh.length === 0) return

  // Varias sesiones comparten el almacén: se guarda solo si nadie escribió
  // desde que se leyó, y si no, se vuelve a unir con lo que dejó la otra.
  for (let attempt = 0; attempt < TRIES; attempt++) {
    const held = await $.store.get('limits', { isVersioned: true })
    const saved = Array.isArray(held.value) ? held.value.filter(isKept) : []
    const { isSet } = await $.store.set('limits', merge(saved, fresh, now), { ifVersion: held.version })
    if (!isSet) continue

    await noteKinds($, fresh)
    const at = Number(await $.store.get('at'))
    await $.store.set('at', Number.isFinite(at) ? Math.max(at, now) : now)
    return
  }
}

export const register: Register = on => {
  // Solo cuando Claude Code mide: tras cada turno, o cuando una ventana se
  // mueve un punto. Al empezar la sesión no se guarda nada: lo que la sesión
  // trae en memoria puede ser de hace rato, y no dice de cuándo es.
  on('session.measure', async ($, e, next) => {
    await remember($, e.rateLimits).catch(() => {})
    return next(e)
  })
}
