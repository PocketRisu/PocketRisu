/**
 * The inlay reference scan behind the gallery's "Not in Messages" filter
 * counts every place a chat keeps an inlay token: message text, the other
 * swipes and chat script variables (image-generation triggers). Before, an
 * image kept only in another swipe or a trigger variable was offered for
 * deletion. Archive index rows counted by the old scanner are counted again
 * from their payload. An archive row written while a cold-storage chat body
 * was unavailable stays retryable: its incomplete index is never trusted as
 * complete and is recounted once the body returns.
 */
import { afterAll, describe, expect, test } from 'vitest'
import Database from 'better-sqlite3'
import { cp } from 'node:fs/promises'
import path from 'node:path'
import { Packr } from 'msgpackr'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { encodeBackup } from './helpers/encode.js'

const utils = require('../../server/node/utils.cjs') as typeof import('../../server/node/utils.cjs')

const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const packr = new Packr({ useRecords: false })
const encodeDb = (data: unknown) => Buffer.concat([MAGIC_RAW, packr.encode(data)])
const DB_KEY_HEX = Buffer.from('database/database.bin', 'utf-8').toString('hex')

function chat(id: string, tag: string) {
  return {
    id, name: id, lastDate: 1, localLore: [], note: '',
    scriptstate: { $img: `{{inlay::${tag}-var}}`, $count: 3 },
    message: [
      { role: 'user', data: 'hi' },
      {
        role: 'char', data: `shown {{inlay::${tag}-data}}`,
        swipes: [`older {{inlay::${tag}-swipe}}`, `shown {{inlay::${tag}-data}}`], swipeId: 1,
      },
    ],
  }
}

function buildBackup(): Buffer {
  const character = (chaId: string, tag: string) => ({
    chaId, type: 'character', name: chaId, desc: '', firstMessage: 'hi', image: '',
    chats: [chat(`${chaId}-chat`, tag)], chatPage: 0, lastInteraction: 1,
  })
  const database = {
    characters: [character('arch', 'a'), character('live', 'l')],
    characterOrder: ['arch', 'live'],
    apiType: 'openai', mainPrompt: '', jailbreak: '', globalNote: '',
    temperature: 80, maxContext: 4000, maxResponse: 300, frequencyPenalty: 70, PresensePenalty: 70,
    personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
    botPresets: [], botPresetsId: 0, moduleIntergration: [], selectedCharacter: 0,
  }
  return encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }])
}

const servers: ServerHandle[] = []
afterAll(async () => {
  await Promise.allSettled(servers.map((s) => s.cleanup()))
})

async function scan(client: RisuClient) {
  const res = await client.fetch('/api/inlays/references')
  if (res.status !== 200) {
    const text = await res.text()
    throw new Error(`scan failed (${res.status}): ${text}`)
  }
  return await res.json() as { refCounts: Record<string, number>, sources: { archived: number } }
}

async function stop(server: ServerHandle) {
  const stopped = new Promise((resolve) => server.child.once('exit', resolve))
  server.child.kill('SIGTERM')
  await stopped
}

function archiveMetaRow(saveDir: string, chaId = 'arch') {
  const sqlite = new Database(path.join(saveDir, 'risuai.db'))
  try {
    const row = sqlite.prepare(`SELECT key, value FROM kv WHERE key LIKE 'archive-meta/${chaId}/%'`).get() as { key: string, value: Buffer }
    return { key: row.key, meta: JSON.parse(Buffer.from(row.value).toString('utf-8')) }
  } finally {
    sqlite.close()
  }
}

