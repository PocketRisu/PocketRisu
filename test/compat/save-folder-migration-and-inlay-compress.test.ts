/**
 * Regression tests for:
 * 1. /api/migrate/save-folder/upload streaming zip decompression cap:
 *    a valid DEFLATE zip whose header originalSize is spoofed to 0 must be
 *    rejected with HTTP 413 based on actual decompressed bytes without
 *    decompressing the entire archive past the cap.
 * 2. /api/inlays/compress mid-loop import cancellation SSE payload:
 *    must emit `{ type: 'error', message: ... }` (not `error`) to match
 *    InlayCompressButton.svelte.
 * 3. /api/migrate/save-folder import rollback (maintainer item 1): an EBUSY
 *    on removing the old inlay directory after the SQL commit must roll back
 *    BOTH the database and the old inlay assets; a retry must succeed.
 * 4. Backup import size policies (maintainer item 3): /api/backup/import/prepare
 *    is a streamed-.bin preflight and must accept 536870913 bytes while the
 *    ZIP expansion limit stays enforced separately.
 * 5. Duplicate normalized database keys (maintainer item 4): two ZIP entries
 *    (or two save-folder hex files) decoding to the same key must be rejected
 *    before any write.
 */
import { afterAll, describe, expect, test } from 'vitest'
import { existsSync } from 'node:fs'
import { mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'
import { createServer as createNetServer } from 'node:net'
import http from 'node:http'
import path from 'node:path'
import zlib from 'node:zlib'
import * as fflate from 'fflate'
import { Packr } from 'msgpackr'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { encodeBackup } from './helpers/encode.js'

const utils = require('../../server/node/utils.cjs') as typeof import('../../server/node/utils.cjs')

const PRELOAD_PATH = path.resolve(import.meta.dirname, 'helpers', 'inlay-compress-and-unzip-preload.cjs')
const EBUSY_PRELOAD_PATH = path.resolve(import.meta.dirname, 'helpers', 'fail-inlay-swap-ebusy-preload.cjs')
const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const packr = new Packr({ useRecords: false })
const encodeDb = (data: unknown) => Buffer.concat([MAGIC_RAW, packr.encode(data)])
const DB_KEY_HEX = Buffer.from('database/database.bin', 'utf-8').toString('hex')
const CONFIG_KEY_HEX = Buffer.from('config/theme.json', 'utf-8').toString('hex')

function dbWithCharacters(chars: Array<{ chaId: string, tag: string }>): Buffer {
  return encodeDb({
    characters: chars.map((c) => ({
      chaId: c.chaId, type: 'character', name: c.chaId, desc: '', firstMessage: 'hi', image: '',
      chats: [{
        id: `${c.chaId}-chat`, name: 'c', lastDate: 1, localLore: [], note: '', scriptstate: {},
        message: [{ role: 'char', data: c.tag }],
      }],
      chatPage: 0, lastInteraction: 1,
    })),
    characterOrder: chars.map((c) => c.chaId),
    apiType: 'openai', mainPrompt: '', jailbreak: '', globalNote: '',
    temperature: 80, maxContext: 4000, maxResponse: 300, frequencyPenalty: 70, PresensePenalty: 70,
    personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
    botPresets: [], botPresetsId: 0, moduleIntergration: [], selectedCharacter: 0,
  })
}

function inlayRecord(name: string, bytes: string): Buffer {
  return Buffer.from(JSON.stringify({
    type: 'image', ext: 'png', name,
    data: `data:image/png;base64,${Buffer.from(bytes).toString('base64')}`,
  }))
}

async function readDbChaIds(client: RisuClient): Promise<string[]> {
  const read = await client.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
  expect(read.status).toBe(200)
  const db = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await read.arrayBuffer()))) as any
  return db.characters.map((c: any) => c.chaId)
}

const servers: ServerHandle[] = []
afterAll(async () => {
  await Promise.allSettled(servers.map((s) => s.cleanup()))
})

function buildMinimalDbBuffer(): Buffer {
  return encodeDb({
    characters: [],
    characterOrder: [],
    apiType: 'openai',
    mainPrompt: '',
    jailbreak: '',
    globalNote: '',
    temperature: 80,
    maxContext: 4000,
    maxResponse: 300,
    frequencyPenalty: 70,
    PresensePenalty: 70,
    personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
    botPresets: [],
    botPresetsId: 0,
    moduleIntergration: [],
    selectedCharacter: 0,
  })
}

/**
 * Spoof the uncompressed size (originalSize) field to `newSize` in every
 * Local File Header (offset +22) and Central Directory File Header (offset +24).
 */
function spoofZipOriginalSize(zipBuf: Buffer, newSize: number): Buffer {
  const out = Buffer.from(zipBuf)
  let pos = 0
  while (pos + 30 <= out.length) {
    const sig = out.readUInt32LE(pos)
    if (sig === 0x04034b50) {
      const compSize = out.readUInt32LE(pos + 18)
      const nameLen = out.readUInt16LE(pos + 26)
      const extraLen = out.readUInt16LE(pos + 28)
      out.writeUInt32LE(newSize, pos + 22)
      pos += 30 + nameLen + extraLen + compSize
    } else if (sig === 0x02014b50) {
      const nameLen = out.readUInt16LE(pos + 28)
      const extraLen = out.readUInt16LE(pos + 30)
      const commentLen = out.readUInt16LE(pos + 32)
      out.writeUInt32LE(newSize, pos + 24)
      pos += 46 + nameLen + extraLen + commentLen
    } else {
      break
    }
  }
  return out
}

/**
 * Build a minimal ZIP buffer containing a single Local File Header with
 * compressedSize/uncompressedSize set to 0xFFFFFFFF (ZIP64 sentinel), bit 3 clear,
 * custom extra bytes, and a trailing 22-byte EOCD record.
 */
function buildMalformedZip64Lfh(extraBytes: Buffer = Buffer.alloc(0)): Buffer {
  const name = Buffer.from(DB_KEY_HEX, 'utf-8')
  const lfh = Buffer.alloc(30 + name.length + extraBytes.length, 0)
  lfh.writeUInt32LE(0x04034b50, 0)
  lfh.writeUInt16LE(45, 4) // version needed (4.5 / ZIP64)
  lfh.writeUInt16LE(0, 6) // flags: bit 3 clear
  lfh.writeUInt16LE(8, 8) // deflate
  lfh.writeUInt32LE(0xFFFFFFFF, 18) // compressedSize sentinel
  lfh.writeUInt32LE(0xFFFFFFFF, 22) // uncompressedSize sentinel
  lfh.writeUInt16LE(name.length, 26)
  lfh.writeUInt16LE(extraBytes.length, 28)
  name.copy(lfh, 30)
  extraBytes.copy(lfh, 30 + name.length)

  const eocd = Buffer.alloc(22, 0)
  eocd.writeUInt32LE(0x06054b50, 0)
  return Buffer.concat([lfh, eocd])
}

/**
 * Build a valid DEFLATE ZIP from pre-compressed chunks (with header originalSize
 * optionally spoofed to `spoofedOriginalSize`) so multi-hundred-MiB zip-bomb
 * payloads can be constructed quickly without compressing gigabytes in tests.
 */
function buildRepeatedDeflateZip(entryNames: string[], rawChunk: Buffer, spoofedOriginalSize?: number): Buffer {
  const deflated = zlib.deflateRawSync(rawChunk, { level: 9 })
  const crc = zlib.crc32(rawChunk) >>> 0
  const uncompHeaderSize = spoofedOriginalSize ?? rawChunk.length
  const localParts: Buffer[] = []
  const cdParts: Buffer[] = []
  let offset = 0

  for (const entryName of entryNames) {
    const nameBuf = Buffer.from(entryName, 'utf-8')
    const lfh = Buffer.alloc(30 + nameBuf.length, 0)
    lfh.writeUInt32LE(0x04034b50, 0)
    lfh.writeUInt16LE(20, 4)
    lfh.writeUInt16LE(0, 6)
    lfh.writeUInt16LE(8, 8)
    lfh.writeUInt32LE(crc, 14)
    lfh.writeUInt32LE(deflated.length, 18)
    lfh.writeUInt32LE(uncompHeaderSize, 22)
    lfh.writeUInt16LE(nameBuf.length, 26)
    nameBuf.copy(lfh, 30)
    localParts.push(lfh, deflated)

    const cdfh = Buffer.alloc(46 + nameBuf.length, 0)
    cdfh.writeUInt32LE(0x02014b50, 0)
    cdfh.writeUInt16LE(20, 4)
    cdfh.writeUInt16LE(20, 6)
    cdfh.writeUInt16LE(0, 8)
    cdfh.writeUInt16LE(8, 10)
    cdfh.writeUInt32LE(crc, 16)
    cdfh.writeUInt32LE(deflated.length, 20)
    cdfh.writeUInt32LE(uncompHeaderSize, 24)
    cdfh.writeUInt16LE(nameBuf.length, 28)
    cdfh.writeUInt32LE(offset, 42)
    nameBuf.copy(cdfh, 46)
    cdParts.push(cdfh)

    offset += lfh.length + deflated.length
  }

  const cdBuf = Buffer.concat(cdParts)
  const eocd = Buffer.alloc(22, 0)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(entryNames.length, 8)
  eocd.writeUInt16LE(entryNames.length, 10)
  eocd.writeUInt32LE(cdBuf.length, 12)
  eocd.writeUInt32LE(offset, 16)

  return Buffer.concat([...localParts, cdBuf, eocd])
}

