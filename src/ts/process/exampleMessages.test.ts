import { describe, expect, test, vi } from 'vitest'

vi.mock('./scripts', () => ({
    risuChatParser: (text: string) => text,
}))

const { exampleMessage } = await import('./exampleMessages')

describe('exampleMessage', () => {
    test('preserves colons and CBS syntax (::) inside example dialogue lines', () => {
        const char = {
            name: 'Alice',
            exampleMessage: [
                '<START>',
                '{{user}}: Check time: 10:30:00 and {{getvar::status}}',
                '{{char}}: Ratio is 16:9, note: {{getvar::mood}}',
            ].join('\n'),
        } as any

        const result = exampleMessage(char, 'User')
        expect(result).toEqual([
            { role: 'system', content: '[Start a new chat]', memo: 'NewChatExample', name: undefined },
            { role: 'user', content: 'Check time: 10:30:00 and {{getvar::status}}', name: 'example_user', memo: undefined },
            { role: 'assistant', content: 'Ratio is 16:9, note: {{getvar::mood}}', name: 'example_assistant', memo: undefined },
        ])
    })

    test('matches mixed-case character names as assistant turns', () => {
        const char = {
            name: 'Alice',
            exampleMessage: [
                '{{user}}: Hi!',
                'Alice: Hello: welcome back!',
            ].join('\n'),
        } as any

        const result = exampleMessage(char, 'User')
        expect(result).toEqual([
            { role: 'user', content: 'Hi!', name: 'example_user', memo: undefined },
            { role: 'assistant', content: 'Hello: welcome back!', name: 'example_assistant', memo: undefined },
        ])
    })

    test('returns empty array when exampleMessage is undefined or empty', () => {
        expect(exampleMessage({ name: 'Alice', exampleMessage: '' } as any, 'User')).toEqual([])
        expect(exampleMessage({ name: 'Alice', exampleMessage: undefined } as any, 'User')).toEqual([])
    })
})
