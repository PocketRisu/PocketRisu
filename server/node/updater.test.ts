import { describe, it, expect } from 'vitest'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const updater = require('../../scripts/updater.cjs') as {
    getPlatformSuffix: (platform?: string, rawArch?: string) => string | null
    getCustomBackupKeepEntry: (rootDir?: string, onError?: (msg: string) => void) => string | null
    getCustomInlayKeepEntry: (rootDir?: string, onError?: (msg: string) => void) => string | null
}

describe('scripts/updater.cjs (#113, #126)', () => {
    it('maps only supported desktop/server platforms and rejects android/unknown (#113)', () => {
        expect(updater.getPlatformSuffix('android', 'arm64')).toBeNull()
        expect(updater.getPlatformSuffix('android', 'x64')).toBeNull()
        expect(updater.getPlatformSuffix('freebsd', 'x64')).toBeNull()
        expect(updater.getPlatformSuffix('linux', 'ia32')).toBeNull()
        expect(updater.getPlatformSuffix('linux', 'arm')).toBeNull()

        expect(updater.getPlatformSuffix('linux', 'arm64')).toBe('linux-arm64')
        expect(updater.getPlatformSuffix('linux', 'x64')).toBe('linux-x64')
        expect(updater.getPlatformSuffix('darwin', 'arm64')).toBe('macos-arm64')
        expect(updater.getPlatformSuffix('win32', 'x64')).toBe('win-x64')
    })

    it('preserves custom in-tree backup and inlay directory markers and ignores external/default ones (#126)', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-'))
        const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-out-'))
        try {
            fs.mkdirSync(path.join(root, 'save'), { recursive: true })
            const backupMarker = path.join(root, 'save', '__backup_path')
            const inlayMarker = path.join(root, 'save', '__inlay_path')
            const failOnError = (msg: string) => { throw new Error(`unexpected error: ${msg}`) }

            // In-tree custom directories -> top-level segment preserved
            fs.writeFileSync(backupMarker, path.join(root, 'my-backups', 'nested'), 'utf-8')
            fs.writeFileSync(inlayMarker, path.join(root, 'data', 'inlays'), 'utf-8')
            expect(updater.getCustomBackupKeepEntry(root, failOnError)).toBe('my-backups')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBe('data')

            // Default save/inlays -> null (save/ is already preserved)
            fs.writeFileSync(inlayMarker, path.join(root, 'save', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            // Outside root -> null (updater never touches outside paths)
            fs.writeFileSync(backupMarker, outside, 'utf-8')
            fs.writeFileSync(inlayMarker, path.join(outside, 'inlays'), 'utf-8')
            expect(updater.getCustomBackupKeepEntry(root, failOnError)).toBeNull()
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            // Managed app folder -> invokes error handler
            const errors: string[] = []
            fs.writeFileSync(inlayMarker, path.join(root, 'server', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, (m: string) => errors.push(m))).toBeNull()
            expect(errors.length).toBe(1)
        } finally {
            fs.rmSync(root, { recursive: true, force: true })
            fs.rmSync(outside, { recursive: true, force: true })
        }
    })

    it('rejects relative paths, .. traversal, and control characters', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-sec-'))
        try {
            fs.mkdirSync(path.join(root, 'save'), { recursive: true })
            const marker = path.join(root, 'save', '__inlay_path')
            const failOnError = (msg: string) => { throw new Error(`unexpected error: ${msg}`) }

            // Relative path -> null
            fs.writeFileSync(marker, 'data/inlays', 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            // Traversal segments -> null
            fs.writeFileSync(marker, path.join(root, '..', 'escaped', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            // Control characters -> null
            fs.writeFileSync(marker, `${root}/data/\x00inlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            fs.writeFileSync(marker, `${root}/data/\ninlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            fs.writeFileSync(marker, `${root}/data/\x7finlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, failOnError)).toBeNull()

            // Absolute path to managed root -> error handler
            const errors: string[] = []
            fs.writeFileSync(marker, path.join(root, 'dist', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, (m: string) => errors.push(m))).toBeNull()
            expect(errors.length).toBe(1)
        } finally {
            fs.rmSync(root, { recursive: true, force: true })
        }
    })

    it('rejects symlink loop returning null', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-loop-'))
        try {
            fs.mkdirSync(path.join(root, 'save'), { recursive: true })
            const marker = path.join(root, 'save', '__inlay_path')
            const linkPath = path.join(root, 'loop-link')
            let hasSymlink = false
            try {
                fs.symlinkSync(linkPath, linkPath)
                hasSymlink = true
            } catch (err: any) {
                if (err?.code !== 'EPERM' && err?.code !== 'EACCES') throw err
            }
            if (hasSymlink) {
                fs.writeFileSync(marker, path.join(linkPath, 'inlays'), 'utf-8')
                expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()
            }
        } finally {
            fs.rmSync(root, { recursive: true, force: true })
        }
    })

    it('rejects symlink inside root pointing to a managed folder or outside root', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-sym-'))
        const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-sym-out-'))
        try {
            fs.mkdirSync(path.join(root, 'save'), { recursive: true })
            const marker = path.join(root, 'save', '__inlay_path')
            fs.mkdirSync(path.join(root, 'server'), { recursive: true })

            const linkPath = path.join(root, 'data-link')
            const targetManaged = path.join(root, 'server')
            let hasSymlink = false
            try {
                fs.symlinkSync(targetManaged, linkPath)
                hasSymlink = true
            } catch (err: any) {
                if (err?.code !== 'EPERM' && err?.code !== 'EACCES') throw err
            }

            if (hasSymlink) {
                fs.writeFileSync(marker, path.join(linkPath, 'inlays'), 'utf-8')
                const errors: string[] = []
                expect(updater.getCustomInlayKeepEntry(root, (m: string) => errors.push(m))).toBeNull()
                expect(errors.length).toBe(1)
            }

            const linkOut = path.join(root, 'out-link')
            let hasOutSymlink = false
            try {
                fs.symlinkSync(outside, linkOut)
                hasOutSymlink = true
            } catch (err: any) {
                if (err?.code !== 'EPERM' && err?.code !== 'EACCES') throw err
            }

            if (hasOutSymlink) {
                fs.writeFileSync(marker, path.join(linkOut, 'inlays'), 'utf-8')
                expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()
            }
        } finally {
            fs.rmSync(root, { recursive: true, force: true })
            fs.rmSync(outside, { recursive: true, force: true })
        }
    })
})
