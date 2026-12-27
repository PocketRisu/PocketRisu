import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import { expect, test, vi } from 'vitest'
import type { character, CharacterOnboarding, Chat } from 'src/ts/storage/database.svelte'
import { parseOnboardingHTML, resolveInlayPlaceholders } from 'src/ts/parser/parser.svelte'
import OnboardingFloatingButton from './OnboardingFloatingButton.svelte'

vi.mock('src/lang', () => ({ language: { onboarding: 'Onboarding' } }))
vi.mock('src/ts/stores.svelte', () => ({ ReloadGUIPointer: writable(0) }))
vi.mock('src/ts/parser/parser.svelte', () => ({
    parseOnboardingHTML: vi.fn(),
    resolveInlayPlaceholders: vi.fn(),
}))

test('the floating button ignores stale renders and falls back to the default control for blank HTML', async () => {
    const chat: Chat = { name: 'Chat', note: '', message: [], localLore: [], scriptstate: { $role: 'warrior' } }
    const char = $state({ chatPage: 0, chats: [chat] } as character)
    const onboarding = $state<CharacterOnboarding>({
        enabled: true, mode: 'html', questions: [], floatingButton: true, floatingButtonHTML: '{{getvar::role}}',
    })
    let finishFirst: (html: string) => void
    const slow = new Promise<string>(resolve => { finishFirst = resolve })
    vi.mocked(parseOnboardingHTML).mockReturnValueOnce(slow).mockResolvedValueOnce('<b>Mage</b>')
    const target = document.createElement('div')
    const onclick = vi.fn()
    const view = mount(OnboardingFloatingButton, { target, props: { char, onboarding, onclick } })
    try {
        await tick()
        expect(parseOnboardingHTML).toHaveBeenCalledOnce()
        char.chats[0].scriptstate.$role = 'mage'
        await vi.waitFor(() => expect(target.textContent).toBe('Mage'))
        finishFirst('<b>Warrior</b>')
        await slow
        await tick()
        expect(target.textContent).toBe('Mage')
        expect(resolveInlayPlaceholders).toHaveBeenCalledOnce()
        target.querySelector('[role=button]')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
        expect(onclick).toHaveBeenCalledOnce()

        onboarding.floatingButtonHTML = '  '
        await tick()
        target.querySelector<HTMLButtonElement>('button[aria-label="Onboarding"]')!.click()
        expect(onclick).toHaveBeenCalledTimes(2)
    } finally {
        await unmount(view)
    }
})