describe('inlay references', () => {
  let first: ServerHandle
  let client: RisuClient

  test('count the other swipes and script variables of a chat', async () => {
    first = await spawnServer()
    servers.push(first)
    client = await createClient(first.port, first.password)
    expect((await client.importBackup(buildBackup())).ok).toBe(true)

    const { refCounts } = await scan(client)
    for (const id of ['l-data', 'l-swipe', 'l-var']) expect(refCounts[id]).toBeGreaterThan(0)
  })

  test('an archive row counted by the old scanner is counted again', async () => {
    const archived = await client.fetch('/api/characters/arch/archive', { method: 'POST' })
    expect(archived.status).toBe(200)
    const { stub } = await archived.json() as any
    // Move it to the stub list like the client does, so its chats leave the
    // live store and only the archive row can vouch for them.
    const read = await client.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
    const db = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await read.arrayBuffer()))) as any
    const patched = await client.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_KEY_HEX },
      body: JSON.stringify({
        patch: [
          { op: 'remove', path: `/characters/${db.characters.findIndex((c: any) => c.chaId === 'arch')}` },
          { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
        ],
        expectedHash: utils.calculateHash(db).toString(16),
      }),
    })
    expect(patched.status).toBe(200)
    await stop(first)

    // A row written now counts them; make it look like one written before.
    const firstSave = path.join(first.cwd, 'save')
    const { key, meta } = archiveMetaRow(firstSave)
    for (const id of ['a-data', 'a-swipe', 'a-var']) expect(meta.inlayRefs[id]).toBeGreaterThan(0)
    delete meta.inlayRefsVersion
    meta.inlayRefs = { 'a-data': 1 }
    const sqlite = new Database(path.join(firstSave, 'risuai.db'))
    sqlite.prepare('UPDATE kv SET value = ? WHERE key = ?').run(Buffer.from(JSON.stringify(meta), 'utf-8'), key)
    sqlite.close()

    const second = await spawnServer({ seedSave: (saveDir) => cp(firstSave, saveDir, { recursive: true }) })
    servers.push(second)
    const after = await createClient(second.port, second.password)
    const result = await scan(after)
    expect(result.sources.archived).toBe(1)
    for (const id of ['a-data', 'a-swipe', 'a-var']) expect(result.refCounts[id]).toBeGreaterThan(0)
    await stop(second)

    // Stored, so the next scan does not decode the payload again.
    const updated = archiveMetaRow(path.join(second.cwd, 'save')).meta
    expect(updated.inlayRefsVersion).toBe(3)
    expect(updated.inlayRefs['a-swipe']).toBeGreaterThan(0)
    expect(updated.chatIds).toEqual(meta.chatIds)
  })

  test('counts inlay tokens inside unopened cold-storage chats', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const c = await createClient(srv.port, srv.password)
    const coldKey = 'cold-inlay-test-key'
    const database = {
      characters: [{
        chaId: 'cold-char', type: 'character', name: 'cold-char', desc: '', firstMessage: 'hi', image: '',
        chats: [{
          id: 'cold-chat', name: 'cold-chat', lastDate: 1, localLore: [], note: '',
          message: [{ role: 'char', data: `\uEF01COLDSTORAGE\uEF01${coldKey}` }],
        }],
        chatPage: 0, lastInteraction: 1,
      }],
      characterOrder: ['cold-char'],
      apiType: 'openai', mainPrompt: '', jailbreak: '', globalNote: '',
      temperature: 80, maxContext: 4000, maxResponse: 300, frequencyPenalty: 70, PresensePenalty: 70,
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [], botPresetsId: 0, moduleIntergration: [], selectedCharacter: 0,
    }
    const coldPayload = Buffer.from(JSON.stringify({
      message: [{
        role: 'char',
        data: 'hello {{inlay::cold-data}}',
        swipes: ['alt {{inlay::cold-swipe}}'],
      }],
      scriptstate: { $img: '{{inlay::cold-var}}' },
    }), 'utf-8')
    const backup = encodeBackup([
      { name: `coldstorage/${coldKey}`, data: coldPayload },
      { name: 'database.risudat', data: encodeDb(database) },
    ])
    expect((await c.importBackup(backup)).ok).toBe(true)

    const { refCounts } = await scan(c)
    for (const id of ['cold-data', 'cold-swipe', 'cold-var']) {
      expect(refCounts[id]).toBeGreaterThan(0)
    }
  })
})

