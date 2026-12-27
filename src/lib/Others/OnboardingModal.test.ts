import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import { afterEach, expect, test, vi } from 'vitest'
import { createOnboarding, createOnboardingQuestion } from 'src/ts/onboarding'
import OnboardingModal from './OnboardingModal.svelte'

const state = vi.hoisted(() => ({ db: { characters: [] as any[] } }))
vi.mock('src/ts/stores.svelte', () => ({
    DBState: state,
    selectedCharID: writable(0),
    ReloadGUIPointer: writable(0),
    holdChatEditorOverlay: () => () => {},
}))
vi.mock('src/ts/gui/colorscheme', () => ({ ColorSchemeTypeStore: writable('dark') }))
vi.mock('src/ts/util', () => ({ parseKeyValue: () => [] }))
vi.mock('src/lang', () => ({
    language: { onboardingDone: 'Done', onboardingSkip: 'Skip', onboardingRequiredMissing: 'Required' },
}))
// Sanitization and live CBS are tested with both real parsers in onboarding.test.ts.
vi.mock('src/ts/parser/parser.svelte', () => ({
    parseOnboardingHTML: async (data: string) => data,
    resolveInlayPlaceholders: vi.fn(),
}))

let instance: ReturnType<typeof mount>
afterEach(async () => {
    if (instance) await unmount(instance)
    document.body.replaceChildren()
})

async function open(html = '', { preview = false, fullCustomHTML = false } = {}) {
    const chat = { scriptstate: {} as Record<string, string>, onboardingDone: false }
    const char = {
        chatPage: 0, chats: [chat, { scriptstate: {}, onboardingDone: false }],
        onboarding: {
            ...createOnboarding(), mode: html ? 'html' : 'form', html, fullCustomHTML,
            questions: [{ ...createOnboardingQuestion(), varName: 'role', required: true, options: [{ label: 'Mage', value: 'mage' }] }],
        },
    }
    state.db.characters = [char]
    const onclose = vi.fn()
    instance = mount(OnboardingModal, { target: document.body, props: { preview, onclose } })
    await tick()
    const dialog = document.querySelector('dialog')!
    const click = async (label: string) => {
        const button = Array.from(dialog.querySelectorAll('button')).find(b => b.textContent.trim() === label)
        expect(button, label).toBeDefined()
        button!.click()
        await tick()
    }
    return { chat, char, dialog, click, onclose }
}

test('required choices block completion and form answers are committed only on Done', async () => {
    const { chat, dialog, click, onclose } = await open()
    await click('Done')
    expect(dialog.textContent).toContain('Required')
    expect(onclose).not.toHaveBeenCalled()
    await click('Mage')
    expect(chat.scriptstate).toEqual({})
    await click('Done')
    expect(onclose).toHaveBeenCalledOnce()
    expect(chat).toEqual({ scriptstate: { $role: 'mage' }, onboardingDone: true })
})

test('Skip dismisses the banner without saving pending form choices', async () => {
    const { chat, click } = await open()
    await click('Mage')
    await click('Skip')
    expect(chat).toEqual({ scriptstate: {}, onboardingDone: true })
})

test('a stale form cannot apply answers after a chat switch', async () => {
    const { char, click } = await open()
    await click('Mage')
    char.chatPage = 1
    await click('Done')
    for (const chat of char.chats) expect(chat).toEqual({ scriptstate: {}, onboardingDone: false })
})

const custom = '<button risu-change-var-name="skills" risu-change-var-value="magic" risu-change-var-mode="toggle">Magic</button>' +
    '<input risu-change-var-name="name"><button risu-onboarding-action="close">Back</button>'

test.each([true, false])('HTML updates are immediate only outside preview (preview=%s)', async preview => {
    const { chat, dialog, click, onclose } = await open(custom, { preview })
    await vi.waitFor(() => expect(dialog.querySelector('input')).toBeTruthy())
    await click('Magic')
    const input = dialog.querySelector('input')!
    input.value = '한글'
    input.dispatchEvent(new Event('input', { bubbles: true }))
    expect(chat.scriptstate).toEqual(preview ? {} : { $skills: '["magic"]', $name: '한글' })
    await click('Back')
    expect(onclose).toHaveBeenCalledOnce()
    expect(chat.onboardingDone).toBe(false)
})

test('custom HTML without actions keeps fallback controls and saves live input even on Skip', async () => {
    const { chat, dialog, click, onclose } = await open(`
        <input type="checkbox" risu-change-var-name="bonus" risu-change-var-value="on">
        <input type="radio" risu-change-var-name="role" value="mage">
        <select risu-change-var-name="gear"><option>axe</option><option>orb</option></select>
        <textarea risu-change-var-name="note"></textarea>
    `, { fullCustomHTML: true })
    await vi.waitFor(() => expect(dialog.querySelector('textarea')).toBeTruthy())
    const checkbox = dialog.querySelector<HTMLInputElement>('[type=checkbox]')!
    checkbox.click()
    expect(chat.scriptstate.$bonus).toBe('on')
    checkbox.click()
    dialog.querySelector<HTMLInputElement>('[type=radio]')!.click()
    const gear = dialog.querySelector('select')!
    gear.value = 'orb'
    gear.dispatchEvent(new Event('change', { bubbles: true }))
    const note = dialog.querySelector('textarea')!
    note.value = '별빛'
    note.dispatchEvent(new Event('input', { bubbles: true }))
    expect(chat.onboardingDone).toBe(false)
    await click('Skip')
    expect(chat.scriptstate).toEqual({ $bonus: '0', $role: 'mage', $gear: 'orb', $note: '별빛' })
    expect(chat.onboardingDone).toBe(true)
    expect(onclose).toHaveBeenCalledOnce()
})

test('a nested click can set a variable and finish a custom layout in one action', async () => {
    const { chat, dialog, onclose } = await open(
        '<button risu-change-var-name="role" risu-change-var-value="mage" risu-onboarding-action="done"><b>Mage</b></button>',
        { fullCustomHTML: true },
    )
    await vi.waitFor(() => expect(dialog.querySelectorAll('button')).toHaveLength(1))
    dialog.querySelector('b')!.click()
    expect(chat).toEqual({ scriptstate: { $role: 'mage' }, onboardingDone: true })
    expect(onclose).toHaveBeenCalledOnce()
})
