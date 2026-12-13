// @vitest-environment happy-dom

import { expect, it, vi } from 'vitest'
import { mount, unmount } from 'svelte'
import PromptDiffModal from './PromptDiffModal.svelte'

const db = vi.hoisted(() => ({
    botPresets: [
        { name: 'Legacy' },
        { name: 'Current', promptTemplate: [{ type: 'plain', text: 'Only in current' }] },
    ],
    promptDiffPrefs: undefined,
}))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => db }))
vi.mock('src/lang', () => ({ language: { showPromptComparison: 'Compare', close: 'Close' } }))

it('compares a preset without a prompt template and keeps it unchanged on Escape', async () => {
    const onClose = vi.fn()
    const target = document.createElement('div')
    document.body.append(target)
    const component = mount(PromptDiffModal, { target, props: { firstPresetId: 0, secondPresetId: 1, onClose } })
    try {
        await vi.waitFor(() => expect(target.textContent).toContain('Only in current'))
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }))
        await vi.waitFor(() => expect(onClose).toHaveBeenCalledTimes(1))
        expect(db.promptDiffPrefs).toMatchObject({ formatStyle: 'raw' })
        expect(db.botPresets[0]).not.toHaveProperty('promptTemplate')
    } finally {
        await unmount(component)
        target.remove()
    }
})