/**
 * Build a valid streaming ZIP using general-purpose bit 3 (data descriptor).
 */
function buildDataDescriptorZip(entryName: string, rawData: Buffer): Buffer {
  const deflated = zlib.deflateRawSync(rawData, { level: 6 })
  const crc = zlib.crc32(rawData) >>> 0
  const nameBuf = Buffer.from(entryName, 'utf-8')

  const lfh = Buffer.alloc(30 + nameBuf.length, 0)
  lfh.writeUInt32LE(0x04034b50, 0)
  lfh.writeUInt16LE(20, 4)
  lfh.writeUInt16LE(0x08, 6) // bit 3 set: data descriptor follows payload
  lfh.writeUInt16LE(8, 8)
  lfh.writeUInt16LE(nameBuf.length, 26)
  nameBuf.copy(lfh, 30)

  const dd = Buffer.alloc(16, 0)
  dd.writeUInt32LE(0x08074b50, 0)
  dd.writeUInt32LE(crc, 4)
  dd.writeUInt32LE(deflated.length, 8)
  dd.writeUInt32LE(rawData.length, 12)

  const cdOffset = lfh.length + deflated.length + dd.length
  const cdfh = Buffer.alloc(46 + nameBuf.length, 0)
  cdfh.writeUInt32LE(0x02014b50, 0)
  cdfh.writeUInt16LE(20, 4)
  cdfh.writeUInt16LE(20, 6)
  cdfh.writeUInt16LE(0x08, 8)
  cdfh.writeUInt16LE(8, 10)
  cdfh.writeUInt32LE(crc, 16)
  cdfh.writeUInt32LE(deflated.length, 20)
  cdfh.writeUInt32LE(rawData.length, 24)
  cdfh.writeUInt16LE(nameBuf.length, 28)
  cdfh.writeUInt32LE(0, 42)
  nameBuf.copy(cdfh, 46)

  const eocd = Buffer.alloc(22, 0)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(1, 8)
  eocd.writeUInt16LE(1, 10)
  eocd.writeUInt32LE(cdfh.length, 12)
  eocd.writeUInt32LE(cdOffset, 16)

  return Buffer.concat([lfh, deflated, dd, cdfh, eocd])
}

async function waitForFile(filePath: string, timeoutMs = 8000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!existsSync(filePath)) {
    if (Date.now() >= deadline) {
      throw new Error(`Timed out waiting for ${filePath}`)
    }
    await new Promise((resolve) => setTimeout(resolve, 20))
  }
}

describe('save-folder upload zip-bomb protection', () => {
  test('rejects a valid DEFLATE zip with header originalSize spoofed to 0 with HTTP 413 without decompressing past the cap', async () => {
    const maxBytes = 65_536
    const srv = await spawnServer({
      env: {
        RISU_BACKUP_IMPORT_MAX_BYTES: String(maxBytes),
        NODE_OPTIONS: `--require ${PRELOAD_PATH}`,
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // 20 MiB of 'A' compresses via DEFLATE to ~20 KB (well under the 64 KiB upload cap),
    // then spoof header originalSize to 0 so header-only checks cannot catch it.
    const rawPayload = Buffer.alloc(20 * 1024 * 1024, 0x41)
    const validZip = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: [new Uint8Array(rawPayload), { level: 9 }],
    }))
    expect(validZip.byteLength).toBeLessThan(maxBytes)
    const spoofedZip = spoofZipOriginalSize(validZip, 0)

    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(spoofedZip),
    })

    expect(res.status).toBe(413)
    const body = await res.json() as { error?: string }
    expect(body.error).toMatch(/exceeds max allowed size/i)

    const trackedPath = path.join(srv.cwd, 'unzip-decompressed-bytes')
    const decompressedBytes = Number(await readFile(trackedPath, 'utf-8'))
    expect(decompressedBytes).toBeGreaterThan(maxBytes)
    // Streaming unzip must stop near the 64 KiB cap rather than decompressing all 20 MiB.
    expect(decompressedBytes).toBeLessThan(1024 * 1024)
  })

  test('rejects header originalSize > maxUnzippedBytes early and preserves valid upload, error handling, and config/ filtering', async () => {
    const maxBytes = 65_536
    const srv = await spawnServer({
      env: {
        RISU_BACKUP_IMPORT_MAX_BYTES: String(maxBytes),
        NODE_OPTIONS: `--require ${PRELOAD_PATH}`,
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const trackedPath = path.join(srv.cwd, 'unzip-decompressed-bytes')

    // 1. Declared header originalSize > maxBytes is rejected early with 0 decompressed bytes.
    const oversizedZip = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: [new Uint8Array(Buffer.alloc(2 * 1024 * 1024, 0x42)), { level: 9 }],
    }))
    const earlyRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(oversizedZip),
    })
    expect(earlyRes.status).toBe(413)
    expect(existsSync(trackedPath)).toBe(false)

    // 2. Non-zip payload returns 400 Invalid or corrupted zip file.
    const corruptRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: Buffer.from('not a valid zip archive'),
    })
    expect(corruptRes.status).toBe(400)
    expect((await corruptRes.json() as { error?: string }).error).toBe('Invalid or corrupted zip file')

    // 3. Valid small zip succeeds and filters out config/ and non-hex entries.
    const validSmallZip = Buffer.from(fflate.zipSync({
      [`save/${DB_KEY_HEX}`]: [new Uint8Array(buildMinimalDbBuffer()), { level: 6 }],
      [`save/${CONFIG_KEY_HEX}`]: [new Uint8Array(Buffer.from('{"theme":"dark"}')), { level: 0 }],
      'README.txt': [new Uint8Array(Buffer.from('ignored non-hex file')), { level: 6 }],
    }))
    const okRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(validSmallZip),
    })
    expect(okRes.status).toBe(200)
    expect(await okRes.json()).toEqual({ ok: true, imported: 1 })
    await rm(trackedPath, { force: true })
  })

  test('rejects malformed ZIP64 LFH (missing/truncated/OOB extra field) with HTTP 400 rapidly without hanging', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // 1. Missing ZIP64 extra field (extraLen = 0) with compressedSize = 0xFFFFFFFF and bit 3 clear.
    const missingExtraZip = buildMalformedZip64Lfh(Buffer.alloc(0))

    // 2. Truncated ZIP64 extra field (headerId = 0x0001, dataSize = 8 < 16 required for comp+uncomp).
    const truncatedExtra = Buffer.alloc(12, 0)
    truncatedExtra.writeUInt16LE(0x0001, 0)
    truncatedExtra.writeUInt16LE(8, 2)
    const truncatedExtraZip = buildMalformedZip64Lfh(truncatedExtra)

    // 3. Out-of-bounds extra sub-field length overflowing extraLen.
    const oobExtra = Buffer.alloc(6, 0)
    oobExtra.writeUInt16LE(0x5455, 0)
    oobExtra.writeUInt16LE(200, 2)
    const oobExtraZip = buildMalformedZip64Lfh(oobExtra)

    // 4. Valid normal ZIP followed by a malformed ZIP64 LFH embedded in trailing comment bytes.
    const validZip = Buffer.from(fflate.zipSync({
      [`save/${DB_KEY_HEX}`]: [new Uint8Array(buildMinimalDbBuffer()), { level: 6 }],
    }))
    const embeddedBadLfh = Buffer.concat([validZip, buildMalformedZip64Lfh(Buffer.alloc(0))])

    for (const payload of [missingExtraZip, truncatedExtraZip, oobExtraZip, embeddedBadLfh]) {
      const started = Date.now()
      const res = await client.fetch('/api/migrate/save-folder/upload', {
        method: 'POST',
        headers: { 'content-type': 'application/zip' },
        body: new Uint8Array(payload),
      })
      const elapsedMs = Date.now() - started
      expect(res.status).toBe(400)
      expect((await res.json() as { error?: string }).error).toBe('Invalid or corrupted zip file')
      expect(elapsedMs).toBeLessThan(1000)
    }

    // 5. Legitimate streaming ZIP with bit 3 (data descriptor) still imports cleanly.
    const streamingZip = buildDataDescriptorZip(`save/${DB_KEY_HEX}`, buildMinimalDbBuffer())
    const ddRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(streamingZip),
    })
    expect(ddRes.status).toBe(200)
    expect(await ddRes.json()).toEqual({ ok: true, imported: 1 })
  })

  test('enforces finite default RISU_BACKUP_IMPORT_MAX_BYTES with sync UnzipInflate and returns HTTP 413 cleanly', async () => {
    // Do NOT pass RISU_BACKUP_IMPORT_MAX_BYTES so the server uses its built-in default (512 MiB).
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // 9 x 64 MiB = 576 MiB > 512 MiB default, compressed to ~580 KiB with spoofed originalSize = 0
    // so sync fflate.UnzipInflate inflates past the default cap and triggers the abort path.
    const raw64MiB = Buffer.alloc(64 * 1024 * 1024, 0)
    const entryNames = Array.from({ length: 9 }, (_, idx) => `pad-${idx}.bin`)
    const bombZip = buildRepeatedDeflateZip(entryNames, raw64MiB, 0)
    expect(bombZip.byteLength).toBeLessThan(2 * 1024 * 1024)

    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(bombZip),
    })
    expect(res.status).toBe(413)
    const body = await res.json() as { error?: string }
    expect(body.error).toMatch(/exceeds max allowed size/i)

    // Verify server remained completely healthy after the 413 abort (no unhandled exception / TypeError).
    const validSmallZip = Buffer.from(fflate.zipSync({
      [`save/${DB_KEY_HEX}`]: [new Uint8Array(buildMinimalDbBuffer()), { level: 6 }],
    }))
    const followUpRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(validSmallZip),
    })
    expect(followUpRes.status).toBe(200)
    expect(await followUpRes.json()).toEqual({ ok: true, imported: 1 })
  })
})

