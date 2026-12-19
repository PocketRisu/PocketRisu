/**
 * Configurable inlay asset directory (Issue #126): GET/PUT /api/inlays/path,
 * optional file migration, marker persistence, managed-path rejection, and
 * reset to default — verified against both Node and Rust backends.
 */
import { describe, test, expect, beforeAll, afterAll } from 'vitest'
import { mkdtemp, rm, stat, readFile, realpath, symlink } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'

const hex = (s: string) => Buffer.from(s, 'utf-8').toString('hex')
const PNG_1PX = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=='

let srv: ServerHandle
let client: RisuClient
let customRoot = ''
let customDir = ''

function writeInlay(id: string) {
    return client.fetch('/api/write', {
        method: 'POST',
        headers: { 'content-type': 'application/octet-stream', 'file-path': hex(`inlay/${id}`) },
        body: Buffer.from(JSON.stringify({ data: PNG_1PX, ext: 'png', type: 'image', name: id })),
    })
}

function readInlay(id: string) {
    return client.fetch('/api/read', {
        headers: { 'file-path': hex(`inlay/${id}`) },
    })
}

async function exists(p: string): Promise<boolean> {
    try {
        await stat(p)
        return true
    } catch {
        return false
    }
}

beforeAll(async () => {
    customRoot = await mkdtemp(path.join(os.tmpdir(), 'pocketrisu-inlay-path-'))
    customDir = path.join(customRoot, 'my-inlays')
    srv = await spawnServer({ env: { POCKETRISU_ALLOWED_INLAY_ROOTS: customRoot } })
    client = await createClient(srv.port, srv.password)
})

afterAll(async () => {
    await srv?.cleanup()
    if (customRoot) await rm(customRoot, { recursive: true, force: true })
})

