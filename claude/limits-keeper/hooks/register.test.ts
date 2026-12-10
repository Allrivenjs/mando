import { expect, mock, test } from 'claude-code/testing'
import type { On, SessionRateLimit } from 'claude-code'

const NOW = Date.parse('2026-12-10T00:00:00.000Z')
const HOUR = 3_600_000

const FIVE_HOUR: SessionRateLimit = { kind: 'five_hour', percentUsed: 40, resetsAt: '2026-12-10T04:00:00.000Z' }
const WEEK: SessionRateLimit = { kind: 'seven_day', percentUsed: 21, resetsAt: '2026-12-16T07:00:00.000Z' }
const WEEK_MODEL: SessionRateLimit = { kind: 'seven_day_fable', percentUsed: 63.5, resetsAt: '2026-12-16T07:00:00.000Z' }

type World = { rateLimits?: SessionRateLimit[]; entries?: Record<string, unknown>; rival?: unknown }

/**
 * Lo que hay bajo el complemento: el reloj, el almacén (con la versión de cada
 * clave, como lo lleva el motor) y lo que el motor sabe del uso. `rival` es lo
 * que otra sesión alcanza a guardar justo antes de la primera escritura del
 * complemento, que por eso no entra.
 */
function world (on: On, { rateLimits = [], entries = {}, rival }: World = {}) {
  const clock = mock.clock(on, { now: NOW })
  const store: Record<string, unknown> = { ...entries }
  const versions: Record<string, number> = {}
  const write = (key: string, value: unknown) => {
    store[key] = JSON.parse(JSON.stringify(value))
    versions[key] = (versions[key] ?? 0) + 1
  }
  let isRivalAhead = rival !== undefined

  on('store.get', ($, e) =>
    e.isVersioned ? { value: store[e.key], version: versions[e.key] ?? 0 } : { value: store[e.key] })
  on('store.set', ($, e) => {
    if (e.key === 'limits' && isRivalAhead) {
      isRivalAhead = false
      write(e.key, rival)
    }
    const version = versions[e.key] ?? 0
    if (e.ifVersion === undefined) {
      write(e.key, e.value)
      return { value: undefined }
    }
    if (e.ifVersion !== version) return { value: { isSet: false, version } }
    write(e.key, e.value)
    return { value: { isSet: true, version: version + 1 } }
  })
  on('session.start', ($, e) => ({ cwd: e.cwd }))
  on('session.usage', () => ({ value: { startedAt: NOW, context: { window: 200_000 }, rateLimits } as never }))
  on('session.measure', ($, e) => ({ changed: e.changed }))
  return { clock, store }
}

const measure = (rateLimits: SessionRateLimit[]) =>
  ({ context: { window: 200_000 }, rateLimits, changed: ['rateLimits'] }) as never

test('every window the engine reports is kept, not only the two usual ones', async ($, on) => {
  const w = world(on)
  await $.session.measure(measure([FIVE_HOUR, WEEK, WEEK_MODEL]))

  expect(w.store.limits).toEqual([
    { ...FIVE_HOUR, at: NOW },
    { ...WEEK, at: NOW },
    { ...WEEK_MODEL, at: NOW }
  ])
  expect(w.store.at).toBe(NOW)
  expect(w.store.kinds).toEqual({ five_hour: NOW, seven_day: NOW, seven_day_fable: NOW })
})

test('nothing is kept when the session starts: what it holds may be old', async ($, on) => {
  const w = world(on, { rateLimits: [FIVE_HOUR, WEEK_MODEL] })
  await $.session.start({ cwd: '/project', surface: 'terminal', isInteractive: true })

  expect(w.store.limits).toBeUndefined()
  expect(w.store.at).toBeUndefined()
})

