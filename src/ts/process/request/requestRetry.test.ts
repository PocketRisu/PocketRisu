import { requestChatData } from './request'
import { expect, test, vi } from 'vitest'

const { send, before, after, trigger } = vi.hoisted(() => ({
    send: vi.fn(),
    before: vi.fn((messages: { role: string; content: string }[]) => {
        messages[0].content += 'B'
        return messages
    }),
    after: vi.fn((text: string) => `${text}-AFTER`),
    trigger: vi.fn((_char, _mode, args) => {
        const messages = JSON.parse(args.displayData)
        messages[0].content += 'T'
        return { displayData: JSON.stringify(messages) }
    }),
}))
vi.mock('../../storage/database.svelte', () => ({
    getDatabase: () => ({ requestRetrys: 1, aiModel: 'gpt-4o' }),
    getCurrentCharacter: () => ({}),
    getCurrentChat: () => ({}),
}))
vi.mock('../../plugins/plugins.svelte', () => ({
    pluginV2: { replacerbeforeRequest: new Set([before]), replacerafterRequest: new Set() },
}))
vi.mock('../triggers', () => ({ runTrigger: trigger }))
vi.mock('../../parser/parser.svelte', () => ({
    risuChatParser: vi.fn(),
    risuUnescape: (s: string) => s,
    risuEscape: (s: string) => s.replace(/[{}()]/g, ch => ({ '{': '\uE9B8', '}': '\uE9B9', '(': '\uE9BA', ')': '\uE9BB' }[ch] ?? ch)),
}))
vi.mock('./openAI/requests', () => ({ requestOpenAI: send }))
vi.mock('../../model/modellist', async () => {
    const types = await import('../../model/types')
    return { ...types, getModelInfo: (id: string) => ({ id, flags: [], format: types.LLMFormat.OpenAICompatible }) }
})

test('each attempt applies request hooks to the original messages once', async () => {
    send.mockResolvedValueOnce({ type: 'fail', result: 'retry' }).mockResolvedValueOnce({ type: 'success', result: 'ok' })
    const messages = [{ role: 'user' as const, content: 'A' }]
    const response = await requestChatData({ formated: messages, bias: {}, tools: [] }, 'model')
    expect(response.type).toBe('success')
    expect(send.mock.calls.map(([arg]) => arg.formated[0].content)).toEqual(['ABT', 'ABT'])
    expect(messages[0].content).toBe('A')
})
test('previewBody skips risuEscape and afterRequest replacers', async () => {
    const { pluginV2 } = await import('../../plugins/plugins.svelte')
    pluginV2.replacerafterRequest.add(after)
    const previewJson = JSON.stringify({ url: 'https://api.example.com', body: { ok: true } })
    send.mockResolvedValueOnce({ type: 'success', result: previewJson })
    try {
        const response = await requestChatData(
            { formated: [{ role: 'user' as const, content: 'hi' }], bias: {}, tools: [], previewBody: true, escape: true },
            'model',
        )
        expect(response.type).toBe('success')
        expect(typeof response.result).toBe('string')
        expect(response.result).toBe(previewJson)
        expect(JSON.parse(response.result as string)).toEqual({ url: 'https://api.example.com', body: { ok: true } })
        expect(after).not.toHaveBeenCalled()
    } finally {
        pluginV2.replacerafterRequest.delete(after)
    }
})
