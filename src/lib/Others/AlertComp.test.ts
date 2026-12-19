// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { mount, tick, unmount } from 'svelte'
import AlertComp from './AlertComp.svelte'
import { alertStore } from 'src/ts/stores.svelte'

// stores.svelte runs a top-level module-update $effect that reaches
// getCurrentCharacter() through a database<->stores import cycle; under Vitest's
// SSR transform the cycle is not yet initialized when the first component mounts.
// The effect is irrelevant to alert dialogs, so neutralize just moduleUpdate().
vi.mock('../../ts/process/modules', async (importOriginal) => ({
    ...(await importOriginal<Record<string, unknown>>()),
    moduleUpdate: () => {},
}))

const mounted: unknown[] = []

async function mountAlertComp() {
    const target = document.createElement('div')
    document.body.appendChild(target)
    mounted.push(mount(AlertComp, { target }))
    await tick()
}

function footerConfirmButton() {
    const footer = document.querySelector('[role="dialog"] .flex.flex-col-reverse')
    expect(footer).not.toBeNull()
    const buttons = footer!.querySelectorAll('button')
    return buttons[buttons.length - 1] as HTMLButtonElement
}

beforeEach(() => {
    vi.useFakeTimers()
})

afterEach(async () => {
    alertStore.set({ type: 'none', msg: '' })
    await Promise.all(mounted.splice(0).map((component) => unmount(component as never)))
    // bits-ui's body-scroll-lock schedules a 24ms cleanup setTimeout on unmount;
    // flush it before happy-dom tears down `document`.
    await vi.runOnlyPendingTimersAsync()
    vi.useRealTimers()
    document.body.removeAttribute('style')
    document.body.replaceChildren()
})

describe('AlertComp input dialog secret handling', () => {
    it('shows only the prompt, never the submitted password, while the dialog closes', async () => {
        alertStore.set({ type: 'input', msg: 'Input your password', hideText: true, defaultValue: '' })
        await mountAlertComp()

        const dialog = document.querySelector('[role="dialog"]')
        expect(dialog).not.toBeNull()
        expect(dialog!.textContent).toContain('Input your password')

        const input = dialog!.querySelector('input') as HTMLInputElement
        expect(input.type).toBe('password')

        input.value = 'cua-test-pass'
        input.dispatchEvent(new Event('input', { bubbles: true }))
        await tick()

        footerConfirmButton().click()
        await tick()

        expect(get(alertStore)).toMatchObject({ type: 'none', msg: 'cua-test-pass' })
        // the plaintext secret must never reach rendered text / the DOM tree
        expect(document.body.textContent).not.toContain('cua-test-pass')
        expect(document.querySelectorAll('[role="dialog"] p').length).toBe(0)
    })

    it('renders no prompt paragraph once the store transitions to none with the password in msg', async () => {
        alertStore.set({ type: 'input', msg: 'Input your password', hideText: true, defaultValue: '' })
        await mountAlertComp()

        // exact store state AlertComp leaves behind after a submit (before
        // alert.ts scrub): type none, msg holding the plaintext password
        alertStore.set({ type: 'none', msg: 'cua-test-pass' })
        await tick()

        expect(document.body.textContent).not.toContain('cua-test-pass')
        expect(document.body.textContent).not.toContain('Input your password')
    })

    it('keeps ordinary (non-hidden) input prompts visible in the paragraph', async () => {
        alertStore.set({ type: 'input', msg: 'Folder name', defaultValue: '' })
        await mountAlertComp()

        expect(document.querySelector('[role="dialog"] p')?.textContent).toBe('Folder name')

        alertStore.set({ type: 'none', msg: 'renamed' })
        await tick()
        expect(document.body.textContent).not.toContain('renamed')
    })
})
