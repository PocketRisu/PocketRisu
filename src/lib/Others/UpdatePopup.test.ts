// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import UpdatePopup from './UpdatePopup.svelte'
import { updatePopupStore, selfUpdateProgressStore, type UpdateInfo } from 'src/ts/update'
import { openURL } from 'src/ts/globalApi.svelte'

vi.mock('../../ts/process/modules', async (importOriginal) => ({
    ...(await importOriginal<Record<string, unknown>>()),
    moduleUpdate: () => {},
}))

const mounted: unknown[] = []

async function mountPopup(info: UpdateInfo) {
    updatePopupStore.set(info)
    selfUpdateProgressStore.set(null)
    const target = document.createElement('div')
    document.body.append(target)
    mounted.push(mount(UpdatePopup, { target }))
    await tick()
}

beforeEach(() => {
    vi.useFakeTimers()
})

afterEach(async () => {
    vi.restoreAllMocks()
    updatePopupStore.set(null)
    selfUpdateProgressStore.set(null)
    await Promise.all(mounted.splice(0).map((component) => unmount(component as never)))
    // bits-ui's body-scroll-lock schedules a 24ms cleanup setTimeout on unmount;
    // flush it before happy-dom tears down `document`.
    await vi.runOnlyPendingTimersAsync()
    vi.useRealTimers()
    document.body.removeAttribute('style')
    document.body.replaceChildren()
})

const BASE_INFO: UpdateInfo = {
    currentVersion: '1.19.0',
    latestVersion: '1.20.0',
    hasUpdate: true,
    severity: 'optional',
    releaseUrl: 'https://github.com/PocketRisu/PocketRisu/releases/tag/v1.20.0',
    releaseName: 'PocketRisu v1.20.0',
    publishedAt: '2026-12-13T00:00:00Z',
    canSelfUpdate: false,
}

describe('UpdatePopup security hardening', () => {
    it('escapes HTML inside latestVersion and currentVersion before rendering updatePopupDesc', async () => {
        await mountPopup({
            ...BASE_INFO,
            latestVersion: '<img src=x onerror="alert(1)">',
            currentVersion: '<script>window.__xss=1</script>',
        })

        const dialog = document.querySelector('[role="dialog"]')!
        expect(dialog).not.toBeNull()
        expect(dialog.querySelectorAll('img, script')).toHaveLength(0)
        expect(dialog.textContent).toContain('<img src=x onerror="alert(1)">')
        expect(dialog.textContent).toContain('<script>window.__xss=1</script>')
    })

    it('opens valid http(s) releaseUrl with noopener,noreferrer and hides unsafe schemes', async () => {
        const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null)
        await mountPopup(BASE_INFO)

        const buttons = Array.from(document.querySelectorAll('[role="dialog"] button')) as HTMLButtonElement[]
        const viewBtn = buttons[buttons.length - 1]
        viewBtn.click()
        await tick()
        expect(openSpy).toHaveBeenCalledWith(BASE_INFO.releaseUrl, '_blank', 'noopener,noreferrer')

        openSpy.mockClear()
        await Promise.all(mounted.splice(0).map((component) => unmount(component as never)))
        await mountPopup({
            ...BASE_INFO,
            releaseUrl: 'javascript:alert(1)',
        })

        const dialogText = document.querySelector('[role="dialog"]')!.textContent || ''
        expect(dialogText).not.toContain('View Release')
        expect(dialogText).not.toContain('릴리스 보기')
        expect(openSpy).not.toHaveBeenCalled()
    })
})

describe('openURL protocol allowlist', () => {
    afterEach(() => {
        vi.restoreAllMocks()
    })

    it('allows https, http, and mailto with noopener,noreferrer and rejects unsafe or malformed URLs', () => {
        const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null)

        openURL('https://github.com/PocketRisu/PocketRisu')
        openURL('http://127.0.0.1:6001/')
        openURL('mailto:contact@pocketrisu.com')
        expect(openSpy).toHaveBeenCalledTimes(3)
        expect(openSpy).toHaveBeenNthCalledWith(1, 'https://github.com/PocketRisu/PocketRisu', '_blank', 'noopener,noreferrer')
        expect(openSpy).toHaveBeenNthCalledWith(2, 'http://127.0.0.1:6001/', '_blank', 'noopener,noreferrer')
        expect(openSpy).toHaveBeenNthCalledWith(3, 'mailto:contact@pocketrisu.com', '_blank', 'noopener,noreferrer')

        openSpy.mockClear()
        for (const bad of ['javascript:alert(1)', 'data:text/html,<script>alert(1)</script>', 'file:///etc/passwd', '/relative/path', 'not a url']) {
            openURL(bad)
        }
        expect(openSpy).not.toHaveBeenCalled()
    })
})
