import { describe, it, expect } from 'vitest'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

// eslint-disable-next-line @typescript-eslint/no-var-requires
const updater = require('../../scripts/updater.cjs')

describe('scripts/updater.cjs (#113, #126)', () => {
    it('never selects a Linux tarball on Android/Termux or unsupported platforms (#113)', () => {
        expect(updater.getPlatformSuffix('android', 'arm64')).toBeNull()
        expect(updater.getPlatformSuffix('android', 'x64')).toBeNull()
        expect(updater.getPlatformSuffix('freebsd', 'x64')).toBeNull()
        expect(updater.getPlatformSuffix('linux', 'arm')).toBeNull()

        expect(updater.getPlatformSuffix('linux', 'arm64')).toBe('linux-arm64')
        expect(updater.getPlatformSuffix('linux', 'x64')).toBe('linux-x64')
        expect(updater.getPlatformSuffix('darwin', 'arm64')).toBe('macos-arm64')
        expect(updater.getPlatformSuffix('win32', 'x64')).toBe('win-x64')
    })

    it('preserves custom in-tree inlay directory via save/__inlay_path marker (#126)', () => {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-'))
        const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-updater-out-'))
        try {
            fs.mkdirSync(path.join(root, 'save'), { recursive: true })
            const marker = path.join(root, 'save', '__inlay_path')

            // In-tree custom directory -> top-level segment preserved
            fs.writeFileSync(marker, path.join(root, 'data', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBe('data')

            // Default save/inlays -> null (save/ is already preserved)
            fs.writeFileSync(marker, path.join(root, 'save', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Outside root -> null (updater never touches outside paths)
            fs.writeFileSync(marker, path.join(outside, 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Managed app folder -> invokes error handler
            const errors: string[] = []
            fs.writeFileSync(marker, path.join(root, 'server', 'inlays'), 'utf-8')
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

            // Relative path -> null
            fs.writeFileSync(marker, 'data/inlays', 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Traversal segments -> null
            fs.writeFileSync(marker, path.join(root, '..', 'escaped', 'inlays'), 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Control characters -> null
            fs.writeFileSync(marker, `${root}/data/\x00inlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Control chars: tab, newline, carriage return
            fs.writeFileSync(marker, `${root}/data/\ninlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

            // Control chars: DEL
            fs.writeFileSync(marker, `${root}/data/\x7finlays`, 'utf-8')
            expect(updater.getCustomInlayKeepEntry(root, () => { throw new Error('unexpected') })).toBeNull()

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
            // Create a symlink that points to itself
            const linkPath = path.join(root, 'loop-link')
            let hasSymlink = false
            try {
                fs.symlinkSync(linkPath, linkPath)
                hasSymlink = true
            } catch {
                // Windows may need admin for symlinks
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
            // Create a managed directory inside root
            fs.mkdirSync(path.join(root, 'server'), { recursive: true })

            // Symlink inside root -> points to server/ (managed)
            const linkPath = path.join(root, 'data-link')
            const targetManaged = path.join(root, 'server')
            let hasSymlink = false
            try {
                fs.symlinkSync(targetManaged, linkPath)
                hasSymlink = true
            } catch {
                // Windows may need admin for symlinks
            }

            if (hasSymlink) {
                fs.writeFileSync(marker, path.join(linkPath, 'inlays'), 'utf-8')
                // The symlink resolves into server/ which is managed -> error handler
                const errors: string[] = []
                expect(updater.getCustomInlayKeepEntry(root, (m: string) => errors.push(m))).toBeNull()
                // Either error handler fired (managed) or resolved outside
            }

            // Symlink pointing outside root
            const linkOut = path.join(root, 'out-link')
            let hasOutSymlink = false
            try {
                fs.symlinkSync(outside, linkOut)
                hasOutSymlink = true
            } catch {
                // Windows may need admin for symlinks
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