test('an older figure of the same window never lowers what is spent', async ($, on) => {
  // Lo que pasó el 2026-12-09: otra sesión ya había guardado 89 y 22, y esta
  // llegó después con las cifras que tenía de antes.
  const saved = [{ ...FIVE_HOUR, percentUsed: 89, at: NOW - 600 }, { ...WEEK, percentUsed: 22, at: NOW - 600 }]
  const w = world(on, { entries: { limits: saved } })
  await $.session.measure(measure([{ ...FIVE_HOUR, percentUsed: 66 }, { ...WEEK, percentUsed: 18 }]))
  expect(w.store.limits).toEqual(saved)

  // La misma ventana con más gastado sí entra.
  await $.session.measure(measure([{ ...FIVE_HOUR, percentUsed: 91 }, { ...WEEK, percentUsed: 22 }]))
  expect(w.store.limits).toEqual([{ ...FIVE_HOUR, percentUsed: 91, at: NOW }, { ...WEEK, percentUsed: 22, at: NOW }])

  // Y una ventana que se renueva más tarde es otra, la vigente, aunque lleve menos.
  const renewed = { kind: 'five_hour', percentUsed: 2, resetsAt: '2026-12-10T09:00:00.000Z' }
  await $.session.measure(measure([renewed]))
  expect((w.store.limits as unknown[])[0]).toEqual({ ...renewed, at: NOW })

  // Una cifra de una ventana ya renovada no se guarda.
  await w.clock.advance(12 * HOUR)
  await $.session.measure(measure([{ ...renewed, percentUsed: 50 }, { ...WEEK, percentUsed: 30 }]))
  expect((w.store.limits as { kind: string }[]).map(limit => limit.kind)).toEqual(['seven_day'])
})

test('a window missing from a later reading keeps its last figure until it resets', async ($, on) => {
  const w = world(on)
  await $.session.measure(measure([FIVE_HOUR, WEEK, WEEK_MODEL]))

  // Otra respuesta, de otro modelo: no trae la ventana de aquel.
  await w.clock.advance(HOUR)
  await $.session.measure(measure([{ ...FIVE_HOUR, percentUsed: 55 }, WEEK]))
  expect(w.store.limits).toEqual([
    { ...FIVE_HOUR, percentUsed: 55, at: NOW + HOUR },
    { ...WEEK, at: NOW + HOUR },
    { ...WEEK_MODEL, at: NOW }
  ])
  expect(w.store.at).toBe(NOW + HOUR)

  // Pasada su renovación, una cifra vieja ya no vale: se va. Lo visto queda anotado.
  await w.clock.advance(7 * 24 * HOUR)
  await $.session.measure(measure([{ kind: 'five_hour', percentUsed: 3, resetsAt: '2026-12-17T06:00:00.000Z' }]))
  expect((w.store.limits as { kind: string }[]).map(limit => limit.kind)).toEqual(['five_hour'])
  expect(Object.keys(w.store.kinds as object).sort()).toEqual(['five_hour', 'seven_day', 'seven_day_fable'])
})

test('what another session saved in between is not lost', async ($, on) => {
  // La otra sesión usa el modelo y guarda su ventana, además de una lectura
  // de la de 5 horas más nueva que la nuestra.
  const rival = [{ ...WEEK_MODEL, at: NOW - 5 }, { ...FIVE_HOUR, percentUsed: 48, at: NOW + 7 }]
  const w = world(on, { rival })
  await $.session.measure(measure([FIVE_HOUR, WEEK]))

  expect(w.store.limits).toEqual([
    { ...FIVE_HOUR, percentUsed: 48, at: NOW + 7 },
    { ...WEEK, at: NOW },
    { ...WEEK_MODEL, at: NOW - 5 }
  ])
})

test('an empty reading changes nothing, and a broken store is started over', async ($, on) => {
  const w = world(on, { entries: { limits: 'roto', at: 'nunca', kinds: [1, 2] } })
  await $.session.measure(measure([]))
  expect(w.store.limits).toBe('roto')
  expect(w.store.at).toBe('nunca')

  await $.session.measure(measure([WEEK, { kind: '', percentUsed: 1 }, { kind: 'raro', percentUsed: Number.NaN }]))
  expect(w.store.limits).toEqual([{ ...WEEK, at: NOW }])
  expect(w.store.kinds).toEqual({ seven_day: NOW })
  expect(w.store.at).toBe(NOW)
})
