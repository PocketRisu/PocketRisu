import { describe, expect, test } from 'vitest'
import { runRegex } from './regexWorker'

describe('bounded regular expressions', () => {
    test('supports no-flag lore patterns and named captures', () => {
        expect(runRegex({ operation: 'test', pattern: 'tea', flags: '', input: 'iced tea' })).toBe(true)
        expect(runRegex({ operation: 'replace', pattern: '(?<drink>tea)', flags: 'g', input: 'tea tea', replacement: 'iced $<drink>' }))
            .toBe('iced tea iced tea')
    })

    test('caps match counts and replacement size for ordinary text', () => {
        expect(() => runRegex({ operation: 'replace', pattern: 'a', flags: 'g', input: 'a'.repeat(513), replacement: 'b' }))
            .toThrow('too many matches')
        expect(() => runRegex({ operation: 'test', pattern: 'tea', flags: '', input: 'x'.repeat(131073) }))
            .toThrow('processing limit')
    })
})
