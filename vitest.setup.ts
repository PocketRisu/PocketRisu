import { afterAll, vi } from 'vitest'

// Capture real setTimeout before any test replaces globals with fake timers.
const nativeSetTimeout = globalThis.setTimeout.bind(globalThis)

// bits-ui's body-scroll-lock schedules a 24ms window.setTimeout(resetBodyStyle)
// on dialog unmount; if a test file ends before it fires, happy-dom tears down
// `document` first and the dangling callback throws ReferenceError.
afterAll(async () => {
  if (typeof document === 'undefined') return
  if (vi.isFakeTimers()) {
    await vi.runOnlyPendingTimersAsync()
    return
  }
  await new Promise<void>((resolve) => {
    nativeSetTimeout(resolve, 40)
  })
})

// Suppress warning
vi.mock(import('katex'), () => ({}))

vi.stubGlobal('safeStructuredClone', (v: unknown) => JSON.parse(JSON.stringify(v)))

// happy-dom defines a stub `get nodeName() { return '' }` on Node.prototype and
// overrides `nodeName` on subclasses (Element.prototype, Text.prototype, ...),
// whereas the WHATWG DOM spec defines `nodeName` solely on Node.prototype.
// DOMPurify >= 3.4 caches the Node.prototype `nodeName` getter at init time to
// defeat own-property clobbering, which otherwise reads `''` for every node in happy-dom.
if (typeof Node !== 'undefined' && typeof Element !== 'undefined') {
  const baseDesc = Object.getOwnPropertyDescriptor(Node.prototype, 'nodeName')
  const elemDesc = Object.getOwnPropertyDescriptor(Element.prototype, 'nodeName')
  if (baseDesc?.get && elemDesc?.get && baseDesc.get !== elemDesc.get) {
    Object.defineProperty(Node.prototype, 'nodeName', {
      configurable: true,
      enumerable: baseDesc.enumerable ?? false,
      get() {
        let proto = Object.getPrototypeOf(this)
        while (proto && proto !== Node.prototype) {
          const desc = Object.getOwnPropertyDescriptor(proto, 'nodeName')
          if (desc?.get) return desc.get.call(this)
          proto = Object.getPrototypeOf(proto)
        }
        return baseDesc.get!.call(this)
      },
    })
  }
}
