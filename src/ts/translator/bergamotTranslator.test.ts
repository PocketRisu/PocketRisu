import { afterEach, expect, it, vi } from 'vitest'

type ModelFiles = Record<string, { name?: string, 'gemm-precision'?: string }>
type Backing = {
    registry: Promise<{ from: string, to: string, files: ModelFiles }[]>
    fetch(url: string, checksum: string, options?: { signal: AbortSignal }): Promise<ArrayBuffer>
}
const translate = vi.fn()
const dispose = vi.fn(async () => {})
const instances: Backing[] = []
vi.mock('@browsermt/bergamot-translator', () => ({
    TranslatorBacking: class {
        registryUrl: string
        constructor(options: { registryUrl: string }) {
            this.registryUrl = options.registryUrl
            Object.assign(this, { registry: this.loadModelRegistery() })
        }
        loadModelRegistery() { throw new Error('missing registry loader') }
    },
    LatencyOptimisedTranslator: class {
        constructor(_: unknown, private backing: Backing) { instances.push(backing) }
        async translate(args: unknown) {
            await this.backing.registry
            return translate(args)
        }
        delete = dispose
    },
}))

function record(version: string, fileType: string, suffix: string, toLang = 'ko') {
    const filename = version + '.' + suffix
    return {
        version, fileType, fromLang: 'en', toLang, last_modified: 10,
        attachment: { location: 'models/' + filename, filename, size: 16, hash: 'test' },
    }
}
const files = (version: string, suffix = 'intgemm8.bin', language = 'ko') => [
    record(version, 'model', suffix, language),
    record(version, 'lex', 'lex', language),
    record(version, 'vocab', 'vocab', language),
]

afterEach(() => {
    vi.resetModules()
    vi.unstubAllGlobals()
    vi.clearAllMocks()
    instances.length = 0
})

it('chooses the newest complete release per pair and only overrides precision for intgemm8', async () => {
    const { bergamotTranslate } = await import('./bergamotTranslator')
    const data = [
        ...files('9'), ...files('10'), ...files('12', 'unsupported.bin'),
        record('11', 'model', 'intgemm8.bin'),
        ...files('4', 'intgemm.alphas.bin', 'zh-Hans'),
    ]
    const request = vi.fn(async () => Response.json({ data }))
    vi.stubGlobal('fetch', request)
    translate.mockResolvedValueOnce({ target: { text: 'hello' } })
    expect(await bergamotTranslate('hi', 'zh-CN', 'zh-TW', true)).toBe('hello')
    expect(translate).toHaveBeenCalledWith({ from: 'zh-Hans', to: 'zh-Hant', html: true, text: 'hi' })
    const registry = await instances[0].registry
    expect(registry).toHaveLength(2)
    const korean = registry.find(m => m.to === 'ko')!.files
    expect(korean.model.name).toMatch(/models\/10\.intgemm8\.bin$/)
    expect(korean.config['gemm-precision']).toBe('int8shiftAll')
    expect(registry.find(m => m.to === 'zh-Hans')!.files.config).toBeUndefined()
})

it('reinitializes the queue after an error and propagates failed downloads without caching them', async () => {
    const { bergamotTranslate } = await import('./bergamotTranslator')
    const request = vi.fn()
        .mockResolvedValueOnce(new Response('', { status: 503 }))
        .mockResolvedValueOnce(Response.json({ data: files('1') }))
        .mockResolvedValueOnce(new Response('', { status: 404 }))
        .mockResolvedValueOnce(new Response('ok'))
    vi.stubGlobal('fetch', request)
    vi.stubGlobal('indexedDB', undefined)
    translate.mockResolvedValueOnce({ target: { text: 'recovered' } })
    const first = bergamotTranslate('abc', 'en', 'ko', null)
    const second = bergamotTranslate('abc', 'en', 'ko', null)
    await expect(first).rejects.toThrow('503')
    await expect(second).resolves.toBe('recovered')
    expect(dispose).toHaveBeenCalledOnce()
    const signal = new AbortController().signal
    const url = 'https://example.invalid/test'
    await expect(instances[1].fetch(url, 'hash', { signal })).rejects.toThrow('404')
    expect(request).toHaveBeenLastCalledWith(url, { credentials: 'omit', signal })
    expect(new TextDecoder().decode(await instances[1].fetch(url, 'hash'))).toEqual('ok')
})