describe('archive scanned while its cold-storage body was unavailable', () => {
  test('stays retryable and recounts the inlay references once the body is restored', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const c = await createClient(srv.port, srv.password)
    const coldKey = 'cold-arch-key'
    const database = {
      characters: [{
        chaId: 'cold-arch', type: 'character', name: 'cold-arch', desc: '', firstMessage: 'hi', image: '',
        chats: [{
          id: 'cold-chat', name: 'cold-chat', lastDate: 1, localLore: [], note: '',
          message: [{ role: 'char', data: `\uEF01COLDSTORAGE\uEF01${coldKey}` }],
        }],
        chatPage: 0, lastInteraction: 1,
      }],
      characterOrder: ['cold-arch'],
      apiType: 'openai', mainPrompt: '', jailbreak: '', globalNote: '',
      temperature: 80, maxContext: 4000, maxResponse: 300, frequencyPenalty: 70, PresensePenalty: 70,
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [], botPresetsId: 0, moduleIntergration: [], selectedCharacter: 0,
    }
    // No coldstorage/<key> entry: the chat body is unavailable at archive time.
    expect((await c.importBackup(encodeBackup([
      { name: 'database.risudat', data: encodeDb(database) },
    ]))).ok).toBe(true)

    const archived = await c.fetch('/api/characters/cold-arch/archive', { method: 'POST' })
    expect(archived.status).toBe(200)
    const { stub } = await archived.json() as any
    // Move it to the stub list like the client does, so only the archive row
    // can vouch for the character's chats.
    const read = await c.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
    const db = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await read.arrayBuffer()))) as any
    const patched = await c.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_KEY_HEX },
      body: JSON.stringify({
        patch: [
          { op: 'remove', path: `/characters/${db.characters.findIndex((ch: any) => ch.chaId === 'cold-arch')}` },
          { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
        ],
        expectedHash: utils.calculateHash(db).toString(16),
      }),
    })
    expect(patched.status).toBe(200)
    // The patch persist is debounced (SAVE_INTERVAL); a /api/read flushes it
    // so the stop + restart below copies the stubbed database from disk.
    // (SIGTERM on Windows hard-kills the child, so the shutdown flush never
    // runs and the debounce must be forced before the copy.)
    await c.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
    await stop(srv)

    // The incomplete scan must NOT mark its (empty) counts as a complete
    // version-3 index: the row stays below the trusted version.
    const firstSave = path.join(srv.cwd, 'save')
    const { meta } = archiveMetaRow(firstSave, 'cold-arch')
    expect(meta.inlayRefsVersion).not.toBe(3)
    expect(Object.keys(meta.inlayRefs)).toHaveLength(0)

    const second = await spawnServer({ seedSave: (saveDir) => cp(firstSave, saveDir, { recursive: true }) })
    servers.push(second)
    const after = await createClient(second.port, second.password)

    // Body still unavailable: the scan stays 200 with no references, and the
    // incomplete index is not upgraded — it must remain retryable.
    const during = await scan(after)
    expect(during.sources.archived).toBe(1)
    expect(during.refCounts['cold-data']).toBeUndefined()
    expect(archiveMetaRow(path.join(second.cwd, 'save'), 'cold-arch').meta.inlayRefsVersion).not.toBe(3)

    // Restore the cold body and rescan: the references come back.
    const sqlite = new Database(path.join(second.cwd, 'save', 'risuai.db'))
    sqlite.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
      `coldstorage/${coldKey}`,
      Buffer.from(JSON.stringify({
        message: [{ role: 'char', data: 'hello {{inlay::cold-data}}', swipes: ['alt {{inlay::cold-swipe}}'] }],
        scriptstate: { $img: '{{inlay::cold-var}}' },
      }), 'utf-8'),
      Date.now(),
    )
    sqlite.close()

    const result = await scan(after)
    for (const id of ['cold-data', 'cold-swipe', 'cold-var']) {
      expect(result.refCounts[id]).toBeGreaterThan(0)
    }
    // Stored, so the next scan does not decode the payload again.
    const updated = archiveMetaRow(path.join(second.cwd, 'save'), 'cold-arch').meta
    expect(updated.inlayRefsVersion).toBe(3)
    expect(updated.inlayRefs['cold-swipe']).toBeGreaterThan(0)
    await stop(second)
  })
})
