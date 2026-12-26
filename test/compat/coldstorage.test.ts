/**
 * Cold storage compatibility tests.
 *
 * Tests the one-time migration path: upstream backup with cold storage
 * characters → NodeOnly import → characters restored inline.
 */
import { describe, test, expect, afterAll } from 'vitest'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { decodeRisuDat, normalizeBackup } from './helpers/normalize.js'
import { decodeBackup } from './helpers/decode.js'

const servers: ServerHandle[] = []
afterAll(async () => {
  await Promise.allSettled(servers.map(s => s.cleanup()))
})

describe('character cold storage migration', () => {
  test('the current list owns trash state, but a pre-2026.12.241 list may omit all timestamps', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const old = 1700000000000
    const recent = old + 4 * 86400000
    const specs = [
      { key: 'restored', skeleton: { lastInteraction: recent }, expected: undefined },
      { key: 'redeleted', skeleton: { lastInteraction: old, trashTime: recent }, expected: recent },
      { key: 'legacy', skeleton: {}, expected: old },
      { key: 'legacy-trash', skeleton: { trashTime: recent }, expected: recent },
      { key: 'explicit-clear', skeleton: { trashTime: null }, expected: undefined },
    ]
    const seed = createSeedBackup({
      characterCount: 0,
      coldStorageCharacters: specs.map(({ key, skeleton }) => ({
        name: key, coldKey: key, skeleton,
        fullData: { character: {
          name: key, chaId: `cold-char-${key}`, desc: 'body', type: 'character',
          trashTime: old, lastInteraction: old, chats: [{ message: [{ role: 'user', data: 'kept' }] }],
        } },
      })),
    })
    expect((await client.importBackup(seed)).ok).toBe(true)
    for (const target of ['', '?target=upstream']) {
      const response = await client.fetch('/api/backup/export' + target)
      expect(response.status).toBe(200)
      const { raw } = normalizeBackup(Buffer.from(await response.arrayBuffer()))
      const characters = raw.characters as Array<Record<string, unknown>>
      for (const { key, skeleton, expected } of specs) {
        const char = characters.find(c => c.chaId === `cold-char-${key}`)!
        expect(char.desc).toBe('body')
        expect(char.trashTime, key).toBe(expected)
        expect(char.lastInteraction).toBe(skeleton.lastInteraction ?? old)
      }
    }
  })

  test('a mismatched cold character cannot replace the list identity and remains recoverable', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const key = '7a1c3a2e-4444-4c4c-8a8a-000000000004'
    const seed = createSeedBackup({ characterCount: 0, coldStorageCharacters: [{
      name: 'Original', coldKey: key,
      fullData: { character: { chaId: 'different', name: 'Wrong', chats: [] } },
    }] })
    const result = await client.importBackup(seed)
    expect(result.coldStorageFailed).toBe(1)
    const exported = await client.exportBackup()
    const chars = normalizeBackup(exported).raw.characters as Array<Record<string, unknown>>
    expect(chars).toMatchObject([{ chaId: `cold-char-${key}`, name: 'Original', desc: expect.stringContaining(key) }])
    const saved = decodeBackup(exported).find(entry => entry.name.includes(key))
    expect(saved?.data.toString()).toContain('different')
  })

  test('opening cold chats preserves the latest real activity, never the marker or read time', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const old = 1700000000000
    const cases = [
      { key: 'recent-stub', lastDate: old + 100, expected: old + 100 },
      { key: 'legacy-array', lastDate: old - 100, expected: old },
      { key: 'undated', lastDate: undefined, expected: undefined },
    ]
    const seed = createSeedBackup({
      characterCount: 0,
      coldStorageCharacters: [{ name: 'Cold', coldKey: 'parent', fullData: { character: {
        name: 'Cold', chaId: 'cold-char-parent', type: 'character',
        chats: cases.map(({ key, lastDate }) => ({
          id: key, lastDate, message: [{ time: Date.now(), data: '\uEF01COLDSTORAGE\uEF01' + key, role: 'char' }],
        })),
      } } }],
      coldStorageEntries: {
        'recent-stub': { message: [{ role: 'user', data: 'a', time: old }] },
        'legacy-array': [{ role: 'user', data: 'b', time: old }, { role: 'char', data: 'c', time: old - 200 }],
        undated: { message: [{ role: 'user', data: 'd' }] },
      },
    })
    expect((await client.importBackup(seed)).ok).toBe(true)
    for (const [i, { key, expected }] of cases.entries()) {
      const response = await client.fetch('/api/chat-content/cold-char-parent/' + i, { headers: { 'x-chat-id': key } })
      expect(response.status).toBe(200)
      const chat = decodeRisuDat(Buffer.from(await response.arrayBuffer()))
      expect(chat.lastDate, key).toBe(expected)
    }
  })

  test('restores cold storage character from upstream backup', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Build a backup with one normal char + one cold storage char
    const fullCharData = {
      character: {
        name: 'ColdChar',
        chaId: 'cold-char-cs-key-1',
        image: '',
        type: 'character',
        desc: 'A restored character',
        firstMessage: 'Hello from cold storage!',
        chats: [{
          message: [{ role: 'char', data: 'Hello from cold storage!' }],
          note: '', name: 'Chat 1', localLore: [],
        }],
        chatPage: 0,
        firstMsgIndex: -1,
        notes: '', emotionImages: [], bias: [], globalLore: [],
        viewScreen: 'none', sdData: [], utilityBot: false,
        customscript: [], triggerscript: [],
        exampleMessage: '', creatorNotes: '', systemPrompt: '',
        postHistoryInstructions: '', alternateGreetings: [],
        tags: [], creator: '', characterVersion: '',
        personality: '', scenario: '', replaceGlobalNote: '',
        additionalText: '', chatFolders: [],
      },
    }

    const seed = createSeedBackup({
      characterCount: 1,
      coldStorageCharacters: [
        { name: 'ColdChar', coldKey: 'cs-key-1', fullData: fullCharData },
      ],
    })

    const result = await client.importBackup(seed)
    expect(result.ok).toBe(true)
    expect(result.coldStorageFailed ?? 0).toBe(0)

    // Export and verify the cold storage character was restored
    const exportBin = await client.exportBackup()
    const { normalized } = normalizeBackup(exportBin)

    const coldChar = normalized.characters.find(c => c.chaId === 'cold-char-cs-key-1')
    expect(coldChar).toBeDefined()
    expect(coldChar!.name).toBe('ColdChar')
    // Should have the restored chat, not the stub placeholder
    expect(coldChar!.messageCounts[0]).toBeGreaterThan(0)
    expect(coldChar!.firstMessages[0]).toBe('Hello from cold storage!')
  })

  test('promotes failed cold storage character to blank with recovery info', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Build a backup with a cold storage stub but NO corresponding KV entry
    const seed = createSeedBackup({
      characterCount: 1,
      coldStorageCharacters: [
        { name: 'BrokenChar', coldKey: 'missing-key', fullData: null },
      ],
    })

    const result = await client.importBackup(seed)
    expect(result.ok).toBe(true)
    expect(result.coldStorageFailed).toBe(1)

    // Export and verify the character was promoted to blank (not deleted)
    const exportBin = await client.exportBackup()
    const { raw } = normalizeBackup(exportBin)
    const chars = raw.characters as any[]

    const brokenChar = chars.find((c: any) => c.chaId === 'cold-char-missing-key')
    expect(brokenChar).toBeDefined()
    expect(brokenChar.name).toBe('BrokenChar')
    // coldstorage field should be gone
    expect(brokenChar.coldstorage).toBeUndefined()
    // desc should contain recovery key
    expect(brokenChar.desc).toContain('missing-key')
    expect(brokenChar.desc).toContain('Cold storage restore failed')
    // firstMsgIndex should be -1 (safe default)
    expect(brokenChar.firstMsgIndex).toBe(-1)
    // Should have valid structure (not crash-prone stub)
    expect(Array.isArray(brokenChar.globalLore)).toBe(true)
    expect(Array.isArray(brokenChar.bias)).toBe(true)
    expect(Array.isArray(brokenChar.emotionImages)).toBe(true)
  })

  test('cold storage round-trip: import → export preserves cold storage KV entries', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const fullCharData = {
      character: {
        name: 'RoundTripChar',
        chaId: 'cold-char-rt-key',
        image: '', type: 'character',
        desc: 'Round trip test',
        firstMessage: 'RT hello',
        chats: [{ message: [{ role: 'char', data: 'RT hello' }], note: '', name: 'Chat 1', localLore: [] }],
        chatPage: 0, firstMsgIndex: -1,
        notes: '', emotionImages: [], bias: [], globalLore: [],
        viewScreen: 'none', sdData: [], utilityBot: false,
        customscript: [], triggerscript: [],
        exampleMessage: '', creatorNotes: '', systemPrompt: '',
        postHistoryInstructions: '', alternateGreetings: [],
        tags: [], creator: '', characterVersion: '',
        personality: '', scenario: '', replaceGlobalNote: '',
        additionalText: '', chatFolders: [],
      },
    }

    const seed = createSeedBackup({
      characterCount: 0,
      coldStorageCharacters: [
        { name: 'RoundTripChar', coldKey: 'rt-key', fullData: fullCharData },
      ],
    })

    await client.importBackup(seed)

    // Server A export → Server B import → Server B export → compare
    const exportA = await client.exportBackup()

    const srvB = await spawnServer()
    servers.push(srvB)
    const clientB = await createClient(srvB.port, srvB.password)
    await clientB.importBackup(exportA)
    const exportB = await clientB.exportBackup()

    const normA = normalizeBackup(exportA)
    const normB = normalizeBackup(exportB)

    const charA = normA.normalized.characters.find(c => c.chaId === 'cold-char-rt-key')
    const charB = normB.normalized.characters.find(c => c.chaId === 'cold-char-rt-key')
    expect(charA).toBeDefined()
    expect(charB).toBeDefined()
    expect(charA!.name).toBe(charB!.name)
    expect(charA!.firstMessages).toEqual(charB!.firstMessages)
  })
})

