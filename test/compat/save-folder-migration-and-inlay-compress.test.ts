/**
 * Regression tests for:
 * 1. /api/migrate/save-folder/upload streaming zip decompression cap:
 *    a valid DEFLATE zip whose header originalSize is spoofed to 0 must be
 *    rejected with HTTP 413 based on actual decompressed bytes without
 *    decompressing the entire archive past the cap.
 * 2. /api/inlays/compress mid-loop import cancellation SSE payload:
 *    must emit `{ type: 'error', message: ... }` (not `error`) to match
 *    InlayCompressButton.svelte.
 */
import { afterAll, describe, expect, test } from 'vitest'
import { existsSync } from 'node:fs'
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import http from 'node:http'
import path from 'node:path'
import * as fflate from 'fflate'
import { Packr } from 'msgpackr'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient } from './helpers/client.js'

const PRELOAD_PATH = path.resolve(import.meta.dirname, 'helpers', 'inlay-compress-and-unzip-preload.cjs')
const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const packr = new Packr({ useRecords: false })
const encodeDb = (data: unknown) => Buffer.concat([MAGIC_RAW, packr.encode(data)])
const DB_KEY_HEX = Buffer.from('database/database.bin', 'utf-8').toString('hex')
const CONFIG_KEY_HEX = Buffer.from('config/theme.json', 'utf-8').toString('hex')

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
