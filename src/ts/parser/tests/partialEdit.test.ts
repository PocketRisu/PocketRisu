import { describe, expect, test } from 'vitest'
import { findAllOriginalRangesFromText, replaceRange } from '../partialEdit'

describe('partialEdit range mapping regressions', () => {
    test('returns empty array instead of end: NaN when plainText normalizes to empty string', () => {
        const original = 'Hello world!'
        expect(findAllOriginalRangesFromText(original, '   ')).toEqual([])
        expect(findAllOriginalRangesFromText(original, '\u200B\uFEFF')).toEqual([])
    })

    test('maps horizontal ellipsis (…) without eating the character immediately following it', () => {
        const original = 'Wait…! Are you sure?'
        const ranges = findAllOriginalRangesFromText(original, 'Wait...')
        expect(ranges).toHaveLength(1)
        expect(original.slice(ranges[0].start, ranges[0].end)).toBe('Wait…')
        expect(replaceRange(original, ranges[0], 'Hold on')).toBe('Hold on! Are you sure?')
    })
})
