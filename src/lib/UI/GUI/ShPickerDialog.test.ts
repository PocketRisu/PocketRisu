// @vitest-environment happy-dom

import { expect, it, vi } from 'vitest'
import { createRawSnippet, mount, unmount } from 'svelte'
import ShPickerDialog from './ShPickerDialog.svelte'

vi.mock('src/lang', () => ({ language: { close: 'Close' } }))

it('labels the picker and lets the IME consume Escape before dismissing', async () => {
    const target = document.createElement('div')
    document.body.append(target)
    const close = vi.fn()
    const children = createRawSnippet(() => ({ render: () => '<input placeholder="Search">' }))
    const component = mount(ShPickerDialog, { target, props: { title: 'Personas', close, children } })
    try {
        const dialog = target.querySelector('[role="dialog"]')!
        await vi.waitFor(() => {
            const title = dialog.getAttribute('aria-labelledby')!
            expect(document.getElementById(title)?.textContent).toBe('Personas')
        })
        const search = dialog.querySelector('input')!
        search.focus()
        const escape = (isComposing: boolean) => search.dispatchEvent(new KeyboardEvent('keydown', {
            key: 'Escape', isComposing, bubbles: true, cancelable: true,
        }))
        escape(true)
        expect(close).not.toHaveBeenCalled()
        escape(false)
        await vi.waitFor(() => expect(close).toHaveBeenCalledTimes(1))
    } finally {
        await unmount(component)
        target.remove()
    }
})
