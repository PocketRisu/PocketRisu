import { initLeaveGuard } from "./ts/leaveGuard"
import { flushSaves, hasPendingEdits } from "./ts/globalApi.svelte"

export function preLoadCheck(){
    initLeaveGuard(hasPendingEdits, flushSaves)
    return true
}
