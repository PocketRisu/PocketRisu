import { describe, expect, it, vi } from 'vitest'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const {
  COLD_STORAGE_HEADER,
  validTimestamp,
  latestMessageTime,
  isColdStorageChat,
  collectColdStorageKeys,
  resolveChatActivity,
  computeCharacterRecentActivity,
} = require('./characterActivity.cjs')

describe('characterActivity', () => {
  describe('validTimestamp', () => {
    it('returns finite positive numbers as-is', () => {
      expect(validTimestamp(1)).toBe(1)
      expect(validTimestamp(1_700_000_000_000)).toBe(1_700_000_000_000)
    })

    it('normalizes zero, negative, non-finite, and non-number inputs to 0', () => {
      expect(validTimestamp(0)).toBe(0)
      expect(validTimestamp(-100)).toBe(0)
      expect(validTimestamp(Number.NaN)).toBe(0)
      expect(validTimestamp(Number.POSITIVE_INFINITY)).toBe(0)
      expect(validTimestamp(Number.NEGATIVE_INFINITY)).toBe(0)
      expect(validTimestamp(null)).toBe(0)
      expect(validTimestamp(undefined)).toBe(0)
      expect(validTimestamp('1700000000000')).toBe(0)
      expect(validTimestamp({})).toBe(0)
    })
  })

  describe('latestMessageTime', () => {
    it('returns 0 for empty or non-array inputs', () => {
      expect(latestMessageTime([])).toBe(0)
      expect(latestMessageTime(null)).toBe(0)
      expect(latestMessageTime(undefined)).toBe(0)
      expect(latestMessageTime('not-an-array')).toBe(0)
    })

    it('scans every message including out-of-order and invalid timestamps', () => {
      const messages = [
        { role: 'user', data: 'm1', time: 5_000 },
        { role: 'char', data: 'm2', time: 9_500 },
        { role: 'user', data: 'm3', time: 2_000 },
        { role: 'char', data: 'm4' },
        { role: 'user', data: 'm5', time: Number.NaN },
        { role: 'char', data: 'm6', time: -100 },
        { role: 'user', data: 'm7', time: '99999' },
        null,
      ]
      expect(latestMessageTime(messages)).toBe(9_500)
    })
  })

  describe('resolveChatActivity', () => {
    it('returns CHAT_MISSING when fullChat is absent or bodiless', () => {
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: 1000 }, null, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, undefined, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, { id: 'c1', _stub: true }, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, { id: 'c1', lastDate: 5000 }, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
    })

    it('matches mergeChatStubWithFullChat `in` semantics for explicit null/undefined stub lastDate', () => {
      const fullChat = {
        id: 'c1',
        lastDate: 50_000,
        message: [{ role: 'user', data: 'hi', time: 20_000 }],
      }

      // Explicit null on stub clears fullChat.lastDate -> falls back to message time.
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: null }, fullChat, null)).toEqual({
        activity: 20_000,
      })

      // Explicit undefined key on stub also overrides fullChat.lastDate (`in` semantics).
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: undefined }, fullChat, null)).toEqual({
        activity: 20_000,
      })

      // Absent `lastDate` key on stub inherits fullChat.lastDate.
      expect(resolveChatActivity({ id: 'c1', _stub: true }, fullChat, null)).toEqual({
        activity: 50_000,
      })

      // Newer stub lastDate wins over both fullChat.lastDate and messages.
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: 80_000 }, fullChat, null)).toEqual({
        activity: 80_000,
      })
    })

    it('evaluates cold-storage chats read-only for array payload shape and ignores sentinel time', () => {
      const sentinelMsg = Object.freeze({
        role: 'char',
        data: `${COLD_STORAGE_HEADER}cold-key-arr`,
        time: 999_999_999,
      })
      const fullChat = Object.freeze({
        id: 'c-cold-arr',
        lastDate: 10_000,
        message: Object.freeze([sentinelMsg]),
      })
      expect(isColdStorageChat(fullChat)).toBe(true)

      const readColdEntry = vi.fn((key: string, opts?: { migrateLegacy?: boolean }) => {
        expect(key).toBe('cold-key-arr')
        expect(opts).toEqual({ migrateLegacy: false })
        return {
          coldData: [
            { role: 'user', data: 'old', time: 15_000 },
            { role: 'char', data: 'older', time: 12_000 },
          ],
        }
      })

      const res = resolveChatActivity({ id: 'c-cold-arr', _stub: true }, fullChat, readColdEntry)
      expect(res).toEqual({ activity: 15_000 })
      expect(readColdEntry).toHaveBeenCalledTimes(1)
      // Frozen input guarantees zero mutation of fullChat or its message array.
      expect(fullChat.message[0].data).toBe(`${COLD_STORAGE_HEADER}cold-key-arr`)
    })

    it('evaluates cold-storage chats read-only for { message } object payload shape', () => {
      const fullChat = Object.freeze({
        id: 'c-cold-obj',
        lastDate: 30_000,
        message: Object.freeze([{ role: 'char', data: `${COLD_STORAGE_HEADER}cold-key-obj`, time: 999_999 }]),
      })
      const readColdEntry = vi.fn(() => ({
        coldData: {
          message: [
            { role: 'user', data: 'a', time: 10_000 },
            { role: 'char', data: 'b', time: 42_000 },
          ],
          localLore: [],
        },
      }))

      expect(resolveChatActivity({ id: 'c-cold-obj', _stub: true }, fullChat, readColdEntry)).toEqual({
        activity: 42_000,
      })
      expect(readColdEntry).toHaveBeenCalledWith('cold-key-obj', { migrateLegacy: false })
    })

    it('returns COLD_STORAGE_UNAVAILABLE when cold entry is missing, malformed, or throws', () => {
      const fullChat = {
        id: 'c-cold-bad',
        lastDate: 10_000,
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}missing-key` }],
      }

      expect(resolveChatActivity(fullChat, fullChat, () => null)).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => ({ coldData: {} }))).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => ({ coldData: 'corrupt' }))).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => { throw new Error('corrupt gzip') })).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, null)).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
    })
  })

  describe('computeCharacterRecentActivity', () => {
    it('returns 0 for a character with no chats and no timestamps', () => {
      expect(computeCharacterRecentActivity({ chaId: 'empty', chats: [] }, () => null, null)).toEqual({
        recentActivity: 0,
      })
      expect(computeCharacterRecentActivity({ chaId: 'no-ts', lastInteraction: 0, chats: [{ id: 'c1', message: [{ role: 'user', data: 'hi' }] }] }, (c) => c, null)).toEqual({
        recentActivity: 0,
      })
    })

    it('picks newer chat message timestamp when lastInteraction is stale', () => {
      const sixtyDaysAgo = 1_700_000_000_000
      const yesterday = sixtyDaysAgo + 59 * 86_400_000
      const character = {
        chaId: 'stale-interaction',
        lastInteraction: sixtyDaysAgo,
        chats: [
          { id: 'c1', _stub: true },
          { id: 'c2', _stub: true, lastDate: sixtyDaysAgo + 1000 },
        ],
      }
      const chatMap = new Map<string, any>([
        ['c1', { id: 'c1', message: [{ role: 'user', data: 'older', time: sixtyDaysAgo + 500 }] }],
        ['c2', { id: 'c2', message: [{ role: 'char', data: 'recent', time: yesterday }] }],
      ])

      const res = computeCharacterRecentActivity(character, (stub) => chatMap.get(stub.id), null)
      expect(res).toEqual({ recentActivity: yesterday })
    })

    it('fails closed if any listed chat is missing or cold storage is unavailable', () => {
      const character = {
        chaId: 'partial-loss',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', _stub: true },
          { id: 'gone', _stub: true },
        ],
      }
      const chatMap = new Map<string, any>([
        ['ok', { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] }],
      ])

      expect(computeCharacterRecentActivity(character, (stub) => chatMap.get(stub.id) ?? null, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const coldChar = {
        chaId: 'cold-loss',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] },
          { id: 'cold', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}lost-key` }] },
        ],
      }
      expect(computeCharacterRecentActivity(coldChar, (c) => c, () => null)).toEqual({
        recentActivity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
    })

    it('fails closed with CHAT_MISSING on null, undefined, or non-object chat slots', () => {
      const withNull = {
        chaId: 'null-slot',
        lastInteraction: 50_000,
        chats: [null],
      }
      expect(computeCharacterRecentActivity(withNull, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const withMixed = {
        chaId: 'mixed-slot',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] },
          undefined,
        ],
      }
      expect(computeCharacterRecentActivity(withMixed, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const withPrimitive = {
        chaId: 'primitive-slot',
        lastInteraction: 50_000,
        chats: ['corrupt-chat'],
      }
      expect(computeCharacterRecentActivity(withPrimitive, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })
    })
  })

  describe('collectColdStorageKeys', () => {
    it('extracts unique non-empty cold-storage sentinel keys in order and ignores non-sentinel chats', () => {
      const character = {
        chaId: 'cold-collector',
        chats: [
          { id: 'normal', message: [{ role: 'user', data: 'hello' }] },
          { id: 'cold-1', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-alpha` }] },
          null,
          { id: 'cold-dup', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-alpha` }] },
          { id: 'cold-empty', message: [{ role: 'char', data: COLD_STORAGE_HEADER }] },
          { id: 'cold-2', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-beta` }] },
        ],
      }
      expect(collectColdStorageKeys(character)).toEqual(['key-alpha', 'key-beta'])
      expect(collectColdStorageKeys({ chaId: 'no-chats' })).toEqual([])
      expect(collectColdStorageKeys(null)).toEqual([])
    })
  })
})
