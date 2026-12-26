import { get } from "svelte/store"
import { language } from "src/lang"
import { alertConfirm, alertError } from "./alert"
import { alertStore, DBState, loadedStore } from "./stores.svelte"

const GUARD_KEY = 'risuLeaveGuard'

// Set once the user confirms leaving, so the navigation that follows is not asked about again.
let leaving = false
let asking = false
let guardingHistory = false

let hasPendingEdits = () => false
let flushPendingEdits = async () => true

// A writer handoff has already accounted for pending edits. An update may
// bypass the optional page-leave question only when there are no such edits.
export function reloadAfterConfirmation({ editsHandled = false } = {}){
    leaving = editsHandled || !hasPendingEdits()
    location.reload()
}

function guardEnabled(){
    return get(loadedStore) && !!DBState.db?.confirmOnLeave
}

function onGuardEntry(){
    return !!history.state?.[GUARD_KEY]
}

// The back button pops this extra entry first, which fires popstate instead of leaving the page.
function pushGuard(){
    if(onGuardEntry()){
        guardingHistory = true
        return
    }
    history.pushState({ ...history.state, [GUARD_KEY]: true }, '')
    guardingHistory = true
}

// Chrome skips entries pushed without a user gesture when going back,
// so the guard is only pushed while handling user input.
function onUserInput(){
    // Taps on the confirm dialog itself are handled in onPopState
    if(asking){
        return
    }
    leaving = false
    if(guardEnabled()){
        pushGuard()
    }
}

async function onPopState(e:PopStateEvent){
    if(leaving || asking || !guardingHistory || e.state?.[GUARD_KEY]){
        return
    }
    guardingHistory = false
    if (!guardEnabled()) return
    if(get(alertStore).type !== 'none'){
        // Another alert is open, so asking would replace it. Stay on the page instead.
        pushGuard()
        return
    }

    asking = true
    try {
        if (await alertConfirm(language.confirmLeavePage)) {
            if (hasPendingEdits()) {
                const saved = await flushPendingEdits().catch(() => false)
                if (!saved || hasPendingEdits()) {
                    if (get(alertStore).type === 'none') alertError(language.errors.persistFailureTitle)
                    return
                }
            }
            leaving = true
            history.back()
        }
    } finally {
        asking = false
        if (!leaving) pushGuard()
    }
}

function onBeforeUnload(e:BeforeUnloadEvent){
    if(leaving){
        return
    }
    if(!guardEnabled() && !hasPendingEdits()){
        return
    }
    e.preventDefault()
    //legacy browser
    e.returnValue = true
}

export function initLeaveGuard(pending: () => boolean, flush: () => Promise<boolean>){
    hasPendingEdits = pending
    flushPendingEdits = flush
    window.addEventListener('beforeunload', onBeforeUnload)
    window.addEventListener('popstate', onPopState)
    window.addEventListener('pointerdown', onUserInput, { capture: true, passive: true })
    window.addEventListener('keydown', onUserInput, { capture: true, passive: true })
}
