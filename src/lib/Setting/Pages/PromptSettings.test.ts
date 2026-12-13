import { expect, test, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { language } from 'src/lang'
import { DBState } from 'src/ts/stores.svelte'
import { tokenizePreset, type PromptItemPlain } from 'src/ts/process/prompt'
import PromptSettings from './PromptSettings.svelte'

vi.mock('src/ts/process/prompt', async importOriginal => ({
    ...await importOriginal<typeof import('src/ts/process/prompt')>(),
    tokenizePreset: vi.fn(),
}))

test('one count per mode, later items are reactive, and stale counts cannot overwrite edits', async () => {
    const plain = (text: string): PromptItemPlain => ({ type: 'plain', text, type2: 'normal', role: 'system' })
    DBState.db.promptTemplate = [plain('first'), plain('old')]
    let finish!: (count: number) => void
    vi.mocked(tokenizePreset).mockImplementation(async (items, approximate) => {
        if ((items[1] as PromptItemPlain).text === 'old') return new Promise<number>(resolve => { finish = resolve })
        return approximate ? 42 : 43
    })
    const target = document.createElement('div')
    const component = mount(PromptSettings, { target, props: { mode: 'inline' } })
    try {
        await vi.waitFor(() => expect(tokenizePreset).toHaveBeenCalledTimes(1))
        const second = DBState.db.promptTemplate[1] as PromptItemPlain
        second.text = 'new'
        await vi.waitFor(() => expect(target.textContent).toContain('43 ' + language.exactTokens))
        finish(99)
        await tick()
        await tick()
        expect(target.textContent).toContain('42 ' + language.fixedTokens)
        expect(tokenizePreset).toHaveBeenCalledTimes(3)
    } finally {
        await unmount(component)
    }
})
