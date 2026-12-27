<script lang="ts">
    // Character manager: the management surface for the sidebar rail.
    // Desktop: overlay above the chat (z-40, chat stays mounted). Mobile:
    // mounted inline in the characters tab (`inline`, search from the header).
    // See .agent/notes/character-manager-plan.md.
    import { onDestroy, onMount, untrack } from "svelte";
    import { v4 } from "uuid";
    import {
        ArchiveIcon, ArchiveRestoreIcon, ChevronDownIcon, DownloadIcon, EyeIcon, EyeOffIcon, FolderIcon, FolderPlusIcon,
        PinIcon, PinOffIcon, PlusIcon, RefreshCwIcon, SettingsIcon, SquareArrowOutUpRightIcon, TrashIcon, Undo2Icon, XIcon,
    } from "@lucide/svelte";
    import ShSearchInput from "src/lib/UI/GUI/ShSearchInput.svelte";
    import ShButton from "src/lib/UI/GUI/ShButton.svelte";
    import ShToggle from "src/lib/UI/GUI/ShToggle.svelte";
    import ShSwitch from "src/lib/UI/GUI/ShSwitch.svelte";
    import ShSelect from "src/lib/UI/GUI/ShSelect.svelte";
    import OptionInput from "src/lib/UI/GUI/OptionInput.svelte";
    import SettingTabs from "src/lib/UI/GUI/SettingTabs.svelte";
    import ShDropdownMenuItem from "src/lib/UI/GUI/ShDropdownMenuItem.svelte";
    import ShDropdownMenuSeparator from "src/lib/UI/GUI/ShDropdownMenuSeparator.svelte";
    import CharacterRow from "./CharacterRow.svelte";
    import CharacterOrderList from "./CharacterOrderList.svelte";
    import { createIncrementalList } from "src/lib/UI/incrementalList.svelte";
    import {
        DBState, openCharacterManager, folderSettingsTarget, selectedCharID, settingsOpen,
        SettingsMenuIndex, AccessibilitySubmenuIndex, MobileGUI, MobileGUIStack,
    } from "src/ts/stores.svelte";
    import { addCharacter, changeChar, getCharImage, removeChar } from "src/ts/characters";
    import { exportChar } from "src/ts/characterCards";
    import { activateCharacter, archiveCharacter, archiveCharacters, deleteTrashedCharacter, promptActivateCharacter, restoreTrashedCharacter, trashDeactivatedCharacter, type BulkArchiveOutcome } from "src/ts/characterArchive";
    import { checkCharOrder, forageStorage } from "src/ts/globalApi.svelte";
    import { alertConfirm, alertError, alertInput, alertSelect, notifySuccess } from "src/ts/alert";
    import { findCharacterIndexbyId } from "src/ts/util";
    import {
        buildGridSections, buildManagerEntries, buildMembershipSignature, buildSizeResponseSignature,
        formatEstimatedBytes, matchesFilter, matchesSearch, matchesUnused, parseStatsEpoch, parseStatsRevision,
        shouldDiscardActivityResponse, sortEntries,
        UNUSED_DAY_OPTIONS, type ManagerEntry, type ManagerFilter, type ManagerSort, type UnusedDays,
    } from "src/ts/characterManager";
    import {
        getCharacterActivityMutationRev, getKnownServerStatsEpoch, getKnownServerStatsRevision, syncServerStatsEpoch,
    } from "src/ts/storage/characterStatsRevision.svelte";
    import {
        createFolder, findPlacement, isFolderEntry, moveCharacterInFolder, moveCharacterToFolder,
        moveTopLevelEntry, rebuildOrder, removeFolderKeepItems, setHidden, setPinned, type OrderLayoutItem,
    } from "src/ts/characterOrder";
    import { folderDisplayMode, type folder } from "src/ts/storage/database.svelte";
    import { FOLDER_COLOR_CLASS, folderIconComponent } from "./folderIcons";
    import { language } from "src/lang";

    interface Props {
        inline?: boolean;
        /** Mobile header search; when given the manager hides its own search box. */
        externalSearch?: string;
    }

    let { inline = false, externalSearch }: Props = $props();

    type StatsLoadState = 'idle' | 'loading' | 'ready' | 'error';

    interface ActivityStatRow {
        chaId: string;
        archivedAt: number | null;
        recentActivity: number | null;
        unavailable?: string;
    }

    interface SizeStatRow {
        chaId: string;
        archivedAt: number | null;
        totalBytes: number | null;
        unavailable?: string;
    }

    let tab = $state(0); // 0 list, 1 trash, 2 grid
    let searchLocal = $state('');
    let sort = $state<ManagerSort>('order');
    let lastReadySort = $state<Exclude<ManagerSort, 'size'>>('order');
    let filter = $state<ManagerFilter>('all');
    let unusedDays = $state<UnusedDays>(0);
    let unusedDaysStr = $state('0');
    let includeNoHistory = $state(false);
    let unusedEvalNow = $state(Date.now());
    let selectMode = $state(false);
    let gridCompact = $state(loadGridCompact());
    let selectedIds = $state<Set<string>>(new Set());
    // A bulk trash / deactivation is running: its buttons stay disabled.
    let bulkBusy = $state(false);

    let activityState = $state<StatsLoadState>('idle');
    let activityById = $state<Map<string, number | null> | undefined>(undefined);
    let activityError = $state<string | null>(null);

    let sizeState = $state<StatsLoadState>('idle');
    let sizeById = $state<Map<string, number | null> | undefined>(undefined);
    let sizeError = $state<string | null>(null);

    let mounted = true;
    let activityReqSeq = 0;
    let sizeReqSeq = 0;
    let activityAbort: AbortController | null = null;
    let sizeAbort: AbortController | null = null;
    let appliedActivityEpoch: string | null = null;
    let appliedActivityRev: number | null = null;
    let appliedSizeEpoch: string | null = null;
    let appliedSizeRev: number | null = null;
    let revisionCheckInFlight = false;
    let revisionCheckCoalescing = false;
    let revisionCheckPending = false;
    let revisionCheckSeq = 0;
    let revisionCheckAbort: AbortController | null = null;
    const MAX_ACTIVITY_MISSING_RETRIES = 2;
    const MAX_STALE_STATS_RETRIES = 5;
    const ACTIVITY_RETRY_DELAY_MS = 1500;
    const SIZE_MISMATCH_RETRY_DELAYS_MS = [350, 700, 1200, 2000];
    const activityRetryCounts = new Map<string, number>();
    const activityRetryTimers = new Map<string, ReturnType<typeof setTimeout>>();
    let sizeRetryTimer: ReturnType<typeof setTimeout> | null = null;
    let lastSizeMembershipSig: string | null = null;
    let lastSeenActivityMutationRev = untrack(() => getCharacterActivityMutationRev());

    let search = $derived(externalSearch ?? searchLocal);
    let activityLoaded = $derived(activityById !== undefined);
    let effectiveSort = $derived<ManagerSort>(sort === 'size' && sizeById === undefined ? lastReadySort : sort);
    let membershipSig = $derived(buildMembershipSignature(DBState.db));
    let entries = $derived(buildManagerEntries(DBState.db, { activityById, sizeById }));
    let liveEntries = $derived([...entries.values()].filter((e) => !e.trashed));
    let trashEntries = $derived([...entries.values()].filter((e) => e.trashed).filter((e) => matchesSearch(e.name, search)));
    let baseVisible = $derived((e: ManagerEntry) => matchesSearch(e.name, search) && matchesFilter(e, filter));
    let visible = $derived((e: ManagerEntry) => baseVisible(e) && matchesUnused(e, unusedDays, includeNoHistory, unusedEvalNow));
    let unusedStats = $derived.by(() => {
        if (unusedDays === 0) return { matched: 0, excludedPinned: 0, excludedNoHistory: 0 };
        let matched = 0;
        let excludedPinned = 0;
        let excludedNoHistory = 0;
        for (const e of liveEntries) {
            if (!baseVisible(e)) continue;
            if (e.pinned) {
                excludedPinned++;
                continue;
            }
            if (!includeNoHistory && e.recentActivity === 0) {
                excludedNoHistory++;
                continue;
            }
            if (matchesUnused(e, unusedDays, includeNoHistory, unusedEvalNow)) {
                matched++;
            }
        }
        return { matched, excludedPinned, excludedNoHistory };
    });
    let flatList = $derived(sortEntries(liveEntries.filter(visible), effectiveSort, activityLoaded));
    // Grid tab: 'order' shows the rail as folder sections (empty folders only
    // while nothing narrows the view, so a new folder shows up right away);
    // other sorts have no sections and reuse flatList.
    let gridSections = $derived(effectiveSort === 'order'
        ? buildGridSections(DBState.db.characterOrder, entries, visible, search.length === 0 && filter === 'all' && unusedDays === 0)
        : []);
    let gridList = $derived(effectiveSort === 'order' ? gridSections.flatMap((s) => s.items) : flatList);
    let dragDisabled = $derived(sort !== 'order' || search.length > 0 || filter !== 'all' || unusedDays > 0 || selectMode);
    let activeChaId = $derived(DBState.db.characters[$selectedCharID]?.chaId);
    let folders = $derived(DBState.db.characterOrder.filter(isFolderEntry));

    function parseUnusedDays(raw: string): UnusedDays {
        const n = Number(raw);
        return (UNUSED_DAY_OPTIONS as readonly number[]).includes(n) ? (n as UnusedDays) : 0;
    }

    function onUnusedDaysChange(raw: string) {
        const next = parseUnusedDays(raw);
        unusedDaysStr = String(next);
        if (next !== unusedDays) {
            unusedDays = next;
            unusedEvalNow = Date.now();
            clearSelection();
        }
    }

    function onIncludeNoHistoryChange(next: boolean) {
        if (next !== includeNoHistory) {
            includeNoHistory = next;
            unusedEvalNow = Date.now();
            clearSelection();
        }
    }

    function isServerStatsNewer(
        baseEpoch: string | null,
        baseRev: number | null,
        respEpoch: string | null,
        respRev: number | null,
    ): boolean {
        if (respEpoch !== null && baseEpoch !== null && respEpoch !== baseEpoch) {
            return true;
        }
        if (respRev !== null && baseRev !== null && respRev > baseRev) {
            return true;
        }
        if (respRev !== null && baseRev === null && baseEpoch !== null && respEpoch === baseEpoch) {
            return true;
        }
        return false;
    }

    function reconcileAppliedStatsWithServer(
        targetEpoch: string | null,
        targetRev: number | null,
    ) {
        const activityStaleWhileReady =
            activityById !== undefined
            && isServerStatsNewer(appliedActivityEpoch, appliedActivityRev, targetEpoch, targetRev);
        const sizeStaleWhileReady =
            sizeById !== undefined
            && isServerStatsNewer(appliedSizeEpoch, appliedSizeRev, targetEpoch, targetRev);

        if (activityStaleWhileReady) {
            activityRetryCounts.clear();
            clearActivityRetryTimers();
            activityById = undefined;
            appliedActivityEpoch = null;
            appliedActivityRev = null;
            void fetchActivityStats(0);
        }

        if (sizeStaleWhileReady) {
            clearSizeRetryTimer();
            sizeAbort?.abort();
            sizeReqSeq++;
            sizeById = undefined;
            appliedSizeEpoch = null;
            appliedSizeRev = null;
            sizeState = 'idle';
            sizeError = null;
            if (sort === 'size') {
                void fetchSizeStats(0);
            }
        }
    }

    async function fetchActivityStats(staleRetryCount = 0) {
        const seq = ++activityReqSeq;
        const startMutationRev = getCharacterActivityMutationRev();
        const startKnownServerRev = getKnownServerStatsRevision();
        const startKnownServerEpoch = getKnownServerStatsEpoch();
        activityAbort?.abort();
        const controller = new AbortController();
        activityAbort = controller;
        activityState = 'loading';
        activityError = null;
        try {
            const res = await forageStorage.authFetch('/api/db/stats/characters?view=activity', {
                signal: controller.signal,
            }, true, false);
            if (!res.ok) throw new Error(`HTTP ${res.status}`);
            const data = await res.json() as { view?: string; epoch?: string; revision?: number; characters?: ActivityStatRow[] };
            if (!mounted || seq !== activityReqSeq) return;
            const respRev = parseStatsRevision(data?.revision)
                ?? parseStatsRevision(res.headers.get('x-character-stats-revision'));
            const respEpoch = parseStatsEpoch(data?.epoch)
                ?? parseStatsEpoch(res.headers.get('x-character-stats-epoch'));
            if (shouldDiscardActivityResponse({
                startMutationRev,
                currentMutationRev: getCharacterActivityMutationRev(),
                startKnownServerRev,
                currentKnownServerRev: getKnownServerStatsRevision(),
                responseRevision: respRev,
                startKnownServerEpoch,
                currentKnownServerEpoch: getKnownServerStatsEpoch(),
                responseEpoch: respEpoch,
            })) {
                if (staleRetryCount < MAX_STALE_STATS_RETRIES) {
                    void fetchActivityStats(staleRetryCount + 1);
                    return;
                }
                activityRetryCounts.clear();
                clearActivityRetryTimers();
                activityById = undefined;
                appliedActivityEpoch = null;
                appliedActivityRev = null;
                activityError = language.activityStatsLoadFailed;
                activityState = 'error';
                return;
            }
            syncServerStatsEpoch(respEpoch, respRev);
            const next = new Map<string, number | null>();
            for (const row of Array.isArray(data?.characters) ? data.characters : []) {
                if (typeof row?.chaId !== 'string' || !row.chaId) continue;
                const val = typeof row.recentActivity === 'number' && Number.isFinite(row.recentActivity)
                    ? row.recentActivity
                    : null;
                if (!next.has(row.chaId)) {
                    next.set(row.chaId, val);
                } else {
                    const prev = next.get(row.chaId);
                    if (prev === null || val === null) next.set(row.chaId, null);
                    else next.set(row.chaId, Math.max(prev, val));
                }
            }
            activityById = next;
            appliedActivityEpoch = respEpoch;
            appliedActivityRev = respRev;
            for (const id of next.keys()) {
                activityRetryCounts.delete(id);
                const timer = activityRetryTimers.get(id);
                if (timer !== undefined) {
                    clearTimeout(timer);
                    activityRetryTimers.delete(id);
                }
            }
            unusedEvalNow = Date.now();
            activityState = 'ready';
            reconcileAppliedStatsWithServer(respEpoch, respRev);
        } catch (err) {
            if (!mounted || seq !== activityReqSeq) return;
            if (controller.signal.aborted) return;
            activityError = err instanceof Error ? err.message : String(err);
            activityState = 'error';
        }
    }

    function clearSizeRetryTimer() {
        if (sizeRetryTimer !== null) {
            clearTimeout(sizeRetryTimer);
            sizeRetryTimer = null;
        }
    }

    async function fetchSizeStats(retryAttempt = 0, staleRetryCount = 0) {
        clearSizeRetryTimer();
        const seq = ++sizeReqSeq;
        const startMutationRev = getCharacterActivityMutationRev();
        const startKnownServerRev = getKnownServerStatsRevision();
        const startKnownServerEpoch = getKnownServerStatsEpoch();
        sizeAbort?.abort();
        const controller = new AbortController();
        sizeAbort = controller;
        sizeState = 'loading';
        sizeError = null;
        try {
            const res = await forageStorage.authFetch('/api/db/stats/characters?view=size', {
                signal: controller.signal,
            }, true, false);
            if (!res.ok) throw new Error(`HTTP ${res.status}`);
            const data = await res.json() as { view?: string; estimated?: boolean; epoch?: string; revision?: number; characters?: SizeStatRow[] };
            if (!mounted || seq !== sizeReqSeq) return;
            const respRev = parseStatsRevision(data?.revision)
                ?? parseStatsRevision(res.headers.get('x-character-stats-revision'));
            const respEpoch = parseStatsEpoch(data?.epoch)
                ?? parseStatsEpoch(res.headers.get('x-character-stats-epoch'));
            if (shouldDiscardActivityResponse({
                startMutationRev,
                currentMutationRev: getCharacterActivityMutationRev(),
                startKnownServerRev,
                currentKnownServerRev: getKnownServerStatsRevision(),
                responseRevision: respRev,
                startKnownServerEpoch,
                currentKnownServerEpoch: getKnownServerStatsEpoch(),
                responseEpoch: respEpoch,
            })) {
                if (staleRetryCount < MAX_STALE_STATS_RETRIES) {
                    void fetchSizeStats(0, staleRetryCount + 1);
                    return;
                }
                sizeById = undefined;
                appliedSizeEpoch = null;
                appliedSizeRev = null;
                sizeError = language.sizeStatsLoadFailed;
                sizeState = 'error';
                return;
            }
            syncServerStatsEpoch(respEpoch, respRev);
            const rows = Array.isArray(data?.characters) ? data.characters : [];
            // Validate ordered active IDs and archived (chaId, archivedAt) against
            // current local membership so a response produced before a pending
            // archive/activate patch lands on the server never populates the cache.
            if (buildSizeResponseSignature(rows) !== membershipSig) {
                if (retryAttempt < SIZE_MISMATCH_RETRY_DELAYS_MS.length) {
                    const delay = SIZE_MISMATCH_RETRY_DELAYS_MS[retryAttempt];
                    sizeRetryTimer = setTimeout(() => {
                        sizeRetryTimer = null;
                        if (!mounted || seq !== sizeReqSeq) return;
                        if (sort !== 'size') {
                            sizeState = 'idle';
                            return;
                        }
                        void fetchSizeStats(retryAttempt + 1, staleRetryCount);
                    }, delay);
                    return;
                }
                sizeById = undefined;
                appliedSizeEpoch = null;
                appliedSizeRev = null;
                sizeError = language.sizeStatsLoadFailed;
                sizeState = 'error';
                return;
            }
            const next = new Map<string, number | null>();
            for (const row of rows) {
                if (typeof row?.chaId !== 'string' || !row.chaId) continue;
                const val = typeof row.totalBytes === 'number' && Number.isFinite(row.totalBytes) && row.totalBytes >= 0
                    ? row.totalBytes
                    : null;
                if (!next.has(row.chaId)) {
                    next.set(row.chaId, val);
                }
            }
            sizeById = next;
            appliedSizeEpoch = respEpoch;
            appliedSizeRev = respRev;
            sizeState = 'ready';
            reconcileAppliedStatsWithServer(respEpoch, respRev);
        } catch (err) {
            if (!mounted || seq !== sizeReqSeq) return;
            if (controller.signal.aborted) return;
            sizeError = err instanceof Error ? err.message : String(err);
            sizeState = 'error';
        }
    }

    async function checkServerStatsRevision() {
        if (!mounted) return;
        if (revisionCheckInFlight) {
            if (!revisionCheckCoalescing) {
                revisionCheckPending = true;
            }
            return;
        }
        revisionCheckInFlight = true;
        revisionCheckCoalescing = true;
        Promise.resolve().then(() => {
            revisionCheckCoalescing = false;
        });
        const seq = ++revisionCheckSeq;
        const startMutationRev = getCharacterActivityMutationRev();
        const startKnownEpoch = getKnownServerStatsEpoch();
        const startKnownRev = getKnownServerStatsRevision();
        const controller = new AbortController();
        revisionCheckAbort = controller;
        try {
            const res = await forageStorage.authFetch('/api/db/stats/characters?view=revision', {
                signal: controller.signal,
            }, true, false);
            if (!mounted || seq !== revisionCheckSeq || controller.signal.aborted) return;
            if (!res || !res.ok) return;
            let data: { view?: string; epoch?: string; revision?: number } | null = null;
            try {
                data = await res.json() as { view?: string; epoch?: string; revision?: number };
            } catch {
                return;
            }
            if (!mounted || seq !== revisionCheckSeq || controller.signal.aborted) return;
            if (!data || data.view !== 'revision') return;
            const respRev = parseStatsRevision(data.revision)
                ?? parseStatsRevision(res.headers.get('x-character-stats-revision'));
            const respEpoch = parseStatsEpoch(data.epoch)
                ?? parseStatsEpoch(res.headers.get('x-character-stats-epoch'));
            if (respRev === null && respEpoch === null) return;

            // Drop probe values superseded by a newer local save, server restart
            // epoch, or higher revision observed while this probe was in flight
            // so an older probe can never roll back a newer boot epoch or revision.
            // Still reconcile applied caches against the newer known epoch/revision.
            const currentKnownEpoch = getKnownServerStatsEpoch();
            const currentKnownRev = getKnownServerStatsRevision();
            if (getCharacterActivityMutationRev() !== startMutationRev) return;
            const supersededByEpoch =
                currentKnownEpoch !== startKnownEpoch
                && (
                    (currentKnownEpoch !== null && respEpoch !== currentKnownEpoch)
                    || (currentKnownRev > 0 && (respRev === null || respRev < currentKnownRev))
                );
            const epochChanged =
                respEpoch !== null
                && currentKnownEpoch !== null
                && respEpoch !== currentKnownEpoch;
            const supersededByRev =
                currentKnownEpoch === startKnownEpoch
                && currentKnownRev > startKnownRev
                && !epochChanged
                && (respRev === null || respRev < currentKnownRev);

            if (supersededByEpoch || supersededByRev) {
                reconcileAppliedStatsWithServer(
                    currentKnownEpoch,
                    currentKnownRev > 0 ? currentKnownRev : null,
                );
                return;
            }

            syncServerStatsEpoch(respEpoch, respRev);
            reconcileAppliedStatsWithServer(respEpoch, respRev);
        } catch {
            // Fail-silent on network/abort/unsupported mock so existing UI stays intact.
        } finally {
            if (seq === revisionCheckSeq) {
                revisionCheckInFlight = false;
                revisionCheckCoalescing = false;
                if (revisionCheckAbort === controller) revisionCheckAbort = null;
                if (mounted && revisionCheckPending) {
                    revisionCheckPending = false;
                    void checkServerStatsRevision();
                }
            }
        }
    }

    function clearActivityRetryTimers() {
        for (const timer of activityRetryTimers.values()) clearTimeout(timer);
        activityRetryTimers.clear();
    }

    function retryActivityStats() {
        activityRetryCounts.clear();
        clearActivityRetryTimers();
        void fetchActivityStats(0);
    }

    function retrySizeStats() {
        clearSizeRetryTimer();
        void fetchSizeStats(0);
    }

    onMount(() => {
        const onVisibilityChange = () => {
            if (document.visibilityState === 'visible') {
                void checkServerStatsRevision();
            }
        };
        const onWindowFocus = () => {
            void checkServerStatsRevision();
        };
        document.addEventListener('visibilitychange', onVisibilityChange);
        window.addEventListener('focus', onWindowFocus);
        void fetchActivityStats(0);
        return () => {
            document.removeEventListener('visibilitychange', onVisibilityChange);
            window.removeEventListener('focus', onWindowFocus);
        };
    });

    $effect(() => {
        const rev = getCharacterActivityMutationRev();
        if (rev === lastSeenActivityMutationRev) return;
        lastSeenActivityMutationRev = rev;
        untrack(() => {
            activityRetryCounts.clear();
            clearActivityRetryTimers();
            activityById = undefined;
            appliedActivityEpoch = null;
            appliedActivityRev = null;
            void fetchActivityStats(0);
            if (sizeState === 'ready' || sizeState === 'error' || sizeState === 'loading') {
                clearSizeRetryTimer();
                sizeAbort?.abort();
                sizeReqSeq++;
                sizeById = undefined;
                appliedSizeEpoch = null;
                appliedSizeRev = null;
                sizeState = 'idle';
                sizeError = null;
                if (sort === 'size') {
                    void fetchSizeStats(0);
                }
            }
        });
    });

    $effect(() => {
        if (sort !== 'size') {
            lastReadySort = sort;
        }
    });

    $effect(() => {
        if (unusedDays === 0 || selectedIds.size === 0) return;
        const next = [...selectedIds].filter((id) => {
            const e = entries.get(id);
            return !!e && visible(e);
        });
        if (next.length !== selectedIds.size) selectedIds = new Set(next);
    });

    $effect(() => {
        const sig = membershipSig;
        if (lastSizeMembershipSig === null) {
            lastSizeMembershipSig = sig;
            return;
        }
        if (sig === lastSizeMembershipSig) return;
        lastSizeMembershipSig = sig;
        untrack(() => {
            if (sizeState === 'ready' || sizeState === 'error' || sizeState === 'loading') {
                clearSizeRetryTimer();
                sizeAbort?.abort();
                sizeReqSeq++;
                sizeById = undefined;
                appliedSizeEpoch = null;
                appliedSizeRev = null;
                sizeState = 'idle';
                sizeError = null;
                if (sort === 'size') {
                    void fetchSizeStats(0);
                }
            }
        });
    });

    $effect(() => {
        if (sort === 'size' && sizeState === 'idle') {
            untrack(() => {
                void fetchSizeStats();
            });
        }
    });

    $effect(() => {
        const currentIds: string[] = [];
        for (const c of DBState.db.characters) {
            if (c?.chaId && c.chaId !== '§temp' && c.chaId !== '§playground') currentIds.push(c.chaId);
        }
        for (const stub of DBState.db.nodeOnlyArchivedCharacters ?? []) {
            if (stub?.chaId) currentIds.push(stub.chaId);
        }
        const currentSet = new Set(currentIds);
        for (const id of [...activityRetryTimers.keys()]) {
            if (!currentSet.has(id)) {
                clearTimeout(activityRetryTimers.get(id)!);
                activityRetryTimers.delete(id);
            }
        }
        for (const id of [...activityRetryCounts.keys()]) {
            if (!currentSet.has(id)) activityRetryCounts.delete(id);
        }
        if (activityState === 'ready' && activityById) {
            const immediateMissing: string[] = [];
            for (const id of currentIds) {
                if (activityById.has(id)) continue;
                const count = activityRetryCounts.get(id) ?? 0;
                if (count === 0) {
                    immediateMissing.push(id);
                } else if (count <= MAX_ACTIVITY_MISSING_RETRIES && !activityRetryTimers.has(id)) {
                    const timer = setTimeout(() => {
                        activityRetryTimers.delete(id);
                        if (!mounted) return;
                        if (activityById && activityById.has(id)) return;
                        activityRetryCounts.set(id, count + 1);
                        if (activityState === 'ready') {
                            void fetchActivityStats();
                        }
                    }, ACTIVITY_RETRY_DELAY_MS);
                    activityRetryTimers.set(id, timer);
                }
            }
            if (immediateMissing.length > 0) {
                for (const id of immediateMissing) activityRetryCounts.set(id, 1);
                void fetchActivityStats();
            }
        }
    });

    function loadGridCompact(): boolean {
        try { return localStorage.getItem('risu-character-manager-grid-compact') === '1'; } catch { return false; }
    }
    function setGridCompact(v: boolean) {
        gridCompact = v;
        try { localStorage.setItem('risu-character-manager-grid-compact', v ? '1' : '0'); } catch {}
    }

    const incremental = createIncrementalList({ pageSize: 60 });
    let gridShown = $derived(incremental.slice(gridList).length);
    $effect(() => {
        // New sort/filter/search → start the flat list from the top again.
        void flatList; void gridList;
        incremental.reset();
    });

    onDestroy(() => {
        mounted = false;
        activityAbort?.abort();
        sizeAbort?.abort();
        revisionCheckAbort?.abort();
        revisionCheckSeq++;
        revisionCheckInFlight = false;
        revisionCheckCoalescing = false;
        revisionCheckPending = false;
        clearActivityRetryTimers();
        clearSizeRetryTimer();
        // Leaving the manager never keeps a stale selection around.
        selectedIds = new Set();
    });

    function close() {
        if (!inline) openCharacterManager.set(false);
    }

    function commitOrder(next: typeof DBState.db.characterOrder) {
        DBState.db.characterOrder = next;
        checkCharOrder();
    }

    async function open(entry: ManagerEntry) {
        if (entry.archived) {
            if (await promptActivateCharacter(entry.chaId)) close();
            return;
        }
        if (entry.index < 0) return;
        changeChar(entry.index);
        close();
    }

    function toggleSelect(entry: ManagerEntry) {
        const next = new Set(selectedIds);
        if (next.has(entry.chaId)) next.delete(entry.chaId);
        else next.add(entry.chaId);
        selectedIds = next;
    }

    function setHiddenFor(chaIds: string[], value: boolean) {
        DBState.db.nodeOnlyHiddenCharacterIds = setHidden(DBState.db.nodeOnlyHiddenCharacterIds ?? [], chaIds, value);
    }

    function setPinnedFor(chaIds: string[], value: boolean) {
        DBState.db.nodeOnlyPinnedCharacterIds = setPinned(DBState.db.nodeOnlyPinnedCharacterIds ?? [], chaIds, value);
        if (value && unusedDays > 0 && selectedIds.size > 0) {
            const hiddenSet = new Set(chaIds);
            const next = [...selectedIds].filter((id) => !hiddenSet.has(id));
            if (next.length !== selectedIds.size) selectedIds = new Set(next);
        }
    }

    async function moveToFolderPrompt(chaIds: string[]) {
        const options = [...folders.map((f) => f.name), language.noFolder, language.cancel];
        const sel = parseInt(await alertSelect(options));
        if (Number.isNaN(sel) || sel >= options.length - 1) return;
        const folderId = sel < folders.length ? folders[sel].id : undefined;
        let next = DBState.db.characterOrder;
        for (const id of chaIds) next = moveCharacterToFolder(next, id, folderId);
        commitOrder(next);
    }

    function moveEntry(entry: ManagerEntry, delta: -1 | 1) {
        const placement = findPlacement(DBState.db.characterOrder, entry.chaId);
        if (!placement) return;
        commitOrder(placement.folderId
            ? moveCharacterInFolder(DBState.db.characterOrder, placement.folderId, entry.chaId, delta)
            : moveTopLevelEntry(DBState.db.characterOrder, entry.chaId, delta));
    }

    async function deactivate(entry: ManagerEntry) {
        if (entry.index < 0) return;
        await archiveCharacter(entry.index);
    }

    async function activate(entry: ManagerEntry) {
        try {
            await activateCharacter(entry.chaId);
        } catch (error) {
            alertError(language.activateCharacterFailed + (error instanceof Error ? error.message : String(error)));
        }
    }

    async function exportEntry(entry: ManagerEntry) {
        if (entry.index < 0) return;
        await exportChar(entry.index);
    }

    // Trash = deactivated + marker. A deactivated character just gets the
    // marker; an active one goes through removeChar (deactivate + marker).
    async function trash(entry: ManagerEntry) {
        if (entry.archived) {
            if (!await alertConfirm(language.moveToTrashConfirm + entry.name)) return;
            trashDeactivatedCharacter(entry.chaId);
            return;
        }
        await removeChar(entry.chaId, entry.name);
    }

    // Legacy trash (live character with trashTime) and the new shape both restore.
    function restore(entry: ManagerEntry) {
        if (entry.archived) {
            restoreTrashedCharacter(entry.chaId);
            return;
        }
        const idx = findCharacterIndexbyId(entry.chaId);
        if (idx === -1) return;
        DBState.db.characters[idx].trashTime = undefined;
        checkCharOrder();
    }

    async function deleteArchivedRows(entry: ManagerEntry) {
        try {
            await deleteTrashedCharacter(entry.chaId);
        } catch (error) {
            alertError(language.deleteCharacterFailed + (error instanceof Error ? error.message : String(error)));
        }
    }

    async function deletePermanently(entry: ManagerEntry) {
        if (!entry.archived) {
            await removeChar(entry.chaId, entry.name, 'permanent');
            return;
        }
        if (!await alertConfirm(language.removeConfirm + entry.name)) return;
        if (!await alertConfirm(language.removeConfirm2 + entry.name)) return;
        await deleteArchivedRows(entry);
    }

    async function emptyTrash() {
        const targets = [...entries.values()].filter((e) => e.trashed);
        if (targets.length === 0) return;
        if (!await alertConfirm(language.emptyTrashConfirm(targets.length))) return;
        for (const e of targets) {
            if (e.archived) await deleteArchivedRows(e);
            else await removeChar(e.chaId, e.name, 'permanentForce');
        }
    }

    async function newFolder() {
        const name = (await alertInput(language.folderNameInput))?.trim();
        if (!name) return;
        commitOrder(createFolder(DBState.db.characterOrder, v4(), name));
    }

    async function deleteFolder(f: folder) {
        if (!await alertConfirm(language.folderDeleteKeepItems)) return;
        commitOrder(removeFolderKeepItems(DBState.db.characterOrder, f.id));
    }

    function onLayoutChange(layout: OrderLayoutItem[]) {
        commitOrder(rebuildOrder(DBState.db.characterOrder, layout));
    }

    async function addNew() {
        close();
        await addCharacter();
    }

    function openListSettings() {
        close();
        SettingsMenuIndex.set(11);
        AccessibilitySubmenuIndex.set(4);
        if ($MobileGUI) MobileGUIStack.set(2);
        else settingsOpen.set(true);
    }

    // Bulk actions on the current selection (live characters only).
    function selectedEntries(): ManagerEntry[] {
        return [...selectedIds].map((id) => entries.get(id)).filter((e): e is ManagerEntry => !!e && !e.trashed);
    }

    function clearSelection() {
        selectedIds = new Set();
    }

    function bulkHidden(value: boolean) {
        setHiddenFor(selectedEntries().map((e) => e.chaId), value);
        clearSelection();
    }

    async function bulkMove() {
        await moveToFolderPrompt(selectedEntries().map((e) => e.chaId));
        clearSelection();
    }

    function bulkList(items: { name: string }[], max = 8): string {
        const lines = items.slice(0, max).map((it) => `• ${it.name}`);
        if (items.length > max) lines.push(`• … +${items.length - max}`);
        return lines.join('\n');
    }

    // One summary for the whole run: a toast when everything went through,
    // otherwise an alert naming what was left behind.
    function reportBulk(outcome: BulkArchiveOutcome, trash: boolean, extraDone = 0) {
        const done = outcome.done + extraDone;
        const failed = [...outcome.failed, ...outcome.lost.map((l) => ({ ...l, reason: '' }))];
        if (outcome.stopped) alertError(language.bulkArchiveStopped);
        else if (failed.length > 0) alertError(language.bulkArchiveFailed(done, failed.length, bulkList(failed)));
        else if (done > 0) notifySuccess(language.bulkArchiveDone(done, trash));
    }

    async function bulkDeactivate() {
        if (bulkBusy) return;
        const targets = selectedEntries().filter((e) => !e.archived);
        if (targets.length === 0) return;
        if (!await alertConfirm(language.deactivateSelectedConfirm(targets.length))) return;
        bulkBusy = true;
        try {
            const first = await archiveCharacters(targets.map((e) => e.chaId));
            let outcome = first;
            // Characters with chats that have no content anywhere: one question
            // for all of them, then one more run that keeps those as empty chats.
            if (!first.stopped && first.lost.length > 0
                && await alertConfirm(language.bulkDeactivateLostChats(first.lost.length, bulkList(first.lost)))) {
                const second = await archiveCharacters(first.lost.map((l) => l.chaId), { acceptLostChats: true });
                outcome = { done: first.done + second.done, failed: [...first.failed, ...second.failed], lost: second.lost, stopped: second.stopped };
            }
            reportBulk(outcome, false);
        } catch (error) {
            alertError(language.deactivateCharacterFailed + (error instanceof Error ? error.message : String(error)));
        } finally {
            bulkBusy = false;
            clearSelection();
        }
    }

    async function bulkTrash() {
        if (bulkBusy) return;
        const targets = selectedEntries();
        if (targets.length === 0) return;
        if (!await alertConfirm(language.trashSelectedConfirm(targets.length))) return;
        bulkBusy = true;
        try {
            // Already deactivated: the trash is only a marker on the stub.
            let marked = 0;
            for (const e of targets) {
                if (e.archived && trashDeactivatedCharacter(e.chaId)) marked++;
            }
            const live = targets.filter((e) => !e.archived).map((e) => e.chaId);
            const outcome = live.length > 0
                ? await archiveCharacters(live, { trash: true })
                : { done: 0, failed: [], lost: [], stopped: false };
            reportBulk(outcome, true, marked);
        } catch (error) {
            alertError(language.deactivateCharacterFailed + (error instanceof Error ? error.message : String(error)));
        } finally {
            bulkBusy = false;
            clearSelection();
        }
    }
