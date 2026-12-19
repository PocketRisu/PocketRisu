import { describe, expect, test, vi } from 'vitest'

vi.mock('../parser/chatVar.svelte', () => ({
    getChatVar: () => '',
    getGlobalChatVar: () => '',
}))

const { calcString } = await import('./infunctions')

describe('calcString numeric zero representations', () => {
    test('handles 0.0, 0.00, 00, and -0 without dropping operands or producing NaN', () => {
        expect(calcString('5 + 0.0')).toBe(5)
        expect(calcString('0.0 + 5')).toBe(5)
        expect(calcString('0.00 * 10')).toBe(0)
        expect(calcString('0.0 == 0')).toBe(1)
        expect(calcString('-0 + 3')).toBe(3)
        expect(calcString('00 + 7')).toBe(7)
    })
})