describe('plugin storage cold storage migration (upstream cad8595a)', () => {

  const ID_A = '0b6f7a52-5d1e-4c1b-9a2e-3f4d5c6b7a81'
  const ID_B = '1c7e8b63-6e2f-4d2c-8b3f-4e5d6c7b8a92'
  const ID_MISSING = '2d8f9c74-7f30-4e3d-9c40-5f6e7d8c9ba3'

  test('folds _coldplugin values back into pluginCustomStorage', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const memory = { entries: [{ id: 1, text: 'remembered' }], version: 3 }
    const seed = createSeedBackup({
      pluginCustomStorage: {
        _coldplugin: { 'ltm/memory': ID_A, 'ltm/config': ID_B },
        // Inline key written after upstream moved it (an older build, a V2
        // plugin): newer than the cold copy, as upstream v210 rules.
        'ltm/memory': 'written after the move',
        // A key upstream never moved stays as is.
        'other/flag': 'kept',
      },
      coldStorageEntries: {
        [ID_A]: memory,
        [ID_B]: 'config-string',
      },
    })

    const result = await client.importBackup(seed)
    expect(result.ok).toBe(true)

    const { raw } = normalizeBackup(await client.exportBackup())
    expect(raw.pluginCustomStorage).toEqual({
      'ltm/memory': 'written after the move',
      'ltm/config': 'config-string',
      'other/flag': 'kept',
    })
    expect(raw.nodeOnlyPluginStorageRecovery).toEqual([
      expect.objectContaining({ source: 'database', shadowedLegacyKeys: ['ltm/memory'] }),
    ])
  })

  test('records unreadable keys outside the plugin key space instead of dropping them', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const seed = createSeedBackup({
      pluginCustomStorage: {
        _coldplugin: { 'ltm/memory': ID_A, 'ltm/lost': ID_MISSING },
      },
      coldStorageEntries: {
        [ID_A]: 'restored',
      },
    })

    const result = await client.importBackup(seed)
    expect(result.ok).toBe(true)

    const { raw } = normalizeBackup(await client.exportBackup())
    expect(raw.pluginCustomStorage).toEqual({ 'ltm/memory': 'restored' })
    // The breadcrumb travels with the backup, but as a NodeOnly field: kept
    // under _coldplugin it would reach plugins as a key and upstream as a
    // legacy map.
    expect(raw.nodeOnlyPluginStorageRecovery).toEqual([
      expect.objectContaining({ source: 'database', legacyFailed: { 'ltm/lost': ID_MISSING } }),
    ])
  })
})
