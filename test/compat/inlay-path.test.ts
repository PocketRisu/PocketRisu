import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { existsSync, realpathSync } from 'node:fs'
import { mkdtemp, mkdir, readFile, rm, symlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { Packr } from 'msgpackr'
import { expect, test } from 'vitest'
import { createClient } from './helpers/client'
import { decodeBackup } from './helpers/decode'
import { encodeBackup } from './helpers/encode'
import { spawnServer } from './helpers/spawnServer'

const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const packr = new Packr({ int64AsType: 'number', useRecords: false })
function encodeRawRisuDb(db: Record<string, unknown>): Buffer {
    return Buffer.concat([MAGIC_RAW, Buffer.from(packr.pack(db))])
}

const PROJECT_ROOT = path.resolve(import.meta.dirname, '..', '..')
const SERVER_SCRIPT = path.join(PROJECT_ROOT, 'server', 'node', 'server.cjs')
const RUST_SERVER_BIN = process.env.POCKETRISU_RUST_BIN
    || path.join(
        PROJECT_ROOT,
        'server',
        'rust',
        'target',
        'debug',
        process.platform === 'win32' ? 'pocketrisu-server.exe' : 'pocketrisu-server',
    )

const TINY_PNG = Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
    'base64',
)
const TINY_PNG_DATA_URI = `data:image/png;base64,${TINY_PNG.toString('base64')}`

function hexKey(key: string): string {
    return Buffer.from(key, 'utf-8').toString('hex')
}

function normPath(p: string): string {
    try {
        return realpathSync(p)
    } catch {
        const parent = path.dirname(p)
        if (parent === p) return path.resolve(p)
        return path.join(normPath(parent), path.basename(p))
    }
}

async function restartServerOnSameCwd(cwd: string): Promise<{ port: number; stop: () => Promise<void> }> {
    const useRust = process.env.POCKETRISU_RUST_SERVER === '1'
    const child = spawn(
        useRust ? RUST_SERVER_BIN : process.execPath,
        useRust ? ['--port', '0', '--save', path.join(cwd, 'save')] : [SERVER_SCRIPT],
        {
            cwd,
            env: { ...process.env, NODE_ENV: 'test', PORT: '0' },
            stdio: ['ignore', 'pipe', 'pipe'],
        },
    )
    let exited = child.exitCode !== null
    child.on('exit', () => { exited = true })
    let out = ''
    let err = ''
    child.stderr?.on('data', (c: Buffer) => { err += c.toString() })
    const port = await new Promise<number>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`Restart timed out. stdout=${out} stderr=${err}`)), 15_000)
        child.once('error', (e) => { clearTimeout(timer); reject(e) })
        child.stdout?.on('data', (chunk: Buffer) => {
            out += chunk.toString()
            const m = out.match(/localhost:(\d+)/) || out.match(/127\.0\.0\.1:(\d+)/) || out.match(/port\s+(\d+)/i)
            if (m) {
                clearTimeout(timer)
                resolve(Number(m[1]))
            }
        })
    })
    const stop = async () => {
        if (!exited) {
            child.kill('SIGTERM')
            await Promise.race([
                once(child, 'exit').catch(() => {}),
                new Promise<void>((r) => setTimeout(r, 3000)),
            ])
            if (!exited) child.kill('SIGKILL')
        }
    }
    return { port, stop }
}

