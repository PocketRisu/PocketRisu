<script lang="ts">
    import type { Snippet } from 'svelte'
    import { SvelteSet } from 'svelte/reactivity'
    import { ChevronDownIcon, ChevronRightIcon, FolderIcon } from '@lucide/svelte'
    import { language } from 'src/lang'
    import { filterFolderGroups, groupByFolder } from 'src/ts/folders'
    import type { PromptPresetFolder } from 'src/ts/storage/database.svelte'
    import ShSearchInput from './ShSearchInput.svelte'

    interface Props {
        folders: PromptPresetFolder[]
        itemFolderIds: (string | undefined)[]
        itemSearchTexts: string[]
        placeholder?: string
        empty?: string
        row: Snippet<[number]>
    }
    let { folders, itemFolderIds, itemSearchTexts, placeholder, empty, row }: Props = $props()
    let search = $state('')
    // By default only the uncategorized group is open. A search temporarily
    // expands matching groups without modifying the user's previous choices.
    const toggled = new SvelteSet<string>()
    const groups = $derived(groupByFolder(itemFolderIds, folders))
    const visible = $derived(filterFolderGroups(groups, itemSearchTexts, search))
    const searching = $derived(!!search.trim())
</script>

<ShSearchInput bind:value={search} {placeholder} className="my-2" />
<div class="flex flex-col min-h-0 overflow-y-auto overscroll-contain">
    {#each visible as group (group.folder?.id ?? '')}
        {@const key = group.folder?.id ?? ''}
        {@const open = searching || (key ? toggled.has(key) : !toggled.has(key))}
        {#if group.indexes.length}
            <button type="button" aria-expanded={open} disabled={searching}
                class="flex items-center gap-2 w-full rounded-md px-2 py-2 mt-1 text-textcolor enabled:cursor-pointer enabled:hover:bg-selected/30 select-none"
                onclick={() => toggled.has(key) ? toggled.delete(key) : toggled.add(key)}>
                {#if !searching}
                    {#if open}<ChevronDownIcon size={16} class="shrink-0 text-textcolor2"/>{:else}<ChevronRightIcon size={16} class="shrink-0 text-textcolor2"/>{/if}
                {/if}
                <FolderIcon size={16} class="shrink-0 text-textcolor2"/>
                <span class="grow text-left truncate {group.folder ? '' : 'text-textcolor2'}">{group.folder?.name ?? language.folderUncategorized}</span>
                <span class="text-xs text-textcolor2 tabular-nums">{group.indexes.length}</span>
            </button>
            {#if open}
                {#each group.indexes as i (i)}
                    {@render row(i)}
                {/each}
            {/if}
        {/if}
    {/each}
    {#if !visible.length || !itemFolderIds.length}
        <p role="status" class="text-textcolor2 text-sm text-center py-6">{searching ? language.searchNoResults : (empty ?? language.none)}</p>
    {/if}
</div>
