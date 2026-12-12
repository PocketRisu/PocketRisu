<script lang="ts">
    import ShPickerDialog from "src/lib/UI/GUI/ShPickerDialog.svelte";
    // Read-only prompt preset picker (sidebar / chat). Grouped by folder;
    // editing and folder management live in Settings → Prompt.
    import { GitCompare, SettingsIcon } from "@lucide/svelte";
    import { language } from "../../lang";
    import { changeToPreset } from "../../ts/storage/database.svelte";
    import { DBState, presetSelectCallback, selectedCharID } from 'src/ts/stores.svelte';
    import { get } from 'svelte/store';
    import { openSettings, SettingsRoute } from 'src/ts/routing';
    import FolderPickerList from "src/lib/UI/GUI/FolderPickerList.svelte";
    import PromptDiffModal from "../Others/PromptDiffModal.svelte";

    interface Props {
        close?: () => void;
    }

    let { close = () => {} }: Props = $props();

    // Clear any pending preset-select callback when the modal unmounts,
    // so a stale callback can't fire on a later open.
    $effect(() => {
        return () => {
            presetSelectCallback.set(null);
        };
    });

    // Binding mode (opened from the sidebar binding button): a top "default"
    // row unbinds and the highlighted item is the chat's bound preset.
    const bindingMode = $derived($presetSelectCallback !== null);
    const boundIndex = $derived.by(() => {
        if (!bindingMode) return -1
        const char = DBState.db.characters[$selectedCharID]
        const id = char?.chats?.[char?.chatPage]?.bindedBotPreset
        return id ? DBState.db.botPresets.findIndex(p => p.id === id) : -1
    });
    const highlightIndex = $derived(bindingMode ? boundIndex : DBState.db.botPresetsId);

    function select(index: number) {
        const cb = get(presetSelectCallback)
        if (cb) {
            presetSelectCallback.set(null)
            cb(index)
        } else {
            changeToPreset(index)
        }
        close()
    }

    let showDiffModal = $state(false)
    let selectedDiffPreset = $state<number | null>(null)
    let firstPresetId = $state<number | null>(null);
    let secondPresetId = $state<number | null>(null);

    function handleDiffMode(id: number) {
        if (selectedDiffPreset === id) {
            selectedDiffPreset = null
            firstPresetId = null
            secondPresetId = null
            return
        }
        selectedDiffPreset = id
        if (firstPresetId === null) {
            firstPresetId = id
            secondPresetId = null
            return
        }
        secondPresetId = id
        selectedDiffPreset = null
        showDiffModal = true
    }

    function closeDiff() {
        showDiffModal = false;
        firstPresetId = null;
        secondPresetId = null;
        selectedDiffPreset = null;
    }
</script>

<ShPickerDialog title={language.promptPresets} {close}>
        {#if bindingMode}
            <button onclick={() => select(-1)}
                class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 mb-2 cursor-pointer hover:bg-selected/30"
                class:bg-selected={boundIndex < 0}>
                <span class="min-w-0 grow truncate text-left"><span class="font-medium">{language.memoryPresetInherit}</span><span class="opacity-75"> ({DBState.db.botPresets[DBState.db.botPresetsId]?.name ?? language.none})</span></span>
            </button>
        {/if}
        <FolderPickerList
            folders={DBState.db.promptPresetFolders ?? []}
            itemFolderIds={DBState.db.botPresets.map(p => p.folderId)}
            itemSearchTexts={DBState.db.botPresets.map(p => p.name ?? '')}
        >
            {#snippet row(i)}
                {@const preset = DBState.db.botPresets[i]}
                <button onclick={() => select(i)}
                    class="flex items-center gap-2 text-textcolor border-t border-darkborderc p-2 pl-7 cursor-pointer hover:bg-selected/30"
                    class:bg-selected={i === highlightIndex}>
                    {#if preset.image}
                        <img src={preset.image} alt="" class="h-7 w-7 shrink-0 rounded-md object-cover" decoding="async"/>
                    {/if}
                    <span class="min-w-0 grow truncate text-left">{preset.name}</span>
                    {#if DBState.db.showPromptComparison}
                        <span class="{selectedDiffPreset === i ? 'text-green-500' : 'text-textcolor2 hover:text-primary'} shrink-0" role="button" tabindex="0"
                            onclick={(e) => { e.stopPropagation(); handleDiffMode(i) }}
                            onkeydown={(e) => { if (e.key === 'Enter') { e.stopPropagation(); handleDiffMode(i) } }}>
                            <GitCompare size={18}/>
                        </span>
                    {/if}
                </button>
            {/snippet}
        </FolderPickerList>
        <button class="mt-3 pt-2 shrink-0 border-t border-darkborderc flex items-center gap-2 text-sm text-textcolor2 hover:text-primary cursor-pointer"
            onclick={() => { close(); openSettings(SettingsRoute.PromptPreset) }}>
            <SettingsIcon size={16}/><span>{language.presetManage}</span>
        </button>
</ShPickerDialog>

{#if showDiffModal && firstPresetId !== null && secondPresetId !== null}
  <PromptDiffModal
    firstPresetId={firstPresetId}
    secondPresetId={secondPresetId}
    onClose={closeDiff}
  />
{/if}