test('inlay storage directory validation, migration, backup round-trip, restart persistence, and reset', async () => {
    const extraRoot = await mkdtemp(path.join(tmpdir(), 'risu-inlay-extra-'))
    const customDir = path.join(extraRoot, 'custom-inlays')
    const realTargetForLink = path.join(extraRoot, 'real-target')
    const symlinkTarget = path.join(extraRoot, 'symlink-inlays')
    const customBackupDir = path.join(extraRoot, 'custom-backups')
    await mkdir(realTargetForLink, { recursive: true })
    await symlink(realTargetForLink, symlinkTarget)

    const server = await spawnServer({
        env: { RISU_TUNNEL_DISABLED: 'true' },
    })
    let restarted: { port: number; stop: () => Promise<void> } | null = null
    try {
        let client = await createClient(server.port, server.password)
        const sessRes = await client.fetch('/api/session', { method: 'POST' })
        expect(sessRes.status).toBe(200)
        let cookie = (sessRes.headers.get('set-cookie') || '').split(';')[0]
        const defaultInlayDir = path.join(server.cwd, 'save', 'inlays')

        // 1. Default location
        const getDefault = await client.fetch('/api/inlays/path')
        expect(getDefault.status).toBe(200)
        const defaultInfo = await getDefault.json() as { path: string; default: string; isDefault: boolean }
        expect(defaultInfo.isDefault).toBe(true)
        expect(normPath(defaultInfo.path)).toBe(normPath(defaultInlayDir))
        expect(normPath(defaultInfo.default)).toBe(normPath(defaultInlayDir))

        // 2. Reject invalid paths before changing anything (stay well under 30/min limiter)
        const badBodies: unknown[] = [
            { path: '' },
            { path: ['not-a-string'] },
            { path: 'relative/inlays' },
            { path: `${extraRoot}/a/../b` },
            { path: `${customDir}\n` },
            { path: path.join(server.cwd, 'server') },
            { path: path.join(server.cwd, 'save', 'logs') },
            { path: '/etc' },
            { path: symlinkTarget },
            { path: path.join(server.cwd, 'backups') },
            { path: path.join(defaultInlayDir, 'nested') },
        ]
        for (const body of badBodies) {
            const res = await client.fetch('/api/inlays/path', {
                method: 'PUT',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify(body),
            })
            expect(res.status, `expected 400 for ${JSON.stringify(body)}`).toBe(400)
        }

        // Cross-origin rejection
        const crossOrigin = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: {
                'content-type': 'application/json',
                origin: 'https://evil.example',
            },
            body: JSON.stringify({ path: customDir }),
        })
        expect(crossOrigin.status).toBe(403)

        // 3. Seed an inlay via /api/write and migrate to customDir
        const writeInlay = await client.fetch('/api/write', {
            method: 'POST',
            headers: {
                'content-type': 'application/octet-stream',
                'file-path': hexKey('inlay/inlay-test-1'),
            },
            body: JSON.stringify({
                ext: 'png',
                name: 'test.png',
                type: 'image',
                data: TINY_PNG_DATA_URI,
            }),
        })
        expect(writeInlay.status).toBe(200)

        const migrateRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: customDir, migrate: true }),
        })
        expect(migrateRes.status).toBe(200)
        const migratedJson = await migrateRes.json() as {
            path: string
            default: string
            isDefault: boolean
            migrated: number
            skipped: number
        }
        expect(migratedJson.isDefault).toBe(false)
        expect(migratedJson.migrated).toBeGreaterThanOrEqual(2) // image + .meta.json
        expect(existsSync(path.join(customDir, 'inlay-test-1.png'))).toBe(true)
        expect(existsSync(path.join(customDir, 'inlay-test-1.meta.json'))).toBe(true)
        expect(existsSync(path.join(defaultInlayDir, 'inlay-test-1.png'))).toBe(false)

        const markerPath = path.join(server.cwd, 'save', '__inlay_path')
        expect(normPath((await readFile(markerPath, 'utf-8')).trim())).toBe(normPath(customDir))

        // 4. Read, list, asset, and db/stats inlayDisk reflect customDir
        const listRes = await client.fetch('/api/list', {
            headers: { 'key-prefix': 'inlay/' },
        })
        expect(listRes.status).toBe(200)
        expect((await listRes.json() as { content: string[] }).content).toContain('inlay/inlay-test-1')

        const readRes = await client.fetch('/api/read', {
            headers: { 'file-path': hexKey('inlay/inlay-test-1') },
        })
        expect(readRes.status).toBe(200)
        const readJson = JSON.parse(await readRes.text()) as { ext: string; data: string }
        expect(readJson.ext).toBe('png')
        expect(readJson.data).toBe(TINY_PNG_DATA_URI)

        const assetRes = await client.fetch(`/api/asset/${hexKey('inlay/inlay-test-1')}`, {
            headers: cookie ? { cookie } : undefined,
        })
        expect(assetRes.status).toBe(200)
        expect(Buffer.from(await assetRes.arrayBuffer())).toEqual(TINY_PNG)

        const statsRes = await client.fetch('/api/db/stats')
        expect(statsRes.status).toBe(200)
        const stats = await statsRes.json() as {
            inlayFsBytes: number
            inlayDisk?: { free: number | null; total: number | null; path: string; sameAsSaveDir: boolean }
        }
        expect(stats.inlayFsBytes).toBeGreaterThan(0)
        expect(stats.inlayDisk).toBeDefined()
        expect(normPath(stats.inlayDisk!.path)).toBe(normPath(customDir))
        expect(typeof stats.inlayDisk!.sameAsSaveDir).toBe('boolean')

        // Backup path overlap with custom inlayDir is rejected
        const overlapBkp = await client.fetch('/api/backup/server/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: path.join(customDir, 'sub-backup') }),
        })
        expect(overlapBkp.status).toBe(400)

        // Separate non-overlapping backup dir is accepted
        const okBkp = await client.fetch('/api/backup/server/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: customBackupDir }),
        })
        expect(okBkp.status).toBe(200)

        // 5. Seed a valid database, then export + import round-trip preserves inlay inside customDir
        const seedDb = encodeRawRisuDb({ characters: [], modules: [] })
        const writeDb = await client.fetch('/api/write', {
            method: 'POST',
            headers: {
                'content-type': 'application/octet-stream',
                'file-path': hexKey('database/database.bin'),
            },
            body: new Uint8Array(seedDb),
        })
        expect(writeDb.status).toBe(200)
        const backupBuf = await client.exportBackup()
        const entries = decodeBackup(backupBuf)
        expect(entries.some((e) => e.name === 'inlay/inlay-test-1.png')).toBe(true)
        expect(entries.some((e) => e.name === 'inlay_sidecar/inlay-test-1')).toBe(true)
        expect((await client.importBackup(backupBuf)).ok).toBe(true)
        // Re-claim session after import revokes old locks
        const sess2 = await client.fetch('/api/session', { method: 'POST' })
        expect(sess2.status).toBe(200)
        cookie = (sess2.headers.get('set-cookie') || '').split(';')[0]
        expect(existsSync(path.join(customDir, 'inlay-test-1.png'))).toBe(true)

        // Also ensure importing a backup without the inlay replaces customDir cleanly
        const emptyDbBackup = encodeBackup([{ name: 'database.risudat', data: seedDb }])
        expect((await client.importBackup(emptyDbBackup)).ok).toBe(true)
        expect(existsSync(path.join(customDir, 'inlay-test-1.png'))).toBe(false)
        expect((await client.importBackup(backupBuf)).ok).toBe(true)
        expect(existsSync(path.join(customDir, 'inlay-test-1.png'))).toBe(true)

        // 6. Restart persists customDir from config/inlay-dir-path
        await new Promise<void>((resolve) => {
            server.child.once('exit', () => resolve())
            server.child.kill('SIGTERM')
        })
        restarted = await restartServerOnSameCwd(server.cwd)
        client = await createClient(restarted.port, server.password)
        const sAfter = await client.fetch('/api/session', { method: 'POST' })
        expect(sAfter.status).toBe(200)
        const getAfter = await client.fetch('/api/inlays/path')
        expect(getAfter.status).toBe(200)
        const afterInfo = await getAfter.json() as { path: string; isDefault: boolean }
        expect(afterInfo.isDefault).toBe(false)
        expect(normPath(afterInfo.path)).toBe(normPath(customDir))

        // 7. Reset to default moves files back and clears __inlay_path marker
        const resetRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: defaultInlayDir, migrate: true }),
        })
        expect(resetRes.status).toBe(200)
        const resetJson = await resetRes.json() as { isDefault: boolean; migrated: number }
        expect(resetJson.isDefault).toBe(true)
        expect(resetJson.migrated).toBeGreaterThanOrEqual(2)
        expect(existsSync(path.join(defaultInlayDir, 'inlay-test-1.png'))).toBe(true)
        expect(existsSync(path.join(customDir, 'inlay-test-1.png'))).toBe(false)
        expect(existsSync(markerPath)).toBe(false)
    } finally {
        if (restarted) await restarted.stop()
        await server.cleanup()
        await rm(extraRoot, { recursive: true, force: true }).catch(() => {})
    }
})