describe('inlays compress SSE error payload', () => {
  test('emits { type: "error", message } (not error) when importInProgress flips mid-loop', async () => {
    const srv = await spawnServer({
      env: {
        NODE_OPTIONS: `--require ${PRELOAD_PATH}`,
      },
      seedSave: async (saveDir) => {
        const inlaysDir = path.join(saveDir, 'inlays')
        await mkdir(inlaysDir, { recursive: true })
        await writeFile(path.join(inlaysDir, '.migrated_to_fs'), '1', 'utf-8')
        // Two PNG entries so iteration 0 can pause while import starts, and iteration 1 observes importInProgress=true.
        await writeFile(path.join(inlaysDir, 'test-inlay-1.png'), Buffer.from('not-a-png-1'))
        await writeFile(path.join(inlaysDir, 'test-inlay-2.png'), Buffer.from('not-a-png-2'))
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Obtain the HttpOnly session cookie required by sessionAuthMiddleware.
    const sessionRes = await client.fetch('/api/session', { method: 'POST' })
    expect(sessionRes.status).toBe(200)
    const setCookie = sessionRes.headers.get('set-cookie') || ''
    const cookiePair = setCookie.split(';')[0]
    expect(cookiePair).toMatch(/^risu-session=/)

    await writeFile(path.join(srv.cwd, 'pause-inlay-compress'), '1', 'utf-8')

    // Start /api/inlays/compress without awaiting its SSE stream completion yet.
    const compressPromise = fetch(`http://127.0.0.1:${srv.port}/api/inlays/compress`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        cookie: cookiePair,
      },
      body: JSON.stringify({ quality: 85 }),
    })

    // Wait until /api/inlays/compress is inside the per-file loop on entry 0.
    await waitForFile(path.join(srv.cwd, 'compress-loop-entered'))

    // Hold importInProgress=true by opening a streaming upload to /api/migrate/save-folder/upload.
    let uploadResponseStatus = 0
    let uploadReqRef: http.ClientRequest | null = null
    const uploadDone = new Promise<void>((resolve) => {
      const uploadReq = http.request({
        hostname: '127.0.0.1',
        port: srv.port,
        path: '/api/migrate/save-folder/upload',
        method: 'POST',
        headers: {
          'content-type': 'application/zip',
          'risu-auth': client.token,
        },
      }, (res) => {
        uploadResponseStatus = res.statusCode ?? 0
        res.resume()
        res.on('end', () => resolve())
      })
      uploadReq.on('error', () => resolve())
      uploadReq.write(Buffer.from('x'))
      uploadReqRef = uploadReq
    })

    // Confirm importInProgress is true before releasing iteration 0 of /api/inlays/compress.
    const probeDeadline = Date.now() + 5000
    let importActive = false
    while (Date.now() < probeDeadline) {
      const probe = await client.fetch('/api/migrate/save-folder/execute', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({}),
      })
      if (probe.status === 409) {
        importActive = true
        break
      }
      await new Promise((r) => setTimeout(r, 20))
    }
    expect(importActive).toBe(true)

    await writeFile(path.join(srv.cwd, 'compress-release'), '1', 'utf-8')

    const compressRes = await compressPromise
    expect(compressRes.status).toBe(200)
    const sseText = await compressRes.text()

    uploadReqRef?.end()
    await uploadDone
    expect(uploadResponseStatus).toBe(400)

    const events = sseText
      .split('\n')
      .filter((line) => line.startsWith('data: '))
      .map((line) => JSON.parse(line.slice(6)) as Record<string, unknown>)

    const errorEvent = events.find((ev) => ev.type === 'error')
    expect(errorEvent).toBeDefined()
    expect(errorEvent?.message).toBe('Compression stopped because an import started')
    expect(errorEvent?.error).toBeUndefined()
  })
})

async function writeKv(client: RisuClient, key: string, data: string): Promise<void> {
  const hexKey = Buffer.from(key, 'utf-8').toString('hex')
  const res = await client.fetch('/api/write', {
    method: 'POST',
    headers: { 'file-path': hexKey, 'content-type': 'application/octet-stream' },
    body: Buffer.from(data, 'utf-8'),
  })
  expect(res.status).toBe(200)
}

async function readKvOrNull(client: RisuClient, key: string): Promise<string | null> {
  const hexKey = Buffer.from(key, 'utf-8').toString('hex')
  const res = await client.fetch('/api/read', { headers: { 'file-path': hexKey } })
  expect(res.status).toBe(200)
  const buf = Buffer.from(await res.arrayBuffer())
  return buf.byteLength === 0 ? null : buf.toString('utf-8')
}

async function readInlayBytes(client: RisuClient, id: string): Promise<string | null> {
  const hexKey = Buffer.from(`inlay/${id}`, 'utf-8').toString('hex')
  const res = await client.fetch('/api/read', { headers: { 'file-path': hexKey } })
  expect(res.status).toBe(200)
  const buf = Buffer.from(await res.arrayBuffer())
  if (buf.byteLength === 0) return null
  const parsed = JSON.parse(buf.toString('utf-8')) as { data?: string }
  if (!parsed.data) return null
  const base64 = parsed.data.split(',')[1] ?? ''
  return Buffer.from(base64, 'base64').toString('utf-8')
}

async function readAssetVersion(client: RisuClient): Promise<string | null> {
  const session = await client.fetch('/api/session', { method: 'POST' })
  expect(session.status).toBe(200)
  return session.headers.get('x-asset-version')
}

