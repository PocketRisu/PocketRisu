// @vitest-environment node

import { createRequire } from 'node:module'
import { dirname, sep } from 'node:path'
import { loadPyodide, version as pyodideVersion } from 'pyodide'
import { afterEach, describe, expect, test, vi } from 'vitest'

describe('pyodide 314 runtime compatibility', () => {
  test('boots local pyodide 314 and executes pyworker FFI flow without network', async () => {
    const require = createRequire(import.meta.url)
    const indexURL = `${dirname(require.resolve('pyodide/package.json'))}${sep}`

    expect(pyodideVersion).toMatch(/^314\./)

    const py = await loadPyodide({ indexURL })
    expect(py.version).toBe(pyodideVersion)

    py.unregisterJsModule('js')
    expect(() => py.runPython('import js')).toThrow()

    py.registerJsModule('risuai', {
      fetchValue: async (key: string) => `val:${key}`,
    })

    py.FS.writeFile(
      './cd.py',
      [
        'import sys',
        'import risuai',
        '',
        'async def run():',
        '    value = await risuai.fetchValue("hello")',
        '    return f"{value}:{sys.version_info.major}.{sys.version_info.minor}"',
      ].join('\n'),
    )

    const result = await py.pyimport('cd')?.['run']?.()
    expect(result).toBe('val:hello:3.14')
  }, 30_000)
})

describe('pyworker message protocol & CDN indexURL', () => {
  const savedGlobals = new Map<string, PropertyDescriptor | undefined>()
  const patchedKeys = ['self', 'addEventListener', 'removeEventListener', 'dispatchEvent'] as const

  function installWorkerGlobals(postMessage: ReturnType<typeof vi.fn>) {
    for (const key of patchedKeys) {
      if (!savedGlobals.has(key)) {
        savedGlobals.set(key, Object.getOwnPropertyDescriptor(globalThis, key))
      }
    }
    const bus = new EventTarget()
    const workerSelf: Record<string, unknown> = { postMessage, onmessage: null }
    Object.defineProperty(globalThis, 'self', { value: workerSelf, configurable: true, writable: true })
    Object.defineProperty(globalThis, 'addEventListener', { value: bus.addEventListener.bind(bus), configurable: true, writable: true })
    Object.defineProperty(globalThis, 'removeEventListener', { value: bus.removeEventListener.bind(bus), configurable: true, writable: true })
    Object.defineProperty(globalThis, 'dispatchEvent', { value: bus.dispatchEvent.bind(bus), configurable: true, writable: true })
    return workerSelf
  }

  afterEach(() => {
    for (const key of patchedKeys) {
      if (!savedGlobals.has(key)) continue
      const desc = savedGlobals.get(key)
      if (desc) {
        Object.defineProperty(globalThis, key, desc)
      } else {
        Reflect.deleteProperty(globalThis, key)
      }
    }
    savedGlobals.clear()
    vi.restoreAllMocks()
    vi.resetModules()
  })

  test('initializes pyodide with version-synced jsDelivr CDN URL and bridges JS module calls', async () => {
    vi.resetModules()

    const posted: Array<Record<string, unknown>> = []
    let registeredModule: Record<string, (...args: unknown[]) => Promise<unknown>> = {}
    const writeFile = vi.fn()
    const unregisterJsModule = vi.fn()
    const registerJsModule = vi.fn((_name: string, mod: Record<string, (...args: unknown[]) => Promise<unknown>>) => {
      registeredModule = mod
    })
    const pyimport = vi.fn(() => ({
      onStart: async () => {
        const value = await registeredModule.getChatVar('k')
        return `ok:${String(value)}`
      },
    }))
    const mockLoadPyodide = vi.fn(async () => ({
      unregisterJsModule,
      registerJsModule,
      FS: { writeFile },
      pyimport,
    }))

    vi.doMock('pyodide', () => ({
      loadPyodide: mockLoadPyodide,
      version: pyodideVersion,
    }))

    const workerSelf = installWorkerGlobals(
      vi.fn((msg: Record<string, unknown>) => {
        posted.push(msg)
        if (msg.type === 'call') {
          void (workerSelf.onmessage as (event: MessageEvent) => Promise<void>)({
            data: {
              type: 'functionResult',
              callId: msg.callId,
              result: `res:${String((msg.args as unknown[])[0])}`,
            },
          } as MessageEvent)
        }
      }),
    )

    await import('./pyworker')
    const onmessage = workerSelf.onmessage as (event: MessageEvent) => Promise<void>
    expect(typeof onmessage).toBe('function')

    await onmessage({
      data: {
        type: 'init',
        id: 'init-1',
        moduleFunctions: ['getChatVar'],
        code: 'def onStart():\n  pass\n',
      },
    } as MessageEvent)

    expect(mockLoadPyodide).toHaveBeenCalledExactlyOnceWith({
      indexURL: `https://cdn.jsdelivr.net/pyodide/v${pyodideVersion}/full/`,
    })
    expect(unregisterJsModule).toHaveBeenCalledWith('js')
    expect(registerJsModule).toHaveBeenCalledWith(
      'risuai',
      expect.objectContaining({ getChatVar: expect.any(Function) }),
    )
    expect(writeFile).toHaveBeenCalledWith('./cd.py', 'def onStart():\n  pass\n')
    expect(posted).toContainEqual({
      type: 'init',
      id: 'init-1',
      version: pyodideVersion,
    })

    await onmessage({
      data: {
        type: 'python',
        call: 'onStart',
        id: 'py-1',
      },
    } as MessageEvent)

    expect(posted).toContainEqual(
      expect.objectContaining({
        type: 'call',
        function: 'getChatVar',
        args: ['k'],
      }),
    )
    expect(posted).toContainEqual({
      type: 'pythonResult',
      id: 'py-1',
      result: 'ok:res:k',
    })
  })
})
