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
})