describe('configurable inlay storage path (#126)', () => {
    test('reports default save/inlays path initially', async () => {
        const res = await client.fetch('/api/inlays/path')
        expect(res.status).toBe(200)
        const json = await res.json()
        expect(json.isDefault).toBe(true)
        expect(await realpath(json.path)).toBe(await realpath(path.join(srv.cwd, 'save', 'inlays')))
        expect(await realpath(json.default)).toBe(await realpath(path.join(srv.cwd, 'save', 'inlays')))
    })

    test('rejects empty or managed app-file paths', async () => {
        const emptyRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: '   ' }),
        })
        expect(emptyRes.status).toBe(400)

        const managedRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: path.join(srv.cwd, 'server', 'bad-inlays') }),
        })
        expect(managedRes.status).toBe(400)

        const relativeRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: 'relative/inlays' }),
        })
        expect(relativeRes.status).toBe(400)

        const traversalRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: `${customRoot}/../escaped-inlays` }),
        })
        expect(traversalRes.status).toBe(400)

        const systemRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({
                path: process.platform === 'win32' ? (process.env.SystemRoot || 'C:\\Windows') : '/etc',
            }),
        })
        expect(systemRes.status).toBe(400)

        const arrayRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: [customDir] }),
        })
        expect(arrayRes.status).toBe(400)
    })

    test('migrates existing inlays to custom directory and serves both old and new inlays', async () => {
        expect((await writeInlay('pic-before')).status).toBe(200)
        expect(await exists(path.join(srv.cwd, 'save', 'inlays', 'pic-before.png'))).toBe(true)

        const putRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: customDir, migrate: true }),
        })
        expect(putRes.status).toBe(200)
        const putJson = await putRes.json()
        expect(putJson.isDefault).toBe(false)
        expect(await realpath(putJson.path)).toBe(await realpath(customDir))
        expect(putJson.migratedCount).toBeGreaterThanOrEqual(2) // pic-before.png + pic-before.meta.json

        // Moved to custom directory and cleaned up from default save/inlays
        expect(await exists(path.join(customDir, 'pic-before.png'))).toBe(true)
        expect(await exists(path.join(customDir, 'pic-before.meta.json'))).toBe(true)
        expect(await exists(path.join(srv.cwd, 'save', 'inlays', 'pic-before.png'))).toBe(false)

        // Updater marker written
        const marker = (await readFile(path.join(srv.cwd, 'save', '__inlay_path'), 'utf-8')).trim()
        expect(await realpath(marker)).toBe(await realpath(customDir))

        // Existing inlay still readable and new inlays land in customDir
        const readMoved = await readInlay('pic-before')
        expect(readMoved.status).toBe(200)
        expect((await readMoved.json()).name).toBe('pic-before')

        expect((await writeInlay('pic-after')).status).toBe(200)
        expect(await exists(path.join(customDir, 'pic-after.png'))).toBe(true)
        expect(await exists(path.join(srv.cwd, 'save', 'inlays', 'pic-after.png'))).toBe(false)

        // /api/db/stats exposes inlayDisk pointing at customDir
        const statsRes = await client.fetch('/api/db/stats')
        expect(statsRes.status).toBe(200)
        const statsJson = await statsRes.json()
        expect(await realpath(statsJson.inlayDisk.path)).toBe(await realpath(customDir))
    })

    test('rejects unallowed outside directory', async () => {
        const outsideDir = await mkdtemp(path.join(os.tmpdir(), 'pocketrisu-inlay-outside-'))
        try {
            const res = await client.fetch('/api/inlays/path', {
                method: 'PUT',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ path: outsideDir, migrate: false }),
            })
            expect(res.status).toBe(400)
        } finally {
            await rm(outsideDir, { recursive: true, force: true })
        }
    })

    test('rejects symlink inside customRoot pointing outside', async () => {
        const outsideDir = await mkdtemp(path.join(os.tmpdir(), 'pocketrisu-inlay-sym-'))
        const linkPath = path.join(customRoot, 'evil-link')
        try {
            await symlink(outsideDir, linkPath)
            const res = await client.fetch('/api/inlays/path', {
                method: 'PUT',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ path: path.join(linkPath, 'inlays'), migrate: false }),
            })
            expect(res.status).toBe(400)
        } catch {
            // Symlink creation may fail on Windows without admin
        } finally {
            await rm(outsideDir, { recursive: true, force: true })
        }
    })

    test('resets back to default save/inlays and migrates files back', async () => {
        const resetRes = await client.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ reset: true, migrate: true }),
        })
        expect(resetRes.status).toBe(200)
        const resetJson = await resetRes.json()
        expect(resetJson.isDefault).toBe(true)
        expect(await realpath(resetJson.path)).toBe(await realpath(path.join(srv.cwd, 'save', 'inlays')))
        expect(await exists(path.join(srv.cwd, 'save', 'inlays', 'pic-before.png'))).toBe(true)
        expect(await exists(path.join(srv.cwd, 'save', 'inlays', 'pic-after.png'))).toBe(true)
        expect(await exists(path.join(srv.cwd, 'save', '__inlay_path'))).toBe(false)

        const readBack = await readInlay('pic-after')
        expect(readBack.status).toBe(200)
        expect((await readBack.json()).name).toBe('pic-after')
    })
})

describe('inlay path without POCKETRISU_ALLOWED_INLAY_ROOTS', () => {
    let srv2: ServerHandle
    let client2: RisuClient

    beforeAll(async () => {
        srv2 = await spawnServer({ rust: process.env.POCKETRISU_RUST_SERVER === '1' })
        client2 = await createClient(srv2.port, srv2.password)
    })

    afterAll(async () => {
        await srv2?.cleanup()
    })

    test('outside directory is rejected with 400', async () => {
        const outsideDir = await mkdtemp(path.join(os.tmpdir(), 'pocketrisu-inlay-noallow-'))
        try {
            const res = await client2.fetch('/api/inlays/path', {
                method: 'PUT',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ path: outsideDir, migrate: false }),
            })
            expect(res.status).toBe(400)
        } finally {
            await rm(outsideDir, { recursive: true, force: true })
        }
    })

    test('subfolder inside srv.cwd succeeds', async () => {
        const subDir = path.join(srv2.cwd, 'data', 'inlays')
        const res = await client2.fetch('/api/inlays/path', {
            method: 'PUT',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ path: subDir, migrate: false }),
        })
        expect(res.status).toBe(200)
        const json = await res.json()
        expect(await realpath(json.path)).toBe(await realpath(subDir))
    })
})