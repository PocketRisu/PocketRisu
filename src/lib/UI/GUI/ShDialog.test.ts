// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createRawSnippet, mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import dialogTestHarness from './dialogTestHarness.svelte'

const mountedComponents: unknown[] = []

function textSnippet(text: string) {
    return createRawSnippet(() => ({ render: () => `<p>${text}</p>` }))
}

function renderHarness(kind: 'dialog' | 'alertDialog' | 'loadingDialog', props: Record<string, unknown> = {}) {
    const target = document.createElement('div')
    document.body.appendChild(target)
    const open = writable(true)
    const component = mount(dialogTestHarness, {
        target,
        props: { kind, open, ...props },
    })
    mountedComponents.push(component)
    return open
}

// bits-ui keeps dialog content mounted until exit animations finish, gating
// completion on window.requestAnimationFrame. A backgrounded Tauri WKWebView
// pauses rAF, so a regression to the rAF-gated teardown reproduces the live
// "dialog stuck open forever" bug only while rAF never invokes callbacks.
function freezeRequestAnimationFrame() {
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation(() => 0)
    vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {})
}

async function bodyStyleIsRestored() {
    // bits-ui restores body scroll lock through a setTimeout(~24ms) cleanup, not rAF
    await new Promise((resolve) => setTimeout(resolve, 60))
    await tick()
    expect(document.body.style.overflow).not.toBe('hidden')
    expect(document.body.style.pointerEvents).not.toBe('none')
}

beforeEach(() => freezeRequestAnimationFrame())

afterEach(async () => {
    const components = mountedComponents.splice(0)
    await Promise.all(components.map((component) => unmount(component as never)))
    document.body.removeAttribute('style')
    document.body.replaceChildren()
    vi.restoreAllMocks()
})

describe.each([
    ['ShDialog', 'dialog', 'dialog'],
    ['ShAlertDialog', 'alertDialog', 'alertdialog'],
    ['ShLoadingDialog', 'loadingDialog', 'dialog'],
] as const)('%s', (_name, kind, role) => {
    it('unmounts from document.body when open flips to false with requestAnimationFrame paused', async () => {
        const open = renderHarness(kind, { children: textSnippet('body text') })
        await tick()

        expect(document.querySelector(`[role="${role}"]`)).not.toBeNull()

        open.set(false)
        await tick()

        expect(document.querySelector(`[role="${role}"]`)).toBeNull()
        expect(document.body.textContent).not.toContain('body text')
        await bodyStyleIsRestored()
    })

    it('locks scrolling while open and leaves document.body interactive after close', async () => {
        const open = renderHarness(kind)
        await tick()

        expect(document.body.style.overflow).toBe('hidden')

        open.set(false)
        await tick()

        await bodyStyleIsRestored()
    })
})

it('ShDialog closes through bits-ui escape path while requestAnimationFrame is paused', async () => {
    const onOpenChange = vi.fn()
    const open = renderHarness('dialog', { children: textSnippet('esc me'), onOpenChange, closeOnEscape: true })
    await tick()

    const content = document.querySelector('[role="dialog"]')
    expect(content).not.toBeNull()

    content!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))
    await tick()

    expect(onOpenChange).toHaveBeenCalledWith(false)
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    open.set(false)
    await tick()
    await bodyStyleIsRestored()
})