</script>

{#snippet rowMenu(entry: ManagerEntry)}
    <ShDropdownMenuItem onSelect={() => open(entry)}><SquareArrowOutUpRightIcon /><span>{language.openCharacter}</span></ShDropdownMenuItem>
    {#if entry.pinned}
        <ShDropdownMenuItem onSelect={() => setPinnedFor([entry.chaId], false)} title={language.pinProtectionHint}><PinOffIcon /><span>{language.unpinCharacter}</span></ShDropdownMenuItem>
    {:else}
        <ShDropdownMenuItem onSelect={() => setPinnedFor([entry.chaId], true)} title={language.pinProtectionHint}><PinIcon /><span>{language.pinCharacter}</span></ShDropdownMenuItem>
    {/if}
    {#if entry.hidden}
        <ShDropdownMenuItem onSelect={() => setHiddenFor([entry.chaId], false)}><EyeIcon /><span>{language.showInSidebar}</span></ShDropdownMenuItem>
    {:else}
        <ShDropdownMenuItem onSelect={() => setHiddenFor([entry.chaId], true)}><EyeOffIcon /><span>{language.hideFromSidebar}</span></ShDropdownMenuItem>
    {/if}
    <ShDropdownMenuItem onSelect={() => moveToFolderPrompt([entry.chaId])}><FolderIcon /><span>{language.folderMoveTo}</span></ShDropdownMenuItem>
    {#if sort === 'order'}
        <ShDropdownMenuItem onSelect={() => moveEntry(entry, -1)}><span>{language.moveUp}</span></ShDropdownMenuItem>
        <ShDropdownMenuItem onSelect={() => moveEntry(entry, 1)}><span>{language.moveDown}</span></ShDropdownMenuItem>
    {/if}
    <ShDropdownMenuSeparator />
    {#if entry.archived}
        <ShDropdownMenuItem onSelect={() => activate(entry)}><ArchiveRestoreIcon /><span>{language.activateCharacter}</span></ShDropdownMenuItem>
        <ShDropdownMenuItem variant="destructive" onSelect={() => trash(entry)}><TrashIcon /><span>{language.moveToTrash}</span></ShDropdownMenuItem>
    {:else}
        <ShDropdownMenuItem onSelect={() => deactivate(entry)}><ArchiveIcon /><span>{language.deactivateCharacter}</span></ShDropdownMenuItem>
        <ShDropdownMenuItem onSelect={() => exportEntry(entry)}><DownloadIcon /><span>{language.exportCharacter}</span></ShDropdownMenuItem>
        <ShDropdownMenuItem variant="destructive" onSelect={() => trash(entry)}><TrashIcon /><span>{language.moveToTrash}</span></ShDropdownMenuItem>
    {/if}
{/snippet}

{#snippet trashMenu(entry: ManagerEntry)}
    <ShDropdownMenuItem onSelect={() => restore(entry)}><Undo2Icon /><span>{language.restore}</span></ShDropdownMenuItem>
    <ShDropdownMenuSeparator />
    <ShDropdownMenuItem variant="destructive" onSelect={() => deletePermanently(entry)}><TrashIcon /><span>{language.deletePermanently}</span></ShDropdownMenuItem>
{/snippet}

{#snippet folderMenu(f: folder)}
    <ShDropdownMenuItem onSelect={() => folderSettingsTarget.set(f.id)}><SettingsIcon /><span>{language.folderSettings}</span></ShDropdownMenuItem>
    <ShDropdownMenuItem onSelect={() => commitOrder(moveTopLevelEntry(DBState.db.characterOrder, f.id, -1))}><span>{language.moveUp}</span></ShDropdownMenuItem>
    <ShDropdownMenuItem onSelect={() => commitOrder(moveTopLevelEntry(DBState.db.characterOrder, f.id, 1))}><span>{language.moveDown}</span></ShDropdownMenuItem>
    <ShDropdownMenuSeparator />
    <ShDropdownMenuItem variant="destructive" onSelect={() => deleteFolder(f)}><TrashIcon /><span>{language.remove}</span></ShDropdownMenuItem>
{/snippet}

{#snippet gridTiles(items: ManagerEntry[])}
    <div class="grid {gridCompact ? 'gap-1.5 grid-cols-[repeat(auto-fill,minmax(3.5rem,1fr))]' : 'gap-3 grid-cols-[repeat(auto-fill,minmax(5.5rem,1fr))]'}">
        {#each items as entry (entry.chaId)}
            <button
                type="button"
                class="flex flex-col items-center gap-1 rounded-md text-textcolor transition-colors {gridCompact ? 'p-0.5' : 'p-1.5'} {activeChaId === entry.chaId ? 'bg-selected' : 'risu-interactive-surface'}"
                class:opacity-60={entry.archived}
                title={entry.pinned ? `${entry.name} — ${language.pinnedBadge}: ${language.pinProtectionHint}` : entry.name}
                aria-label={entry.pinned ? `${entry.name} (${language.pinnedBadge}: ${language.pinProtectionHint})` : entry.name}
                onclick={() => open(entry)}
            >
                <div class="relative" class:grayscale={entry.archived}>
                    {#await getCharImage(entry.image, 'plain')}
                        <div class="{gridCompact ? 'h-14 w-14' : 'h-16 w-16'} bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons}></div>
                    {:then src}
                        <img src={src || '/none.webp'} alt="" class="{gridCompact ? 'h-14 w-14' : 'h-16 w-16'} object-cover object-top bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons} />
                    {/await}
                    {#if entry.pinned}
                        <div
                            class="pointer-events-none absolute -left-1 -top-1 rounded-full bg-darkbg border border-darkborderc p-0.5 text-textcolor"
                            aria-hidden="true"
                        >
                            <PinIcon size={11} />
                        </div>
                    {/if}
                    {#if entry.archived}
                        <div class="pointer-events-none absolute inset-0 flex items-center justify-center bg-black/50" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons}>
                            <ArchiveIcon size={18} class="text-white/90" />
                        </div>
                    {:else if entry.hidden}
                        <div class="pointer-events-none absolute -right-1 -bottom-1 rounded-full bg-darkbg border border-darkborderc p-0.5 text-textcolor2">
                            <EyeOffIcon size={11} />
                        </div>
                    {/if}
                </div>
                {#if !gridCompact}
                    <span class="w-full text-center text-xs leading-tight line-clamp-2 break-all">{entry.name}</span>
                {/if}
                {#if sort === 'size'}
                    <span class="w-full text-center text-[10px] leading-tight text-textcolor2 tabular-nums truncate">{formatEstimatedBytes(entry.estimatedBytes)}</span>
                {/if}
            </button>
        {/each}
    </div>
{/snippet}

{#snippet body()}
    <div class="flex items-center gap-2 px-4 pt-4 pb-2 text-textcolor">
        <h2 class="m-0 text-base font-semibold grow truncate">{language.characterManager}</h2>
        <button class="p-1.5 rounded-md text-textcolor2 hover:text-textcolor hover:bg-selected transition-colors" title={language.characterListSettings} aria-label={language.characterListSettings} onclick={openListSettings}>
            <SettingsIcon size={20} />
        </button>
        {#if !inline}
            <button class="p-1.5 rounded-md text-textcolor2 hover:text-textcolor hover:bg-selected transition-colors" aria-label={language.close} onclick={close}>
                <XIcon size={22} />
            </button>
        {/if}
    </div>

    <div class="px-4">
        <SettingTabs tabs={[{ label: language.character, value: 0 }, { label: language.grid, value: 2 }, { label: language.trash, value: 1 }]} bind:selected={tab} />
    </div>

    {#if tab === 0 || tab === 2}
        <div class="mx-4 mb-3 rounded-md border border-darkborderc bg-bgcolor px-3 py-2 text-xs text-textcolor2">{language.characterManagerHint}</div>
        <div class="flex flex-col gap-2 px-4 pb-3">
            <div class="flex items-center gap-2">
                {#if externalSearch === undefined}
                    <ShSearchInput bind:value={searchLocal} className="flex-1" />
                {:else}
                    <div class="grow"></div>
                {/if}
                <ShButton size="sm" variant="outline" onclick={newFolder}><FolderPlusIcon /><span class="max-sm:hidden">{language.folderNew}</span></ShButton>
                <ShButton size="sm" onclick={addNew}><PlusIcon /><span class="max-sm:hidden">{language.addCharacter}</span></ShButton>
            </div>
            <div class="flex flex-wrap items-center gap-2">
                <ShSelect bind:value={sort} size="sm" className="w-36 max-sm:flex-1 max-sm:min-w-[8.5rem]">
                    <OptionInput value="order">{language.sortSidebarOrder}</OptionInput>
                    <OptionInput value="recent">{language.sortRecentChats}</OptionInput>
                    <OptionInput value="name">{language.sortByName}</OptionInput>
                    <OptionInput value="created">{language.sortByCreated}</OptionInput>
                    <OptionInput value="chats">{language.sortByChatCount}</OptionInput>
                    <OptionInput value="size">{language.sortByEstimatedSize}</OptionInput>
                </ShSelect>
                <ShSelect bind:value={filter} size="sm" className="w-36 max-sm:flex-1 max-sm:min-w-[8.5rem]">
                    <OptionInput value="all">{language.filterAll}</OptionInput>
                    <OptionInput value="hidden">{language.filterHiddenOnly}</OptionInput>
                    <OptionInput value="archived">{language.filterArchivedOnly}</OptionInput>
                </ShSelect>
                {#if activityById !== undefined}
                    <ShSelect
                        bind:value={unusedDaysStr}
                        size="sm"
                        className="w-36 max-sm:flex-1 max-sm:min-w-[8.5rem]"
                        onchange={(e) => onUnusedDaysChange(e.currentTarget.value)}
                    >
                        <OptionInput value="0">{language.unusedAllTime}</OptionInput>
                        <OptionInput value="30">{language.unusedDaysOption(30)}</OptionInput>
                        <OptionInput value="60">{language.unusedDaysOption(60)}</OptionInput>
                        <OptionInput value="90">{language.unusedDaysOption(90)}</OptionInput>
                        <OptionInput value="180">{language.unusedDaysOption(180)}</OptionInput>
                        <OptionInput value="365">{language.unusedYearOption}</OptionInput>
                    </ShSelect>
                {:else if unusedDays > 0}
                    <ShButton
                        size="sm"
                        variant="outline"
                        className="w-36 max-sm:flex-1 max-sm:min-w-[8.5rem] justify-between"
                        onclick={() => onUnusedDaysChange('0')}
                        aria-label={language.unusedAllTime}
                        title={language.unusedAllTime}
                    >
                        <span class="flex-1 text-left truncate">
                            {unusedDays === 365 ? language.unusedYearOption : language.unusedDaysOption(unusedDays)}
                        </span>
                        <XIcon class="size-4 shrink-0 text-textcolor2" />
                    </ShButton>
                {:else}
                    <button
                        type="button"
                        disabled
                        class="flex h-8 w-36 max-sm:flex-1 max-sm:min-w-[8.5rem] items-center justify-between gap-2 rounded-md border border-darkborderc bg-transparent px-2.5 text-sm text-textcolor2 opacity-60 cursor-not-allowed select-none"
                        title={activityState === 'loading' ? language.unusedFilterLoading : language.activityStatsLoadFailed}
                    >
                        <span class="flex-1 text-left truncate">
                            {activityState === 'loading' ? language.unusedFilterLoading : language.unusedAllTime}
                        </span>
                        <ChevronDownIcon class="size-4 shrink-0 text-textcolor2" />
                    </button>
                {/if}
                <div class="grow max-sm:hidden"></div>
                {#if tab === 0}
                    <ShToggle bind:pressed={selectMode} size="sm" onPressedChange={(v) => { if (!v) clearSelection() }}>{language.select}</ShToggle>
                {:else}
                    <label class="flex items-center gap-2 cursor-pointer select-none text-sm text-textcolor2">
                        <ShSwitch checked={gridCompact} onCheckedChange={setGridCompact} />
                        {language.gridHideNames}
                    </label>
                {/if}
            </div>
        </div>

        {#if activityState === 'error'}
            <div class="mx-4 mb-2 flex flex-wrap items-center justify-between gap-2 rounded-md border border-darkborderc bg-bgcolor px-3 py-1.5 text-xs text-textcolor2">
                <span class="min-w-0 truncate" title={activityError ?? undefined}>{language.activityStatsLoadFailed}</span>
                <div class="flex items-center gap-1.5 shrink-0">
                    {#if unusedDays > 0}
                        <ShButton variant="ghost" size="xs" onclick={() => onUnusedDaysChange('0')}><XIcon />{language.unusedAllTime}</ShButton>
                    {/if}
                    <ShButton variant="outline" size="xs" onclick={retryActivityStats}><RefreshCwIcon />{language.statsRetry}</ShButton>
                </div>
            </div>
        {/if}

        {#if sort === 'size' && sizeState === 'loading'}
            <div class="mx-4 mb-2 rounded-md border border-darkborderc bg-bgcolor px-3 py-1.5 text-xs text-textcolor2">
                {language.sizeStatsLoading}
            </div>
        {:else if sort === 'size' && sizeState === 'error'}
            <div class="mx-4 mb-2 flex flex-wrap items-center justify-between gap-2 rounded-md border border-darkborderc bg-bgcolor px-3 py-1.5 text-xs text-textcolor2">
                <span class="min-w-0 truncate" title={sizeError ?? undefined}>{language.sizeStatsLoadFailed}</span>
                <ShButton variant="outline" size="xs" onclick={retrySizeStats}><RefreshCwIcon />{language.statsRetry}</ShButton>
            </div>
        {/if}

        {#if unusedDays > 0}
            <div class="mx-4 mb-2 flex flex-col gap-1.5 rounded-md border border-darkborderc bg-bgcolor px-3 py-2 text-xs text-textcolor2">
                <label class="flex items-center gap-2 cursor-pointer select-none text-textcolor">
                    <ShSwitch checked={includeNoHistory} onCheckedChange={onIncludeNoHistoryChange} />
                    <span>{language.unusedIncludeNoHistory}</span>
                </label>
                <div>{language.unusedSummary(unusedStats.matched, unusedStats.excludedPinned, unusedStats.excludedNoHistory)}</div>
            </div>
        {/if}

        {#if filter === 'hidden'}
            <div class="px-4 pb-2 text-xs text-textcolor2">{language.hiddenFromSidebarHint}</div>
        {/if}

        {#if selectMode && tab === 0}
            <div class="mx-4 mb-2 flex flex-wrap items-center gap-2 rounded-md border border-darkborderc bg-bgcolor px-3 py-2 text-sm text-textcolor">
                <span class="font-medium">{language.selectionCount(selectedIds.size)}</span>
                <div class="grow"></div>
                <ShButton variant="ghost" size="xs" disabled={selectedIds.size === 0} onclick={() => bulkHidden(true)}><EyeOffIcon />{language.hideFromSidebar}</ShButton>
                <ShButton variant="ghost" size="xs" disabled={selectedIds.size === 0} onclick={() => bulkHidden(false)}><EyeIcon />{language.showInSidebar}</ShButton>
                <ShButton variant="ghost" size="xs" disabled={selectedIds.size === 0} onclick={bulkMove}><FolderIcon />{language.folderMoveTo}</ShButton>
                <ShButton variant="ghost" size="xs" disabled={selectedIds.size === 0 || bulkBusy} onclick={bulkDeactivate}><ArchiveIcon />{language.deactivateCharacter}</ShButton>
                <ShButton variant="destructive" size="xs" disabled={selectedIds.size === 0 || bulkBusy} onclick={bulkTrash}><TrashIcon />{language.trash}</ShButton>
                <ShButton variant="outline" size="xs" onclick={clearSelection}>{language.clearSelection}</ShButton>
            </div>
        {/if}

        {#if tab === 2}
        <div class="flex-1 min-h-0 overflow-y-auto px-4 pb-4">
            {#if gridList.length === 0 && gridSections.length === 0}
                <div class="py-8 text-center text-sm text-textcolor2">{language.noCharactersFound}</div>
            {:else}
                {#if effectiveSort === 'order'}
                    <div class="flex flex-col gap-3">
                        {#each gridSections as section (section.key)}
                            {#if section.items.length === 0 ? section.start <= gridShown : section.start < gridShown}
                                {@const shown = section.items.slice(0, gridShown - section.start)}
                                {#if section.folder}
                                    {@const f = section.folder}
                                    {@const FolderGlyph = (folderDisplayMode(f) === 'icon' ? folderIconComponent(f.nodeOnlyIcon ?? f.icon) : undefined) ?? FolderIcon}
                                    <section class="rounded-md border border-darkborderc">
                                        <div class="flex items-center gap-2 px-2 py-2 text-textcolor">
                                            <span class="shrink-0 h-4 w-4 rounded-sm border border-darkborderc {FOLDER_COLOR_CLASS[f.color] ?? 'bg-bgcolor'}"></span>
                                            <FolderGlyph size={16} class="shrink-0 text-textcolor2"/>
                                            <span class="truncate grow text-sm font-medium">{f.name}</span>
                                            <span class="text-xs text-textcolor2">{section.items.length}{section.items.length !== f.data.length ? ` / ${f.data.length}` : ''}</span>
                                        </div>
                                        <div class="px-2 pb-2">
                                            {#if section.items.length === 0}
                                                <div class="text-xs text-textcolor2 text-center py-1">{language.none}</div>
                                            {:else}
                                                {@render gridTiles(shown)}
                                            {/if}
                                        </div>
                                    </section>
                                {:else}
                                    {@render gridTiles(shown)}
                                {/if}
                            {/if}
                        {/each}
                    </div>
                {:else}
                    {@render gridTiles(incremental.slice(gridList))}
                {/if}
                {#if incremental.hasMore(gridList.length)}
                    <div class="h-1" use:incremental.observeSentinel={gridList.length}></div>
                {/if}
            {/if}
        </div>
        {:else}
        <div class="flex-1 min-h-0 overflow-y-auto px-4 pb-4">
            {#if liveEntries.length === 0}
                <div class="py-8 text-center text-sm text-textcolor2">{language.noCharactersFound}</div>
            {:else if effectiveSort === 'order'}
                <CharacterOrderList
                    order={DBState.db.characterOrder}
                    {entries}
                    {visible}
                    {dragDisabled}
                    selectable={selectMode}
                    {selectedIds}
                    {activeChaId}
                    {activityLoaded}
                    onOpen={open}
                    onToggleSelect={toggleSelect}
                    {onLayoutChange}
                    {rowMenu}
                    {folderMenu}
                />
            {:else}
                <div class="flex flex-col gap-1">
                    {#each incremental.slice(flatList) as entry (entry.chaId)}
                        <CharacterRow
                            {entry}
                            selectable={selectMode}
                            selected={selectedIds.has(entry.chaId)}
                            active={activeChaId === entry.chaId}
                            showEstimatedSize={sort === 'size'}
                            {activityLoaded}
                            onOpen={open}
                            onToggleSelect={toggleSelect}
                            menu={rowMenu}
                        />
                    {:else}
                        <div class="py-8 text-center text-sm text-textcolor2">{language.noCharactersFound}</div>
                    {/each}
                    {#if incremental.hasMore(flatList.length)}
                        <div class="h-1" use:incremental.observeSentinel={flatList.length}></div>
                    {/if}
                </div>
            {/if}
        </div>
        {/if}
    {:else}
        <div class="mx-4 mb-3 rounded-md border border-darkborderc bg-bgcolor px-3 py-2 text-xs text-textcolor2">{language.trashDesc}</div>
        <div class="flex items-center gap-2 px-4 pb-3">
            {#if externalSearch === undefined}
                <ShSearchInput bind:value={searchLocal} className="flex-1" />
            {:else}
                <div class="grow"></div>
            {/if}
            <ShButton size="sm" variant="destructive" disabled={trashEntries.length === 0} onclick={emptyTrash}><TrashIcon />{language.emptyTrash}</ShButton>
        </div>
        <div class="flex-1 min-h-0 overflow-y-auto px-4 pb-4">
            <div class="flex flex-col gap-1">
                {#each trashEntries as entry (entry.chaId)}
                    <CharacterRow {entry} {activityLoaded} onOpen={() => {}} menu={trashMenu} />
                {:else}
                    <div class="py-8 text-center text-sm text-textcolor2">{language.noCharactersFound}</div>
                {/each}
            </div>
        </div>
    {/if}
{/snippet}

{#if inline}
    <div class="flex flex-col h-full w-full">
        {@render body()}
    </div>
{:else}
    <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
    <div class="absolute inset-0 z-40 bg-black/50 flex justify-center items-center sm:p-6" onclick={(e) => { if (e.target === e.currentTarget) close() }}>
        <div class="bg-darkbg rounded-md border border-darkborderc flex flex-col w-full max-w-3xl h-full sm:max-h-[90vh] max-sm:rounded-none max-sm:border-0 overflow-hidden">
            {@render body()}
        </div>
    </div>
{/if}