describe('save-folder import rolls back database and files on inlay directory EBUSY', () => {
  test('all SQLite KV prefixes and old inlay assets survive an EBUSY old-directory removal, and a retry succeeds', async () => {
    const srv = await spawnServer({
      env: {
        NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}`,
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Baseline .bin import: character "before" plus an inlay kept as a file.
    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    // Seed non-database.bin KV prefixes that applySnapshotToLiveDb does NOT restore.
    await writeKv(client, 'assets/old-asset.png', 'OLD-ASSET-BYTES')
    await writeKv(client, 'coldstorage/old-cold', 'OLD-COLD-BYTES')
    await writeKv(client, 'remotes/old-remote.local.bin', 'OLD-REMOTE-BYTES')
    await writeKv(client, 'drafts/old-draft', 'OLD-DRAFT-BYTES')

    const inlaysDir = path.join(srv.cwd, 'save', 'inlays')
    expect(await readFile(path.join(inlaysDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')

    // The incoming save folder: new database, new non-db KV rows, and one new inlay.
    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
      [Buffer.from('coldstorage/new-cold', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-COLD-BYTES')),
      [Buffer.from('remotes/new-remote.local.bin', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-REMOTE-BYTES')),
      [Buffer.from('drafts/new-draft', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-DRAFT-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    // Simulate EBUSY while the import removes the old inlay directory.
    await writeFile(path.join(srv.cwd, 'fail-inlay-ebusy'), '1', 'utf-8')
    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(res.status).toBe(400)
    expect(((await res.json()) as { error?: string }).error).toMatch(/EBUSY|busy/i)

    // Old inlay assets remain intact; the new ones never landed.
    expect(await readFile(path.join(inlaysDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')
    expect(existsSync(path.join(inlaysDir, 'old-inlay.meta.json'))).toBe(true)
    expect(existsSync(path.join(inlaysDir, '.migrated_to_fs'))).toBe(true)
    expect(existsSync(path.join(inlaysDir, 'fresh.png'))).toBe(false)
    expect((await readdir(path.join(srv.cwd, 'save'))).filter((n) => n.startsWith('inlays_import_'))).toEqual([])

    // ALL SQLite KV rows survive completely untouched with zero leaked rows from the failed import.
    const chaIds = await readDbChaIds(client)
    expect(chaIds).toContain('before')
    expect(chaIds).not.toContain('after')
    expect(await readKvOrNull(client, 'assets/old-asset.png')).toBe('OLD-ASSET-BYTES')
    expect(await readKvOrNull(client, 'coldstorage/old-cold')).toBe('OLD-COLD-BYTES')
    expect(await readKvOrNull(client, 'remotes/old-remote.local.bin')).toBe('OLD-REMOTE-BYTES')
    expect(await readKvOrNull(client, 'drafts/old-draft')).toBe('OLD-DRAFT-BYTES')
    expect(await readKvOrNull(client, 'assets/new-asset.png')).toBeNull()
    expect(await readKvOrNull(client, 'coldstorage/new-cold')).toBeNull()
    expect(await readKvOrNull(client, 'remotes/new-remote.local.bin')).toBeNull()
    expect(await readKvOrNull(client, 'drafts/new-draft')).toBeNull()

    // Retry without the fault: the same payload installs cleanly.
    await rm(path.join(srv.cwd, 'fail-inlay-ebusy'), { force: true })
    const retry = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(retry.status).toBe(200)
    expect(await readFile(path.join(inlaysDir, 'fresh.png'), 'utf-8')).toBe('FRESH-INLAY-BYTES')
    expect(existsSync(path.join(inlaysDir, 'old-inlay.png'))).toBe(false)
    const chaIds2 = await readDbChaIds(client)
    expect(chaIds2).toContain('after')
    expect(chaIds2).not.toContain('before')
    expect(await readKvOrNull(client, 'assets/new-asset.png')).toBe('NEW-ASSET-BYTES')
    expect(await readKvOrNull(client, 'coldstorage/new-cold')).toBe('NEW-COLD-BYTES')
    expect(await readKvOrNull(client, 'remotes/new-remote.local.bin')).toBe('NEW-REMOTE-BYTES')
    expect(await readKvOrNull(client, 'drafts/new-draft')).toBe('NEW-DRAFT-BYTES')
    expect(await readKvOrNull(client, 'assets/old-asset.png')).toBeNull()
    expect(await readKvOrNull(client, 'coldstorage/old-cold')).toBeNull()
    expect(await readKvOrNull(client, 'remotes/old-remote.local.bin')).toBeNull()
    expect(await readKvOrNull(client, 'drafts/old-draft')).toBeNull()
  })

  test('persistent EBUSY fails atomically without partially deleting live inlays or touching SQLite', async () => {
    const srv = await spawnServer({
      env: {
        NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}`,
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    await writeKv(client, 'assets/old-asset.png', 'OLD-ASSET-BYTES')
    await writeKv(client, 'coldstorage/old-cold', 'OLD-COLD-BYTES')
    await writeKv(client, 'remotes/old-remote.local.bin', 'OLD-REMOTE-BYTES')
    await writeKv(client, 'drafts/old-draft', 'OLD-DRAFT-BYTES')

    const inlaysDir = path.join(srv.cwd, 'save', 'inlays')
    await writeFile(path.join(inlaysDir, 'locked.png'), 'LOCKED-BYTES', 'utf-8')
    const versionBefore = await readAssetVersion(client)

    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
      [Buffer.from('coldstorage/new-cold', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-COLD-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    // Persistent EBUSY fails the atomic renameSync inside the SQLite transaction:
    // zero files are deleted, no partial cp/rm runs, and asset version stays unchanged.
    await writeFile(path.join(srv.cwd, 'fail-inlay-ebusy-persistent'), '1', 'utf-8')
    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(res.status).toBe(400)
    expect(((await res.json()) as { error?: string }).error).toMatch(/EBUSY|busy/i)

    expect(existsSync(path.join(srv.cwd, 'partial-delete-occurred'))).toBe(false)
    expect(existsSync(path.join(srv.cwd, 'inlay-cp-restore-called'))).toBe(false)
    expect(await readFile(path.join(inlaysDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')
    expect(await readFile(path.join(inlaysDir, 'locked.png'), 'utf-8')).toBe('LOCKED-BYTES')
    expect(existsSync(path.join(inlaysDir, 'old-inlay.meta.json'))).toBe(true)
    expect(existsSync(path.join(inlaysDir, '.migrated_to_fs'))).toBe(true)
    expect(existsSync(path.join(inlaysDir, 'fresh.png'))).toBe(false)
    expect((await readdir(path.join(srv.cwd, 'save'))).filter((n) => n.startsWith('inlays_import_'))).toEqual([])

    expect(await readDbChaIds(client)).toEqual(['before'])
    expect(await readKvOrNull(client, 'assets/old-asset.png')).toBe('OLD-ASSET-BYTES')
    expect(await readKvOrNull(client, 'coldstorage/old-cold')).toBe('OLD-COLD-BYTES')
    expect(await readKvOrNull(client, 'remotes/old-remote.local.bin')).toBe('OLD-REMOTE-BYTES')
    expect(await readKvOrNull(client, 'drafts/old-draft')).toBe('OLD-DRAFT-BYTES')
    expect(await readKvOrNull(client, 'assets/new-asset.png')).toBeNull()
    expect(await readKvOrNull(client, 'coldstorage/new-cold')).toBeNull()
    expect(await readAssetVersion(client)).toBe(versionBefore)

    // Once the lock clears, retry succeeds and bumps x-asset-version.
    await rm(path.join(srv.cwd, 'fail-inlay-ebusy-persistent'), { force: true })
    const retry = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(retry.status).toBe(200)
    expect(await readDbChaIds(client)).toEqual(['after'])
    expect(await readFile(path.join(inlaysDir, 'fresh.png'), 'utf-8')).toBe('FRESH-INLAY-BYTES')
    expect(await readAssetVersion(client)).not.toBe(versionBefore)
  })

  test('refuses retry when a prior unrecovered inlays_import_backup exists and leaves it untouched', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)
    await writeKv(client, 'assets/old-asset.png', 'OLD-ASSET-BYTES')
    await writeKv(client, 'coldstorage/old-cold', 'OLD-COLD-BYTES')

    const backupDir = path.join(srv.cwd, 'save', 'inlays_import_backup')
    await mkdir(backupDir, { recursive: true })
    await writeFile(path.join(backupDir, 'saved-backup-inlay.png'), 'UNRECOVERED-BACKUP-BYTES', 'utf-8')

    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
      [Buffer.from('coldstorage/new-cold', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-COLD-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(res.status).toBe(409)
    const body = (await res.json()) as { error?: string, code?: string }
    expect(body.code).toBe('INLAY_BACKUP_PENDING')
    expect(body.error ?? '').toContain(backupDir)

    expect(await readFile(path.join(backupDir, 'saved-backup-inlay.png'), 'utf-8')).toBe('UNRECOVERED-BACKUP-BYTES')
    expect(await readFile(path.join(srv.cwd, 'save', 'inlays', 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')
    expect(existsSync(path.join(srv.cwd, 'save', 'inlays', 'fresh.png'))).toBe(false)
    expect(await readDbChaIds(client)).toEqual(['before'])
    expect(await readKvOrNull(client, 'assets/old-asset.png')).toBe('OLD-ASSET-BYTES')
    expect(await readKvOrNull(client, 'coldstorage/old-cold')).toBe('OLD-COLD-BYTES')
    expect(await readKvOrNull(client, 'assets/new-asset.png')).toBeNull()
    expect(await readKvOrNull(client, 'coldstorage/new-cold')).toBeNull()
  })
})

async function startExistingServer(cwd: string, env: Record<string, string> = {}): Promise<ServerHandle> {
  const port = await new Promise<number>((resolve, reject) => {
    const netSrv = createNetServer()
    netSrv.listen(0, () => {
      const addr = netSrv.address()
      if (addr && typeof addr === 'object') {
        const p = addr.port
        netSrv.close(() => resolve(p))
      } else {
        netSrv.close(() => reject(new Error('Unable to determine port')))
      }
    })
    netSrv.on('error', reject)
  })
  const serverScript = path.resolve(import.meta.dirname, '..', '..', 'server', 'node', 'server.cjs')
  const child = spawn(process.execPath, [serverScript], {
    cwd,
    env: { ...process.env, PORT: String(port), NODE_ENV: 'test', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })
  await new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(new Error(`Restarted server did not start within 10 s.\nstderr: ${stderrBuf}`))
    }, 10_000)
    child.stdout?.on('data', (chunk: Buffer) => {
      if (chunk.toString().includes('[Server]') && chunk.toString().includes('server is running')) {
        clearTimeout(timeout)
        resolve()
      }
    })
    child.on('error', (err) => { clearTimeout(timeout); reject(err) })
    child.on('exit', (code) => {
      clearTimeout(timeout)
      reject(new Error(`Restarted server exited early with code ${code}.\nstderr: ${stderrBuf}`))
    })
  })
  let exited = child.exitCode !== null
  child.on('exit', () => { exited = true })
  return {
    port,
    password: 'compat-test-pass',
    cwd,
    child,
    cleanup: async () => {
      if (!exited) {
        child.kill('SIGTERM')
        await new Promise<void>((resolve) => {
          const timeout = setTimeout(() => {
            if (!exited) child.kill('SIGKILL')
            resolve()
          }, 3000)
          child.on('exit', () => { clearTimeout(timeout); resolve() })
        })
      }
      await rm(cwd, { recursive: true, force: true })
    },
  }
}

describe('atomic save-folder DB + inlay recovery, write fence, export coordination, and asset version bump', () => {
  test.each([
    ['crash-after-inlay-marker', 'before', 'OLD-SHARED-BYTES'],
    ['crash-between-renames', 'before', 'OLD-SHARED-BYTES'],
    ['crash-before-commit', 'before', 'OLD-SHARED-BYTES'],
    ['crash-after-commit', 'after', 'NEW-SHARED-BYTES'],
  ] as const)('%s recovers a consistent DB + inlay pair for the same inlay ID', async (faultFlag, expectedChaId, expectedBytes) => {
    const srv = await spawnServer({
      env: { NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}` },
    })
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/shared', data: inlayRecord('shared', 'OLD-SHARED-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)
    await writeKv(client, 'assets/old-asset.png', 'OLD-ASSET-BYTES')
    const versionBefore = await readAssetVersion(client)

    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
      [Buffer.from('inlay/shared', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('shared', 'NEW-SHARED-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    const exitPromise = new Promise<number | null>((resolve) => srv.child.once('exit', (code) => resolve(code)))
    await writeFile(path.join(srv.cwd, faultFlag), '1', 'utf-8')
    await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    }).catch(() => undefined)
    expect(await exitPromise).toBe(99)

    await rm(path.join(srv.cwd, faultFlag), { force: true })
    const restarted = await startExistingServer(srv.cwd)
    servers.push(restarted)
    const client2 = await createClient(restarted.port, restarted.password)

    const inlaysDir = path.join(restarted.cwd, 'save', 'inlays')
    expect(await readDbChaIds(client2)).toEqual([expectedChaId])
    expect(await readInlayBytes(client2, 'shared')).toBe(expectedBytes)
    expect(await readFile(path.join(inlaysDir, 'shared.png'), 'utf-8')).toBe(expectedBytes)
    if (expectedChaId === 'before') {
      expect(await readKvOrNull(client2, 'assets/old-asset.png')).toBe('OLD-ASSET-BYTES')
      expect(await readKvOrNull(client2, 'assets/new-asset.png')).toBeNull()
      expect(existsSync(path.join(inlaysDir, 'fresh.png'))).toBe(false)
      expect(await readAssetVersion(client2)).toBe(versionBefore)
    } else {
      expect(await readKvOrNull(client2, 'assets/new-asset.png')).toBe('NEW-ASSET-BYTES')
      expect(await readKvOrNull(client2, 'assets/old-asset.png')).toBeNull()
      expect(await readFile(path.join(inlaysDir, 'fresh.png'), 'utf-8')).toBe('FRESH-INLAY-BYTES')
      expect(await readAssetVersion(client2)).not.toBe(versionBefore)
    }
    expect((await readdir(path.join(restarted.cwd, 'save'))).filter((n) => n.startsWith('inlays_import_'))).toEqual([])
  })

  test('old-tab write is fenced during swap, export blocks save-folder import, and x-asset-version bumps on ZIP and dir imports', async () => {
    const srv = await spawnServer({
      env: { NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}` },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/shared', data: inlayRecord('shared', 'OLD-SHARED-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    const sessionRes = await client.fetch('/api/session', {
      method: 'POST',
      headers: { 'x-session-id': 'original-tab' },
    })
    expect(sessionRes.status).toBe(200)
    const version0 = sessionRes.headers.get('x-asset-version')
    expect(version0).toMatch(/^[a-f0-9]{32}$/)

    // 1. Ongoing export blocks both ZIP upload and directory execute with 409.
    const pauseExportFlag = path.join(srv.cwd, 'pause-export')
    await writeFile(pauseExportFlag, '1', 'utf-8')
    const exporting = client.exportBackup()
    try {
      await waitForFile(path.join(srv.cwd, 'export-reading-inlay'))
      const blockedZip = await client.fetch('/api/migrate/save-folder/upload', {
        method: 'POST',
        headers: { 'content-type': 'application/zip' },
        body: new Uint8Array(Buffer.from('placeholder')),
      })
      expect(blockedZip.status).toBe(409)
      const blockedDir = await client.fetch('/api/migrate/save-folder/execute', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ path: srv.cwd }),
      })
      expect(blockedDir.status).toBe(409)
    } finally {
      await rm(pauseExportFlag, { force: true })
    }
    expect((await exporting).byteLength).toBeGreaterThan(0)

    // 2. While paused right after writing .migrated_to_fs, an old-tab write for
    // the same inlay ID is rejected before queuing and cannot overwrite the import.
    const incomingZip = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after-zip', tag: 'AFTER-ZIP' }])),
      [Buffer.from('inlay/shared', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('shared', 'NEW-ZIP-BYTES')),
    }))
    const pauseMarkerFlag = path.join(srv.cwd, 'pause-after-inlay-marker')
    await writeFile(pauseMarkerFlag, '1', 'utf-8')
    const importing = client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip', 'x-session-id': 'original-tab' },
      body: new Uint8Array(incomingZip),
    })
    try {
      await waitForFile(path.join(srv.cwd, 'inlay-marker-written'))
      const oldTabWrite = await client.fetch('/api/write', {
        method: 'POST',
        headers: {
          'file-path': Buffer.from('inlay/shared', 'utf-8').toString('hex'),
          'x-session-id': 'original-tab',
          'x-user-active': '1',
          'content-type': 'application/octet-stream',
        },
        body: new Uint8Array(inlayRecord('shared', 'OLD-TAB-OVERWRITE')),
      })
      expect([423, 503]).toContain(oldTabWrite.status)
    } finally {
      await rm(pauseMarkerFlag, { force: true })
    }
    expect((await importing).status).toBe(200)
    expect(await readDbChaIds(client)).toEqual(['after-zip'])
    expect(await readInlayBytes(client, 'shared')).toBe('NEW-ZIP-BYTES')

    // Subsequent old-tab write after commit returns 423.
    const afterCommitWrite = await client.fetch('/api/write', {
      method: 'POST',
      headers: {
        'file-path': Buffer.from('inlay/shared', 'utf-8').toString('hex'),
        'x-session-id': 'original-tab',
        'x-user-active': '1',
        'content-type': 'application/octet-stream',
      },
      body: new Uint8Array(inlayRecord('shared', 'OLD-TAB-AFTER')),
    })
    expect(afterCommitWrite.status).toBe(423)

    // x-asset-version bumped on ZIP upload.
    const version1 = await readAssetVersion(client)
    expect(version1).toMatch(/^[a-f0-9]{32}$/)
    expect(version1).not.toBe(version0)

    // 3. Directory execute also bumps x-asset-version and replaces inlay bytes.
    const srcDir = path.join(srv.cwd, 'exec-dir')
    await mkdir(srcDir, { recursive: true })
    await writeFile(path.join(srcDir, DB_KEY_HEX), dbWithCharacters([{ chaId: 'after-dir', tag: 'AFTER-DIR' }]))
    await writeFile(
      path.join(srcDir, Buffer.from('inlay/shared', 'utf-8').toString('hex')),
      inlayRecord('shared', 'NEW-DIR-BYTES'),
    )
    const dirRes = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: srcDir }),
    })
    expect(dirRes.status).toBe(200)
    expect(await readDbChaIds(client)).toEqual(['after-dir'])
    expect(await readInlayBytes(client, 'shared')).toBe('NEW-DIR-BYTES')
    const version2 = await readAssetVersion(client)
    expect(version2).toMatch(/^[a-f0-9]{32}$/)
    expect(version2).not.toBe(version1)
  })

  test('legacy untracked inlays_import_backup is preserved across ZIP, dir, and .bin imports', async () => {
    const srv = await spawnServer({
      env: { NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}` },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    const backupDir = path.join(srv.cwd, 'save', 'inlays_import_backup')
    await mkdir(backupDir, { recursive: true })
    await writeFile(path.join(backupDir, 'old-inlay.png'), 'OLD-INLAY-BYTES', 'utf-8')

    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    // 1. Retrying ZIP returns 409 INLAY_BACKUP_PENDING and preserves backup.
    const zipRetry = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(zipRetry.status).toBe(409)
    const zipRetryBody = (await zipRetry.json()) as { error?: string, code?: string }
    expect(zipRetryBody.code).toBe('INLAY_BACKUP_PENDING')
    expect(zipRetryBody.error).toContain(backupDir)
    expect(await readFile(path.join(backupDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')

    // 2. Retrying directory import returns 409 INLAY_BACKUP_PENDING and preserves backup.
    const srcDir = path.join(srv.cwd, 'retry-dir')
    await mkdir(srcDir, { recursive: true })
    await writeFile(path.join(srcDir, DB_KEY_HEX), dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }]))
    const dirRetry = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: srcDir }),
    })
    expect(dirRetry.status).toBe(409)
    const dirRetryBody = (await dirRetry.json()) as { error?: string, code?: string }
    expect(dirRetryBody.code).toBe('INLAY_BACKUP_PENDING')
    expect(dirRetryBody.error).toContain(backupDir)
    expect(await readFile(path.join(backupDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')

    // 3. .bin prepare returns 409 INLAY_BACKUP_PENDING and preserves backup.
    const prep = await client.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 128 }),
    })
    expect(prep.status).toBe(409)
    expect(await prep.json()).toMatchObject({ code: 'INLAY_BACKUP_PENDING' })
    expect(await readFile(path.join(backupDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')

    // 4. Direct .bin import MISSING database.risudat MUST return 409 INLAY_BACKUP_PENDING without deleting backup.
    const missingDbBin = encodeBackup([
      { name: 'inlay/other', data: inlayRecord('other', 'OTHER-INLAY-BYTES') },
    ])
    const binMissingRes = await client.fetch('/api/backup/import', {
      method: 'POST',
      headers: { 'content-type': 'application/x-risu-backup' },
      body: new Uint8Array(missingDbBin),
    })
    expect(binMissingRes.status).toBe(409)
    const binMissingBody = (await binMissingRes.json()) as { error?: string, code?: string }
    expect(binMissingBody.code).toBe('INLAY_BACKUP_PENDING')
    expect(binMissingBody.error).toContain(backupDir)
    expect(await readFile(path.join(backupDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')

    // 5. Direct valid .bin import (NDJSON) MUST fail with INLAY_BACKUP_PENDING without deleting backup.
    const validBin = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'bin-after', tag: 'BIN-AFTER' }]) },
      { name: 'inlay/bin-new', data: inlayRecord('bin-new', 'BIN-NEW-BYTES') },
    ])
    const binValidRes = await client.fetch('/api/backup/import', {
      method: 'POST',
      headers: {
        'content-type': 'application/x-risu-backup',
        accept: 'application/x-ndjson',
      },
      body: new Uint8Array(validBin),
    })
    const ndjsonLines = (await binValidRes.text()).trim().split('\n').map((l) => JSON.parse(l) as { type: string, code?: string, message?: string })
    const errEvent = ndjsonLines.find((e) => e.type === 'error')
    expect(errEvent).toMatchObject({ type: 'error', code: 'INLAY_BACKUP_PENDING' })
    expect(errEvent?.message).toContain(backupDir)
    expect(await readDbChaIds(client)).toEqual(['before'])
    expect(await readFile(path.join(backupDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')
  })

  test('restart AFTER SQLite commit but BEFORE restore cleanup finishes recovers new pair and cleans up', async () => {
    const srv = await spawnServer({
      env: { NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}` },
    })
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/shared', data: inlayRecord('shared', 'OLD-SHARED-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after', tag: 'AFTER-DB' }])),
      [Buffer.from('inlay/shared', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('shared', 'NEW-SHARED-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    // Crash after SQLite commit, right before restore cleanup removes inlays_import_<uuid>.
    const exitPromise = new Promise<number | null>((resolve) => srv.child.once('exit', (code) => resolve(code)))
    await writeFile(path.join(srv.cwd, 'crash-before-backup-rm'), '1', 'utf-8')
    await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    }).catch(() => undefined)
    expect(await exitPromise).toBe(99)

    await rm(path.join(srv.cwd, 'crash-before-backup-rm'), { force: true })
    const restarted = await startExistingServer(srv.cwd)
    servers.push(restarted)
    const client2 = await createClient(restarted.port, restarted.password)

    const inlaysDir = path.join(restarted.cwd, 'save', 'inlays')
    expect(await readDbChaIds(client2)).toEqual(['after'])
    expect(await readInlayBytes(client2, 'shared')).toBe('NEW-SHARED-BYTES')
    expect(await readFile(path.join(inlaysDir, 'fresh.png'), 'utf-8')).toBe('FRESH-INLAY-BYTES')
    expect((await readdir(path.join(restarted.cwd, 'save'))).filter((n) => n.startsWith('inlays_import_'))).toEqual([])
  })
})

