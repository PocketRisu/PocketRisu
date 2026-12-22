<script lang="ts">
    // Character manager: the management surface for the sidebar rail.
    // Desktop: overlay above the chat (z-40, chat stays mounted). Mobile:
    // mounted inline in the characters tab (`inline`, search from the header).
    // See .agent/notes/character-manager-plan.md.
    import { onDestroy } from "svelte";
    import { v4 } from "uuid";
    import {
        ArchiveIcon, ArchiveRestoreIcon, DownloadIcon, EyeIcon, EyeOffIcon, FolderIcon, FolderPlusIcon,
        HistoryIcon, PinIcon, PinOffIcon, PlusIcon, SettingsIcon, SquareArrowOutUpRightIcon, TrashIcon, Undo2Icon, XIcon,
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
    import { checkCharOrder, requestImmediateSave } from "src/ts/globalApi.svelte";
    import { alertConfirm, alertError, alertInput, alertSelect, notifySuccess } from "src/ts/alert";
    import { findCharacterIndexbyId, makeAgoText } from "src/ts/util";
    import { get } from "svelte/store";
    import { generatingCharacterIds } from "src/ts/process/generationState";
    import { listDraftChaIds } from "src/ts/storage/chatDraft";
    import {
        findInactiveCandidates, formatBytes, setVaultPinned, INACTIVE_DAY_PRESETS,
        type InactiveCandidate,
    } from "src/ts/characterInactive";
    import {
        buildGridSections, buildManagerEntries, matchesFilter, matchesSearch, sortEntries,
        type ManagerEntry, type ManagerFilter, type ManagerSort,
    } from "src/ts/characterManager";
    import {
        createFolder, findPlacement, isFolderEntry, moveCharacterInFolder, moveCharacterToFolder,
        moveTopLevelEntry, rebuildOrder, removeFolderKeepItems, setHidden, type OrderLayoutItem,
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

    let tab = $state(0); // 0 list, 1 trash, 2 grid
    let searchLocal = $state('');
    let sort = $state<ManagerSort>('order');
    let filter = $state<ManagerFilter>('all');
    let selectMode = $state(false);
    let gridCompact = $state(loadGridCompact());
    let selectedIds = $state<Set<string>>(new Set());
    // A bulk trash / deactivation is running: its buttons stay disabled.
    let bulkBusy = $state(false);

    // Inactive-character cleanup panel (issue #138).
    let inactiveOpen = $state(false);
    let inactiveDays = $state<number>(30);
    let inactiveIncludeNoActivity = $state(false);
    let inactiveDraftIds = $state<Set<string>>(new Set());
    let inactiveDraftsLoading = $state(false);
    let inactiveSelectedIds = $state<Set<string>>(new Set());
    let inactiveNow = $state(Date.now());

    let search = $derived(externalSearch ?? searchLocal);
    let entries = $derived(buildManagerEntries(DBState.db));
    let liveEntries = $derived([...entries.values()].filter((e) => !e.trashed));
    let trashEntries = $derived([...entries.values()].filter((e) => e.trashed).filter((e) => matchesSearch(e.name, search)));
    let visible = $derived((e: ManagerEntry) => matchesSearch(e.name, search) && matchesFilter(e, filter));
    let flatList = $derived(sortEntries(liveEntries.filter(visible), sort));
    // Grid tab: 'order' shows the rail as folder sections (empty folders only
    // while nothing narrows the view, so a new folder shows up right away);
    // other sorts have no sections and reuse flatList.
    let gridSections = $derived(sort === 'order'
        ? buildGridSections(DBState.db.characterOrder, entries, visible, search.length === 0 && filter === 'all')
        : []);
    let gridList = $derived(sort === 'order' ? gridSections.flatMap((s) => s.items) : flatList);
    let dragDisabled = $derived(search.length > 0 || filter !== 'all' || selectMode);
    let activeChaId = $derived(DBState.db.characters[$selectedCharID]?.chaId);
    let folders = $derived(DBState.db.characterOrder.filter(isFolderEntry));

    // Always exclude the open character, generating characters and characters
    // with a composer draft from the inactive-cleanup candidate list.
    let generatingIds = $derived($generatingCharacterIds);
    let inactiveExcludedIds = $derived(new Set<string>([
        ...(activeChaId ? [activeChaId] : []),
        ...generatingIds,
        ...inactiveDraftIds,
    ]));
    let inactiveCandidates = $derived(inactiveOpen && !inactiveDraftsLoading
        ? findInactiveCandidates({
            db: DBState.db,
            entries: liveEntries,
            days: inactiveDays,
            includeNoActivity: inactiveIncludeNoActivity,
            now: inactiveNow,
            excludeChaIds: inactiveExcludedIds,
        })
        : []);
    let selectedInactiveCandidates = $derived(inactiveCandidates.filter((c) => inactiveSelectedIds.has(c.entry.chaId)));
    let inactiveSelectedBytes = $derived(selectedInactiveCandidates.reduce((sum, c) => sum + c.estimatedBytes, 0));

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

    function togglePin(entry: ManagerEntry) {
        setVaultPinned(DBState.db, entry.chaId, !entry.pinned);
        void requestImmediateSave();
    }

    async function toggleInactiveCleanup() {
        if (inactiveOpen) {
            inactiveOpen = false;
            inactiveSelectedIds = new Set();
            return;
        }
        inactiveOpen = true;
        inactiveSelectedIds = new Set();
        inactiveNow = Date.now();
        inactiveDraftsLoading = true;
        try {
            inactiveDraftIds = await listDraftChaIds();
        } catch {
            inactiveDraftIds = new Set();
        } finally {
            inactiveDraftsLoading = false;
            inactiveNow = Date.now();
        }
    }

    function toggleInactiveCandidate(candidate: InactiveCandidate) {
        const next = new Set(inactiveSelectedIds);
        if (next.has(candidate.entry.chaId)) next.delete(candidate.entry.chaId);
        else next.add(candidate.entry.chaId);
        inactiveSelectedIds = next;
    }

    function selectAllInactive() {
        inactiveSelectedIds = new Set(inactiveCandidates.map((c) => c.entry.chaId));
    }

    async function deactivateInactiveSelected() {
        if (bulkBusy || inactiveDraftsLoading) return;
        // Re-check right before acting: pins, the open character, generations
        // and drafts may have changed while the panel was open.
        inactiveNow = Date.now();
        let drafts = inactiveDraftIds;
        try { drafts = await listDraftChaIds(); } catch {}
        inactiveDraftIds = drafts;
        const openCharId = DBState.db.characters[$selectedCharID]?.chaId;
        const excluded = new Set<string>([
            ...(openCharId ? [openCharId] : []),
            ...get(generatingCharacterIds),
            ...drafts,
        ]);
        const current = findInactiveCandidates({
            db: DBState.db,
            entries: liveEntries,
            days: inactiveDays,
            includeNoActivity: inactiveIncludeNoActivity,
            now: inactiveNow,
            excludeChaIds: excluded,
        }).filter((c) => inactiveSelectedIds.has(c.entry.chaId));
        if (current.length === 0) return;
        if (!await alertConfirm(language.inactiveDeactivateConfirm(current.length, inactiveDays))) return;
        bulkBusy = true;
        try {
            const first = await archiveCharacters(current.map((c) => c.entry.chaId));
            let outcome = first;
            if (!first.stopped && first.lost.length > 0
                && await alertConfirm(language.bulkDeactivateLostChats(first.lost.length, bulkList(first.lost)))) {
                const second = await archiveCharacters(first.lost.map((l) => l.chaId), { acceptLostChats: true });
                outcome = {
                    done: first.done + second.done,
                    failed: [...first.failed, ...second.failed],
                    lost: second.lost,
                    stopped: second.stopped,
                };
            }
            reportBulk(outcome, false);
            inactiveSelectedIds = new Set();
            if (outcome.failed.length === 0 && outcome.lost.length === 0 && !outcome.stopped) {
                inactiveOpen = false;
            }
        } catch (error) {
            alertError(language.deactivateCharacterFailed + (error instanceof Error ? error.message : String(error)));
        } finally {
            bulkBusy = false;
            inactiveNow = Date.now();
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
    {#if entry.hidden}
        <ShDropdownMenuItem onSelect={() => setHiddenFor([entry.chaId], false)}><EyeIcon /><span>{language.showInSidebar}</span></ShDropdownMenuItem>
    {:else}
        <ShDropdownMenuItem onSelect={() => setHiddenFor([entry.chaId], true)}><EyeOffIcon /><span>{language.hideFromSidebar}</span></ShDropdownMenuItem>
    {/if}
    <ShDropdownMenuItem onSelect={() => moveToFolderPrompt([entry.chaId])}><FolderIcon /><span>{language.folderMoveTo}</span></ShDropdownMenuItem>
    {#if !entry.archived}
        {#if entry.pinned}
            <ShDropdownMenuItem onSelect={() => togglePin(entry)}><PinOffIcon /><span>{language.inactiveUnpin}</span></ShDropdownMenuItem>
        {:else}
            <ShDropdownMenuItem onSelect={() => togglePin(entry)}><PinIcon /><span>{language.inactivePin}</span></ShDropdownMenuItem>
        {/if}
    {/if}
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
                class="relative flex flex-col items-center gap-1 rounded-md text-textcolor transition-colors {gridCompact ? 'p-0.5' : 'p-1.5'} {activeChaId === entry.chaId ? 'bg-selected' : 'risu-interactive-surface'}"
                class:opacity-60={entry.archived}
                title={entry.name}
                onclick={() => open(entry)}
            >
                <div class="relative" class:grayscale={entry.archived}>
                    {#await getCharImage(entry.image, 'plain')}
                        <div class="{gridCompact ? 'h-14 w-14' : 'h-16 w-16'} bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons}></div>
                    {:then src}
                        <img src={src || '/none.webp'} alt="" class="{gridCompact ? 'h-14 w-14' : 'h-16 w-16'} object-cover object-top bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons} />
                    {/await}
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
                {#if entry.pinned}
                    <span class="pointer-events-none absolute left-0 top-0 rounded bg-black/60 p-0.5 text-white" title={language.inactivePinnedBadge}>
                        <PinIcon size={10} />
                    </span>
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
            <div class="flex items-center gap-2">
                <ShSelect bind:value={sort} size="sm" className="w-36 max-sm:grow">
                    <OptionInput value="order">{language.sortSidebarOrder}</OptionInput>
                    <OptionInput value="recent">{language.sortRecentChats}</OptionInput>
                    <OptionInput value="name">{language.sortByName}</OptionInput>
                    <OptionInput value="created">{language.sortByCreated}</OptionInput>
                    <OptionInput value="chats">{language.sortByChatCount}</OptionInput>
                </ShSelect>
                <ShSelect bind:value={filter} size="sm" className="w-36 max-sm:grow">
                    <OptionInput value="all">{language.filterAll}</OptionInput>
                    <OptionInput value="hidden">{language.filterHiddenOnly}</OptionInput>
                    <OptionInput value="archived">{language.filterArchivedOnly}</OptionInput>
                </ShSelect>
                <div class="grow max-sm:hidden"></div>
                {#if tab === 0}
                    <ShToggle bind:pressed={selectMode} size="sm" onPressedChange={(v) => { if (!v) clearSelection() }}>{language.select}</ShToggle>
                {:else}
                    <label class="flex items-center gap-2 cursor-pointer select-none text-sm text-textcolor2">
                        <ShSwitch checked={gridCompact} onCheckedChange={setGridCompact} />
                        {language.gridHideNames}
                    </label>
                {/if}
                <ShButton size="sm" variant="outline" onclick={toggleInactiveCleanup}><HistoryIcon /><span class="max-sm:hidden">{language.inactiveCleanup}</span></ShButton>
            </div>
        </div>

        {#if filter === 'hidden'}
            <div class="px-4 pb-2 text-xs text-textcolor2">{language.hiddenFromSidebarHint}</div>
        {/if}

        {#if inactiveOpen}
            <div class="mx-4 mb-3 rounded-md border border-darkborderc bg-bgcolor p-3 text-sm text-textcolor">
                <div class="flex items-center gap-2 mb-2">
                    <HistoryIcon size={16} />
                    <span class="font-medium">{language.inactiveCleanupTitle}</span>
                    <div class="grow"></div>
                    <button
                        type="button"
                        class="p-1 rounded text-textcolor2 hover:text-textcolor hover:bg-selected"
                        aria-label={language.close}
                        onclick={() => { inactiveOpen = false; inactiveSelectedIds = new Set(); }}
                    >
                        <XIcon size={18} />
                    </button>
                </div>
                <p class="text-xs text-textcolor2 leading-relaxed mb-2">{language.inactiveCleanupDesc}</p>
                <div class="flex flex-wrap items-center gap-2 mb-2">
                    <label class="flex items-center gap-1.5 text-xs text-textcolor2">
                        {language.inactiveDaysLabel}
                        <ShSelect bind:value={inactiveDays} size="sm" className="w-28" onchange={() => { inactiveSelectedIds = new Set(); inactiveNow = Date.now(); }}>
                            {#each INACTIVE_DAY_PRESETS as days}
                                <OptionInput value={days}>{language.inactiveDaysOption(days)}</OptionInput>
                            {/each}
                        </ShSelect>
                    </label>
                    <label class="flex items-center gap-1.5 text-xs text-textcolor2 cursor-pointer select-none">
                        <ShSwitch checked={inactiveIncludeNoActivity} onCheckedChange={(v) => { inactiveIncludeNoActivity = v; inactiveSelectedIds = new Set(); }} />
                        {language.inactiveIncludeNoActivity}
                    </label>
                </div>
                {#if inactiveDraftsLoading}
                    <div class="py-3 text-center text-xs text-textcolor2">{language.inactiveLoading}</div>
                {:else if inactiveCandidates.length === 0}
                    <div class="py-3 text-center text-xs text-textcolor2">{language.inactiveNoCandidates}</div>
                {:else}
                    <div class="flex items-center gap-2 mb-2 text-xs text-textcolor2">
                        <span>{language.inactiveSelectedSummary(selectedInactiveCandidates.length, formatBytes(inactiveSelectedBytes))}</span>
                        <div class="grow"></div>
                        <ShButton variant="ghost" size="xs" onclick={selectAllInactive}>{language.inactiveSelectAll}</ShButton>
                        <ShButton variant="ghost" size="xs" disabled={inactiveSelectedIds.size === 0} onclick={() => { inactiveSelectedIds = new Set(); }}>{language.inactiveClear}</ShButton>
                    </div>
                    <div class="max-h-56 overflow-y-auto border border-darkborderc/50 rounded-sm mb-2">
                        {#each inactiveCandidates as candidate (candidate.entry.chaId)}
                            <label class="flex items-center gap-2 px-2 py-1.5 border-b border-darkborderc/30 last:border-b-0 cursor-pointer text-xs">
                                <input
                                    type="checkbox"
                                    class="shrink-0 h-4 w-4 accent-[var(--risu-theme-primary)]"
                                    checked={inactiveSelectedIds.has(candidate.entry.chaId)}
                                    onchange={() => toggleInactiveCandidate(candidate)}
                                />
                                <span class="truncate flex-1 text-textcolor">{candidate.entry.name}</span>
                                {#if candidate.entry.pinned}
                                    <PinIcon size={11} class="shrink-0 text-textcolor2" />
                                {/if}
                                <span class="text-textcolor2 shrink-0">{candidate.lastActivity ? language.inactiveLastUsed(makeAgoText(candidate.lastActivity)) : language.inactiveNoActivity}</span>
                                <span class="text-textcolor2 shrink-0 w-16 text-right tabular-nums">{formatBytes(candidate.estimatedBytes)}</span>
                            </label>
                        {/each}
                    </div>
                {/if}
                <div class="flex justify-end">
                    <ShButton
                        variant="destructive"
                        size="sm"
                        disabled={bulkBusy || inactiveDraftsLoading || selectedInactiveCandidates.length === 0}
                        onclick={deactivateInactiveSelected}
                    >
                        <ArchiveIcon size={14} />{language.inactiveDeactivate(selectedInactiveCandidates.length)}
                    </ShButton>
                </div>
            </div>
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
                {#if sort === 'order'}
                    <div class="flex flex-col gap-3">
                        {#each gridSections as section (section.key)}
                            {#if section.items.length === 0 ? section.start <= gridShown : section.start < gridShown}
                                {@const shown = section.items.slice(0, gridShown - section.start)}
                                {#if section.folder}
                                    {@const f = section.folder}
                                    {@const FolderGlyph = (folderDisplayMode(f) === 'icon' ? folderIconComponent(f.nodeOnlyIcon) : undefined) ?? FolderIcon}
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
            {:else if sort === 'order'}
                <CharacterOrderList
                    order={DBState.db.characterOrder}
                    {entries}
                    {visible}
                    {dragDisabled}
                    selectable={selectMode}
                    {selectedIds}
                    {activeChaId}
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
                    <CharacterRow {entry} onOpen={() => {}} menu={trashMenu} />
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
