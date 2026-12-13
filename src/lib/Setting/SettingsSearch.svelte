<script lang="ts">
    import { tick } from 'svelte';
    import { language } from 'src/lang';
    import ShDialog from 'src/lib/UI/GUI/ShDialog.svelte';
    import ShSearchInput from 'src/lib/UI/GUI/ShSearchInput.svelte';
    import { DBState } from 'src/ts/stores.svelte';
    import { getModelInfo } from 'src/ts/model/modellist';
    import type { SettingContext } from 'src/ts/setting/types';
    import { searchSettings, navigateToSearchResult, type SettingSearchResult } from 'src/ts/setting/searchIndex';

    interface Props {
        open?: boolean;
        onNavigate?: (route: SettingSearchResult['route']) => void;
    }

    let { open = $bindable(), onNavigate }: Props = $props();
    const listId = $props.id();
    let query = $state('');
    let active = $state(0);
    let list = $state<HTMLDivElement>();

    $effect(() => {
        if (open) query = '';
    });

    let ctx: SettingContext = $derived({
        db: DBState.db,
        modelInfo: getModelInfo(DBState.db.aiModel),
        subModelInfo: getModelInfo(DBState.db.subModel),
    });

    let results = $derived(open ? searchSettings(query, ctx) : []);

    $effect(() => {
        results;
        active = 0;
        if (list) list.scrollTop = 0;
    });

    function select(result: SettingSearchResult) {
        open = false;
        onNavigate?.(result.route);
        navigateToSearchResult(result);
    }

    async function onInputKeydown(e: KeyboardEvent) {
        if (e.isComposing || e.keyCode === 229 || !results.length) return;
        if (e.key === 'Enter') {
            e.preventDefault();
            select(results[active]);
        } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            e.preventDefault();
            active = (active + (e.key === 'ArrowDown' ? 1 : -1) + results.length) % results.length;
            await tick();
            list?.children[active]?.scrollIntoView({ block: 'nearest' });
        }
    }
</script>

<ShDialog bind:open tier="alert" closeOnEscape closable={false} ariaLabel={language.searchSettingsPlaceholder}>
    <ShSearchInput
        bind:value={query}
        placeholder={language.searchSettingsPlaceholder}
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={results.length > 0}
        aria-controls={listId}
        aria-activedescendant={results.length ? `${listId}-${active}` : undefined}
        onkeydown={onInputKeydown}
        autofocus
    />

    <div class="h-[min(50dvh,26rem)] mt-2">
        {#if !query.trim() || results.length === 0}
            <p role="status" class="text-textcolor2 text-sm px-1 py-2">{query.trim() ? language.searchSettingsNoResults : language.searchSettingsHint}</p>
        {/if}
        <div bind:this={list} id={listId} role="listbox" aria-label={language.searchSettingsPlaceholder}
            class="flex flex-col max-h-full overflow-y-auto overscroll-contain pr-1">
            {#each results as result, i (result.key)}
                <button type="button" id={`${listId}-${i}`} role="option" tabindex="-1" aria-selected={active === i}
                    class="flex flex-col items-start text-left px-2 py-2 rounded-md hover:bg-selected/30 shrink-0"
                    class:bg-selected={active === i}
                    onclick={() => select(result)}
                >
                    <span class="text-sm text-textcolor">{result.label}</span>
                    {#if result.location}
                        <span class="text-xs text-textcolor2">{result.location}</span>
                    {/if}
                    {#if result.help}
                        <span class="text-xs text-textcolor2 line-clamp-2">{result.help}</span>
                    {/if}
                </button>
            {/each}
        </div>
    </div>
</ShDialog>
