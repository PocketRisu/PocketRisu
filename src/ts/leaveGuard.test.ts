import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { writable } from 'svelte/store'

const confirm = vi.fn()
const report = vi.fn()
const loaded = writable(false)
const alert = writable({ type: 'none' })
const db = { confirmOnLeave: false }
vi.mock('./alert', () => ({ alertConfirm: confirm, alertError: report }))
vi.mock('src/lang', () => ({ language: { confirmLeavePage: 'leave?', errors: { persistFailureTitle: 'save failed' } } }))
vi.mock('./stores.svelte', () => ({ loadedStore: loaded, alertStore: alert, DBState: { db } }))

const { initLeaveGuard } = await import('./leaveGuard')
let pending = false
const flush = vi.fn()
const back = vi.spyOn(history, 'back').mockImplementation(() => {})
const pointer = () => window.dispatchEvent(new Event('pointerdown'))
function beforeUnload() {
    const event = new Event('beforeunload', { cancelable: true })
    window.dispatchEvent(event)
    return event.defaultPrevented
}
async function pop() {
    history.replaceState({ original: true }, '')
    window.dispatchEvent(new PopStateEvent('popstate', { state: history.state }))
    await new Promise(resolve => setTimeout(resolve, 0))
}

describe('leave confirmation and pending server edits', () => {
    beforeAll(() => { initLeaveGuard(() => pending, flush) })
    afterAll(() => { back.mockRestore() })
    beforeEach(() => {
        vi.clearAllMocks()
        pending = false
        db.confirmOnLeave = false
        alert.set({ type: 'none' })
        loaded.set(true)
        history.replaceState({ original: true }, '')
        pointer()
    })
    it('is opt-in on a clean page and still protects edits before the save finishes', () => {
        expect(beforeUnload()).toBe(false)
        expect(history.state).toEqual({ original: true })
        pending = true
        expect(beforeUnload()).toBe(true)
        pending = false
        expect(beforeUnload()).toBe(false)
    })
    it('arms only after load, preserves state and stays on cancel without stacking guards', async () => {
        db.confirmOnLeave = true
        loaded.set(false)
        pointer()
        expect(beforeUnload()).toBe(false)
        expect(history.state.risuLeaveGuard).toBeUndefined()
        loaded.set(true)
        pointer()
        const count = history.length
        pointer()
        expect(history.length).toBe(count)
        expect(beforeUnload()).toBe(true)
        confirm.mockResolvedValueOnce(false)
        await pop()
        expect(confirm).toHaveBeenCalledOnce()
        expect(back).not.toHaveBeenCalled()
        expect(history.state).toEqual({ original: true, risuLeaveGuard: true })
    })
    it('does not replace an active dialog', async () => {
        db.confirmOnLeave = true
        pointer()
        alert.set({ type: 'progress' })
        await pop()
        expect(confirm).not.toHaveBeenCalled()
        expect(history.state.risuLeaveGuard).toBe(true)
    })
    it('keeps the page open if flushing fails or newer edits arrive', async () => {
        db.confirmOnLeave = pending = true
        pointer()
        confirm.mockResolvedValue(true)
        flush.mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce(true)
        await pop()
        expect(report).toHaveBeenCalledWith('save failed')
        await pop()
        expect(report).toHaveBeenCalledTimes(2)
        expect(back).not.toHaveBeenCalled()
        expect(history.state.risuLeaveGuard).toBe(true)
    })
    it('flushes then navigates once without a second browser prompt', async () => {
        db.confirmOnLeave = pending = true
        pointer()
        confirm.mockResolvedValue(true)
        flush.mockImplementationOnce(async () => { pending = false; return true })
        await pop()
        expect(flush).toHaveBeenCalledOnce()
        expect(back).toHaveBeenCalledOnce()
        expect(beforeUnload()).toBe(false)
    })
})
