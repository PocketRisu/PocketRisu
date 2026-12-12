import { describe, expect, test } from 'vitest'
import { cardDownloadName } from './cardExport'

describe('card download suggestions', () => {
    test.each([['png', 'png'], ['charx', 'charx'], ['charxJpeg', 'jpeg']] as const)('%s keeps localized names and its own extension', (type, extension) => {
        expect(cardDownloadName('  ../테스트: "猫" 🐈?*|\\ ', type)).toEqual({ base: '테스트 猫 🐈', extension })
    })
    test('empty and reserved filenames are usable', () => {
        expect(cardDownloadName(' .:*?<>\n', 'png').base).toBe('Image File')
        expect(cardDownloadName(' ', 'charx').base).toBe('CharX File')
        expect(cardDownloadName('con', 'png').base).toBe('_con')
    })
    test('does not cut through a multibyte code point', () => {
        const { base } = cardDownloadName('한' + '🐈'.repeat(100), 'charxJpeg')
        expect(base).toBe('한' + '🐈'.repeat(59))
    })
})
