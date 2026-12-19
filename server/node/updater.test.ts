import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'
import { describe, expect, it } from 'vitest'

const require = createRequire(import.meta.url)
const {
    getPlatformSuffix,
    getCustomBackupKeepEntry,
    getCustomInlayKeepEntry,
} = require('../../scripts/updater.cjs') as {
    getPlatformSuffix: (platform?: string, rawArch?: string) => string | null
    getCustomBackupKeepEntry: (rootDir?: string) => string | null
    getCustomInlayKeepEntry: (rootDir?: string) => string | null
}

describe('scripts/updater.cjs', () => {
    it('maps only supported desktop/server platforms and rejects android/unknown', () => {
        expect(getPlatformSuffix('android', 'arm64')).toBeNull()
        expect(getPlatformSuffix('android', 'x64')).toBeNull()
        expect(getPlatformSuffix('freebsd', 'x64')).toBeNull()
        expect(getPlatformSuffix('linux', 'ia32')).toBeNull()
        expect(getPlatformSuffix('win32', 'x64')).toBe('win-x64')
        expect(getPlatformSuffix('darwin', 'arm64')).toBe('macos-arm64')
        expect(getPlatformSuffix('linux', 'arm64')).toBe('linux-arm64')
        expect(getPlatformSuffix('linux', 'x64')).toBe('linux-x64')
    })

    it('preserves custom in-tree backup and inlay directory markers and ignores external ones', () => {
        const root = mkdtempSync(path.join(tmpdir(), 'risu-updater-test-'))
        const outside = mkdtempSync(path.join(tmpdir(), 'risu-updater-out-'))
        try {
            mkdirSync(path.join(root, 'save'), { recursive: true })

            // In-tree custom paths preserve top-level folder
            writeFileSync(path.join(root, 'save', '__backup_path'), path.join(root, 'my-backups', 'nested'), 'utf-8')
            writeFileSync(path.join(root, 'save', '__inlay_path'), path.join(root, 'my-inlays'), 'utf-8')
            expect(getCustomBackupKeepEntry(root)).toBe('my-backups')
            expect(getCustomInlayKeepEntry(root)).toBe('my-inlays')

            // Outside-root paths return null (updater never touches them)
            writeFileSync(path.join(root, 'save', '__backup_path'), outside, 'utf-8')
            writeFileSync(path.join(root, 'save', '__inlay_path'), outside, 'utf-8')
            expect(getCustomBackupKeepEntry(root)).toBeNull()
            expect(getCustomInlayKeepEntry(root)).toBeNull()
        } finally {
            rmSync(root, { recursive: true, force: true })
            rmSync(outside, { recursive: true, force: true })
        }
    })
})