describe('.migrated_to_sqlite write failure after commit reports committed warning accurately', () => {
  test('ZIP upload and directory execute return 200 committed warning and retry writes marker idempotently', async () => {
    const srv = await spawnServer({
      env: { NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}` },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    const markerPath = path.join(srv.cwd, 'save', '.migrated_to_sqlite')
    const inlaysDir = path.join(srv.cwd, 'save', 'inlays')
    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'after-zip', tag: 'AFTER-ZIP' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
      [Buffer.from('inlay/fresh', 'utf-8').toString('hex')]: new Uint8Array(inlayRecord('fresh', 'FRESH-INLAY-BYTES')),
    }))

    await writeFile(path.join(srv.cwd, 'fail-migration-marker-write'), '1', 'utf-8')
    const zipRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(zipRes.status).toBe(200)
    const zipBody = (await zipRes.json()) as {
      ok: boolean
      imported: number
      committed?: boolean
      migrationMarkerWritten?: boolean
      warning?: string
    }
    expect(zipBody).toMatchObject({
      ok: true,
      imported: 3,
      committed: true,
      migrationMarkerWritten: false,
    })
    expect(zipBody.warning).toMatch(/migration marker/i)
    expect(await readDbChaIds(client)).toEqual(['after-zip'])
    expect(await readKvOrNull(client, 'assets/new-asset.png')).toBe('NEW-ASSET-BYTES')
    expect(await readFile(path.join(inlaysDir, 'fresh.png'), 'utf-8')).toBe('FRESH-INLAY-BYTES')
    expect(existsSync(markerPath)).toBe(false)
    expect((await client.fetch('/api/migrate/save-folder/cleanup/scan', { method: 'POST' })).status).toBe(400)

    // Directory execute also reports 200 committed + warning while marker write fails.
    const srcDir = path.join(srv.cwd, 'marker-dir')
    await mkdir(srcDir, { recursive: true })
    await writeFile(path.join(srcDir, DB_KEY_HEX), dbWithCharacters([{ chaId: 'after-dir', tag: 'AFTER-DIR' }]))
    const dirRes = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: srcDir }),
    })
    expect(dirRes.status).toBe(200)
    const dirBody = (await dirRes.json()) as {
      ok: boolean
      imported: number
      committed?: boolean
      migrationMarkerWritten?: boolean
      warning?: string
    }
    expect(dirBody).toMatchObject({
      ok: true,
      imported: 1,
      committed: true,
      migrationMarkerWritten: false,
    })
    expect(dirBody.warning).toMatch(/migration marker/i)
    expect(await readDbChaIds(client)).toEqual(['after-dir'])
    expect(existsSync(markerPath)).toBe(false)

    // Retry once marker path is writable: idempotent 200, marker written, cleanup unblocked.
    await rm(path.join(srv.cwd, 'fail-migration-marker-write'), { force: true })
    const retryRes = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: srcDir }),
    })
    expect(retryRes.status).toBe(200)
    expect(await retryRes.json()).toEqual({ ok: true, imported: 1 })
    expect(existsSync(markerPath)).toBe(true)
    expect(await readDbChaIds(client)).toEqual(['after-dir'])
    expect((await client.fetch('/api/migrate/save-folder/cleanup/scan', { method: 'POST' })).status).toBe(200)
  })

  test('restart with stale legacy hex database.bin in save/ and missing .migrated_to_sqlite preserves live chunked DB and survives unwritable marker', async () => {
    // Low chunk threshold ensures the live DB is stored as chunked manifest rows.
    const env = {
      NODE_OPTIONS: `--require ${EBUSY_PRELOAD_PATH}`,
      POCKETRISU_CHUNK_THRESHOLD: '64',
    }
    const srv = await spawnServer({ env })
    const client = await createClient(srv.port, srv.password)

    const baseline = encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'before', tag: 'BEFORE-DB' }]) },
    ])
    expect((await client.importBackup(baseline)).ok).toBe(true)

    // Plant stale legacy hex database.bin plus assets/, drafts/, and remotes/
    // rows absent from the imported save to simulate a pre-migration save folder
    // left alongside SQLite.
    await writeFile(
      path.join(srv.cwd, 'save', DB_KEY_HEX),
      dbWithCharacters([{ chaId: 'stale-legacy-disk', tag: 'STALE-DISK' }]),
    )
    const staleAssetHex = Buffer.from('assets/stale-legacy.png', 'utf-8').toString('hex')
    const staleDraftHex = Buffer.from('drafts/stale-legacy', 'utf-8').toString('hex')
    const staleRemoteHex = Buffer.from('remotes/stale-legacy.local.bin', 'utf-8').toString('hex')
    await writeFile(path.join(srv.cwd, 'save', staleAssetHex), Buffer.from('STALE-ASSET'))
    await writeFile(path.join(srv.cwd, 'save', staleDraftHex), Buffer.from('STALE-DRAFT'))
    await writeFile(path.join(srv.cwd, 'save', staleRemoteHex), Buffer.from('STALE-REMOTE'))

    const markerPath = path.join(srv.cwd, 'save', '.migrated_to_sqlite')
    const incoming = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: new Uint8Array(dbWithCharacters([{ chaId: 'newly-committed', tag: 'NEWLY-COMMITTED' }])),
      [Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')]: new Uint8Array(Buffer.from('NEW-ASSET-BYTES')),
    }))

    await writeFile(path.join(srv.cwd, 'fail-migration-marker-write'), '1', 'utf-8')
    const uploadRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(incoming),
    })
    expect(uploadRes.status).toBe(200)
    expect(await uploadRes.json()).toMatchObject({
      ok: true,
      imported: 2,
      committed: true,
      migrationMarkerWritten: false,
    })
    expect(existsSync(markerPath)).toBe(false)
    expect(await readDbChaIds(client)).toEqual(['newly-committed'])

    // Stop the first server cleanly without deleting cwd.
    const exitPromise1 = new Promise<void>((resolve) => srv.child.once('exit', () => resolve()))
    srv.child.kill('SIGTERM')
    await exitPromise1

    // Restart #1 while .migrated_to_sqlite is STILL unwritable:
    // - db.cjs must NOT crash startup
    // - db.cjs must NOT overwrite the live chunked DB with stale-legacy-disk
    // - db.cjs must NOT resurrect stale assets/, drafts/, or remotes/ keys
    const restarted1 = await startExistingServer(srv.cwd, env)
    const client1 = await createClient(restarted1.port, restarted1.password)
    expect(await readDbChaIds(client1)).toEqual(['newly-committed'])
    expect(await readKvOrNull(client1, 'assets/new-asset.png')).toBe('NEW-ASSET-BYTES')
    expect(await readKvOrNull(client1, 'assets/stale-legacy.png')).toBeNull()
    expect(await readKvOrNull(client1, 'drafts/stale-legacy')).toBeNull()
    expect(await readKvOrNull(client1, 'remotes/stale-legacy.local.bin')).toBeNull()
    expect(existsSync(markerPath)).toBe(false)

    const exitPromise2 = new Promise<void>((resolve) => restarted1.child.once('exit', () => resolve()))
    restarted1.child.kill('SIGTERM')
    await exitPromise2

    // Restart #2 once marker is writable:
    // - db.cjs writes .migrated_to_sqlite
    // - live DB is STILL newly-committed and stale keys remain absent
    await rm(path.join(srv.cwd, 'fail-migration-marker-write'), { force: true })
    const restarted2 = await startExistingServer(srv.cwd, env)
    servers.push(restarted2)
    const client2 = await createClient(restarted2.port, restarted2.password)
    expect(await readDbChaIds(client2)).toEqual(['newly-committed'])
    expect(await readKvOrNull(client2, 'assets/stale-legacy.png')).toBeNull()
    expect(await readKvOrNull(client2, 'drafts/stale-legacy')).toBeNull()
    expect(await readKvOrNull(client2, 'remotes/stale-legacy.local.bin')).toBeNull()
    expect(existsSync(markerPath)).toBe(true)
  })

  test('first-time legacy hex migration still runs when neither .migrated_to_sqlite nor SQLite completion marker exists', async () => {
    const srv = await spawnServer({
      seedSave: async (saveDir) => {
        await writeFile(
          path.join(saveDir, DB_KEY_HEX),
          dbWithCharacters([{ chaId: 'legacy-first-boot', tag: 'LEGACY' }]),
        )
        await writeFile(
          path.join(saveDir, Buffer.from('assets/legacy-asset.png', 'utf-8').toString('hex')),
          Buffer.from('LEGACY-ASSET'),
        )
        await writeFile(
          path.join(saveDir, Buffer.from('drafts/legacy-draft', 'utf-8').toString('hex')),
          Buffer.from('LEGACY-DRAFT'),
        )
        await writeFile(
          path.join(saveDir, Buffer.from('remotes/legacy-remote.local.bin', 'utf-8').toString('hex')),
          Buffer.from('LEGACY-REMOTE'),
        )
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    expect(await readDbChaIds(client)).toEqual(['legacy-first-boot'])
    expect(await readKvOrNull(client, 'assets/legacy-asset.png')).toBe('LEGACY-ASSET')
    expect(await readKvOrNull(client, 'drafts/legacy-draft')).toBe('LEGACY-DRAFT')
    expect(await readKvOrNull(client, 'remotes/legacy-remote.local.bin')).toBe('LEGACY-REMOTE')
    expect(existsSync(path.join(srv.cwd, 'save', '.migrated_to_sqlite'))).toBe(true)
  })
})

/**
 * Build a valid DEFLATE ZIP from an explicit list of entries (allowing
 * duplicate `name` values that object-based zipSync cannot emit).
 */
function buildZipWithEntries(entries: Array<{ name: string, data: Buffer }>): Buffer {
  const localParts: Buffer[] = []
  const cdParts: Buffer[] = []
  let offset = 0

  for (const { name, data } of entries) {
    const deflated = zlib.deflateRawSync(data, { level: 6 })
    const crc = zlib.crc32(data) >>> 0
    const nameBuf = Buffer.from(name, 'utf-8')

    const lfh = Buffer.alloc(30 + nameBuf.length, 0)
    lfh.writeUInt32LE(0x04034b50, 0)
    lfh.writeUInt16LE(20, 4)
    lfh.writeUInt16LE(0, 6)
    lfh.writeUInt16LE(8, 8)
    lfh.writeUInt32LE(crc, 14)
    lfh.writeUInt32LE(deflated.length, 18)
    lfh.writeUInt32LE(data.length, 22)
    lfh.writeUInt16LE(nameBuf.length, 26)
    nameBuf.copy(lfh, 30)
    localParts.push(lfh, deflated)

    const cdfh = Buffer.alloc(46 + nameBuf.length, 0)
    cdfh.writeUInt32LE(0x02014b50, 0)
    cdfh.writeUInt16LE(20, 4)
    cdfh.writeUInt16LE(20, 6)
    cdfh.writeUInt16LE(0, 8)
    cdfh.writeUInt16LE(8, 10)
    cdfh.writeUInt32LE(crc, 16)
    cdfh.writeUInt32LE(deflated.length, 20)
    cdfh.writeUInt32LE(data.length, 24)
    cdfh.writeUInt16LE(nameBuf.length, 28)
    cdfh.writeUInt32LE(offset, 42)
    nameBuf.copy(cdfh, 46)
    cdParts.push(cdfh)

    offset += lfh.length + deflated.length
  }

  const cdBuf = Buffer.concat(cdParts)
  const eocd = Buffer.alloc(22, 0)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(entries.length, 8)
  eocd.writeUInt16LE(entries.length, 10)
  eocd.writeUInt32LE(cdBuf.length, 12)
  eocd.writeUInt32LE(offset, 16)

  return Buffer.concat([...localParts, cdBuf, eocd])
}

describe('duplicate normalized database keys are rejected before any write', () => {
  test('two ZIP entries with the exact same file.name are rejected in Unzip with zero writes', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'base', tag: 'BASE' }]) },
      { name: 'inlay/old-inlay', data: inlayRecord('old-inlay', 'OLD-INLAY-BYTES') },
    ]))).ok).toBe(true)
    await writeKv(client, 'assets/old-asset.png', 'OLD-ASSET-BYTES')
    await writeKv(client, 'coldstorage/old-cold', 'OLD-COLD-BYTES')

    const validDb = dbWithCharacters([{ chaId: 'incoming', tag: 'INCOMING' }])
    const corrupt = Buffer.from('this is not a risu database')
    const extraEntries = [
      { name: `save/${Buffer.from('assets/new-asset.png', 'utf-8').toString('hex')}`, data: Buffer.from('NEW-ASSET-BYTES') },
      { name: `save/${Buffer.from('coldstorage/new-cold', 'utf-8').toString('hex')}`, data: Buffer.from('NEW-COLD-BYTES') },
      { name: `save/${Buffer.from('inlay/fresh', 'utf-8').toString('hex')}`, data: inlayRecord('fresh', 'FRESH-INLAY-BYTES') },
    ]
    const cases = [
      // VALID then CORRUPT
      buildZipWithEntries([
        { name: `save/${DB_KEY_HEX}`, data: validDb },
        { name: `save/${DB_KEY_HEX}`, data: corrupt },
        ...extraEntries,
      ]),
      // CORRUPT then VALID
      buildZipWithEntries([
        { name: `save/${DB_KEY_HEX}`, data: corrupt },
        { name: `save/${DB_KEY_HEX}`, data: validDb },
        ...extraEntries,
      ]),
    ]

    const inlaysDir = path.join(srv.cwd, 'save', 'inlays')
    for (const zip of cases) {
      const res = await client.fetch('/api/migrate/save-folder/upload', {
        method: 'POST',
        headers: { 'content-type': 'application/zip' },
        body: new Uint8Array(zip),
      })
      expect(res.status).toBe(400)
      expect(((await res.json()) as { error?: string }).error).toMatch(/duplicate normalized key/i)

      // Zero writes: database, assets/*, coldstorage/*, and inlays are untouched.
      expect(await readDbChaIds(client)).toEqual(['base'])
      expect(await readKvOrNull(client, 'assets/old-asset.png')).toBe('OLD-ASSET-BYTES')
      expect(await readKvOrNull(client, 'coldstorage/old-cold')).toBe('OLD-COLD-BYTES')
      expect(await readKvOrNull(client, 'assets/new-asset.png')).toBeNull()
      expect(await readKvOrNull(client, 'coldstorage/new-cold')).toBeNull()
      expect(await readFile(path.join(inlaysDir, 'old-inlay.png'), 'utf-8')).toBe('OLD-INLAY-BYTES')
      expect(existsSync(path.join(inlaysDir, 'fresh.png'))).toBe(false)
    }
  })

  test('two ZIP entries decoding to the same key are rejected with zero writes', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'base', tag: 'BASE' }]) },
    ]))).ok).toBe(true)

    const validDb = dbWithCharacters([{ chaId: 'incoming', tag: 'INCOMING' }])
    const corrupt = Buffer.from('this is not a risu database')
    // Two hex file names that decode to the same `database/database.bin` key:
    // the same basename in two subdirectories, and one differing only in hex
    // casing (hex filenames are case-insensitive).
    const upperHex = DB_KEY_HEX.toUpperCase()
    const cases = [
      Buffer.from(fflate.zipSync({
        [`sub1/${DB_KEY_HEX}`]: new Uint8Array(validDb),
        [`sub2/${DB_KEY_HEX}`]: new Uint8Array(corrupt),
      })),
      Buffer.from(fflate.zipSync({
        [`sub1/${DB_KEY_HEX}`]: new Uint8Array(validDb),
        [`sub2/${upperHex}`]: new Uint8Array(corrupt),
      })),
    ]

    for (const zip of cases) {
      const res = await client.fetch('/api/migrate/save-folder/upload', {
        method: 'POST',
        headers: { 'content-type': 'application/zip' },
        body: new Uint8Array(zip),
      })
      expect(res.status).toBe(400)
      expect(((await res.json()) as { error?: string }).error).toMatch(/duplicate normalized key/i)
      // Zero writes: the validated database is still the installed one.
      expect(await readDbChaIds(client)).toEqual(['base'])
    }

    // A clean single-entry upload still imports after the rejections.
    const clean = Buffer.from(fflate.zipSync({
      [`sub1/${DB_KEY_HEX}`]: new Uint8Array(validDb),
    }))
    const okRes = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(clean),
    })
    expect(okRes.status).toBe(200)
    expect(await okRes.json()).toEqual({ ok: true, imported: 1 })
    expect(await readDbChaIds(client)).toEqual(['incoming'])
  })

  test('a save-folder directory with duplicate normalized keys is rejected before any write', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(encodeBackup([
      { name: 'database.risudat', data: dbWithCharacters([{ chaId: 'base', tag: 'BASE' }]) },
    ]))).ok).toBe(true)

    const dir = path.join(srv.cwd, 'dup-src')
    await mkdir(dir, { recursive: true })
    await writeFile(path.join(dir, DB_KEY_HEX), dbWithCharacters([{ chaId: 'incoming', tag: 'INCOMING' }]))
    await writeFile(path.join(dir, DB_KEY_HEX.toUpperCase()), Buffer.from('this is not a risu database'))
    // Windows directory names are case-insensitive, so the second write
    // replaces the first and the folder holds a single unreadable database;
    // case-sensitive filesystems keep both files and the duplicate-key guard
    // rejects the pair. Either way the bad bytes must not reach the database.
    const fileCount = (await readdir(dir)).length
    const res = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: dir }),
    })
    expect(res.status).toBe(400)
    const error = ((await res.json()) as { error?: string }).error ?? ''
    if (fileCount === 1) expect(error).toMatch(/could not be decoded/i)
    else expect(error).toMatch(/duplicate normalized key/i)
    expect(await readDbChaIds(client)).toEqual(['base'])
  })
})

describe('backup import size policies stay separate for streamed .bin and ZIP', () => {
  test('prepare accepts 536870913 bytes for a streamed .bin and the backup imports', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Preflight only: 512 MiB + 1 byte passes the streamed .bin policy.
    const prep = await client.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 536870913 }),
    })
    expect(prep.status).toBe(200)
    expect(await prep.json()).toEqual({ ok: true })

    // A real 536870913-byte .bin (database + pad entry) imports end to end.
    const dbData = dbWithCharacters([{ chaId: 'big', tag: 'BIG' }])
    // Measure the pad entry's framing overhead with an empty payload first so
    // the final backup lands on exactly 536870913 bytes.
    const probe = encodeBackup([
      { name: 'database.risudat', data: dbData },
      { name: 'pad.bin', data: Buffer.alloc(0) },
    ])
    const padLen = 536870913 - probe.byteLength
    const backup = encodeBackup([
      { name: 'database.risudat', data: dbData },
      { name: 'pad.bin', data: Buffer.alloc(padLen, 0x7a) },
    ])
    expect(backup.byteLength).toBe(536870913)
    const result = await client.importBackup(backup)
    expect(result.ok).toBe(true)
    expect(await readDbChaIds(client)).toContain('big')

    // The finite streamed cap still rejects beyond it.
    const over = await client.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 4 * 1024 * 1024 * 1024 + 1 }),
    })
    expect(over.status).toBe(413)
  })

  test('the ZIP expansion limit is enforced independently of the streamed .bin policy', async () => {
    // ZIP expansion cap 64 KiB; streamed .bin cap stays at the default.
    const srv = await spawnServer({ env: { RISU_BACKUP_IMPORT_MAX_BYTES: '65536' } })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // prepare is the streamed-.bin preflight: 1 MiB passes even though the
    // ZIP expansion cap is only 64 KiB.
    const prep = await client.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 1024 * 1024 }),
    })
    expect(prep.status).toBe(200)

    // The ZIP upload still enforces the 64 KiB expansion cap.
    const rawPayload = Buffer.alloc(2 * 1024 * 1024, 0x41)
    const zip = Buffer.from(fflate.zipSync({
      [DB_KEY_HEX]: [new Uint8Array(rawPayload), { level: 9 }],
    }))
    const res = await client.fetch('/api/migrate/save-folder/upload', {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: new Uint8Array(zip),
    })
    expect(res.status).toBe(413)
    expect(((await res.json()) as { error?: string }).error).toMatch(/exceeds max allowed size/i)

    // A low streamed cap rejects .bin preflights and keeps small ones working.
    const srv2 = await spawnServer({ env: { RISU_BACKUP_STREAM_MAX_BYTES: '65536' } })
    servers.push(srv2)
    const client2 = await createClient(srv2.port, srv2.password)
    const smallPrep = await client2.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 60000 }),
    })
    expect(smallPrep.status).toBe(200)
    const bigPrep = await client2.fetch('/api/backup/import/prepare', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ size: 70000 }),
    })
    expect(bigPrep.status).toBe(413)

    const dbData = dbWithCharacters([{ chaId: 'small', tag: 'SMALL' }])
    const smallBackup = encodeBackup([{ name: 'database.risudat', data: dbData }])
    expect((await client2.importBackup(smallBackup)).ok).toBe(true)
    const bigBackup = encodeBackup([
      { name: 'database.risudat', data: dbData },
      { name: 'pad.bin', data: Buffer.alloc(70000 - 4 - 'pad.bin'.length - 4 - dbData.length, 0x7a) },
    ])
    await expect(client2.importBackup(bigBackup)).rejects.toThrow(/prepare failed \(413\)/)
  })
})
