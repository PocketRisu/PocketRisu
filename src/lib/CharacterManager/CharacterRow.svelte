<script lang="ts">
    // One character row in the manager. The header line opens the character;
    // the ⋯ menu content comes from the parent (order-mode items differ).
    import type { Snippet } from "svelte";
    import { ArchiveIcon, EllipsisVerticalIcon, EyeOffIcon, MessageSquareIcon, PinIcon } from "@lucide/svelte";
    import ShDropdownMenu from "src/lib/UI/GUI/ShDropdownMenu.svelte";
    import ShDropdownMenuTrigger from "src/lib/UI/GUI/ShDropdownMenuTrigger.svelte";
    import ShDropdownMenuContent from "src/lib/UI/GUI/ShDropdownMenuContent.svelte";
    import { getCharImage } from "src/ts/characters";
    import { makeAgoText } from "src/ts/util";
    import { DBState } from "src/ts/stores.svelte";
    import { language } from "src/lang";
    import { formatEstimatedBytes, type ManagerEntry } from "src/ts/characterManager";

    interface Props {
        entry: ManagerEntry;
        selectable?: boolean;
        selected?: boolean;
        active?: boolean;
        showEstimatedSize?: boolean;
        activityLoaded?: boolean;
        onOpen: (entry: ManagerEntry) => void;
        onToggleSelect?: (entry: ManagerEntry) => void;
        menu?: Snippet<[ManagerEntry]>;
    }

    let {
        entry,
        selectable = false,
        selected = false,
        active = false,
        showEstimatedSize = false,
        activityLoaded = false,
        onOpen,
        onToggleSelect,
        menu,
    }: Props = $props();

    let displayActivity = $derived(
        entry.recentActivity !== null
            ? entry.recentActivity
            : (activityLoaded ? 0 : entry.lastInteraction)
    );

    function activate() {
        if (selectable) onToggleSelect?.(entry);
        else onOpen(entry);
    }
</script>

<div
    class="flex items-center gap-2.5 rounded-md px-2 min-h-12 py-1 text-textcolor cursor-pointer select-none {active ? 'bg-selected' : 'risu-interactive-surface'}"
    class:opacity-60={entry.archived}
    role="button" tabindex="0"
    onclick={activate}
    onkeydown={(e) => {
        if (e.target !== e.currentTarget) return;
        if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); activate(); }
    }}
>
    {#if selectable}
        <input type="checkbox" class="no-sort shrink-0 h-4 w-4 accent-[var(--risu-theme-primary)]" checked={selected} tabindex="-1" onclick={(e) => { e.stopPropagation(); onToggleSelect?.(entry) }} />
    {/if}
    <div class="relative shrink-0" class:grayscale={entry.archived}>
        {#await getCharImage(entry.image, 'plain')}
            <div class="h-10 w-10 bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons}></div>
        {:then src}
            <img src={src || '/none.webp'} alt="" class="h-10 w-10 object-cover object-top bg-skin-border" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons} />
        {/await}
        {#if entry.archived}
            <div class="pointer-events-none absolute inset-0 flex items-center justify-center bg-black/50" class:rounded-md={!DBState.db.roundIcons} class:rounded-full={DBState.db.roundIcons}>
                <ArchiveIcon size={16} class="text-white/90" />
            </div>
        {/if}
    </div>
    <div class="flex-1 min-w-0 flex flex-col">
        <div class="flex items-center gap-1.5 min-w-0">
            <span class="truncate text-sm font-medium">{entry.name}</span>
            {#if entry.pinned}
                <span
                    class="shrink-0 inline-flex items-center gap-0.5 rounded border border-darkborderc bg-bgcolor px-1 py-0.5 text-[10px] leading-none text-textcolor"
                    role="img"
                    title={language.pinProtectionHint}
                    aria-label={`${language.pinnedBadge}: ${language.pinProtectionHint}`}
                >
                    <PinIcon size={10} aria-hidden="true" /><span class="max-sm:hidden">{language.pinnedBadge}</span>
                </span>
            {/if}
            {#if entry.hidden}
                <span class="shrink-0 inline-flex items-center gap-0.5 rounded border border-darkborderc px-1 py-0.5 text-[10px] leading-none text-textcolor2" title={language.hiddenFromSidebarHint}>
                    <EyeOffIcon size={10} />{language.hiddenBadge}
                </span>
            {/if}
            {#if entry.archived}
                <span class="shrink-0 inline-flex items-center gap-0.5 rounded border border-darkborderc px-1 py-0.5 text-[10px] leading-none text-textcolor2">
                    <ArchiveIcon size={10} />{language.deactivatedBadge}
                </span>
            {/if}
        </div>
        <div class="flex items-center gap-1 text-xs text-textcolor2 min-w-0">
            <span>{entry.chatCount}</span>
            <MessageSquareIcon size={12} class="shrink-0" />
            {#if displayActivity > 0}
                <span class="mx-1">|</span>
                <span class="truncate">{makeAgoText(displayActivity)}</span>
            {/if}
            {#if showEstimatedSize}
                <span class="mx-1">|</span>
                <span class="shrink-0 tabular-nums">{formatEstimatedBytes(entry.estimatedBytes)}</span>
            {/if}
        </div>
    </div>
    {#if menu}
        <ShDropdownMenu>
            <ShDropdownMenuTrigger>
                {#snippet child({ props })}
                    <button {...props} class="no-sort shrink-0 p-1 rounded text-textcolor2 risu-interactive-accent" aria-label="menu"
                        onclick={(e) => { e.stopPropagation(); (props as { onclick?: (e: MouseEvent) => void }).onclick?.(e) }}>
                        <EllipsisVerticalIcon size={16} />
                    </button>
                {/snippet}
            </ShDropdownMenuTrigger>
            <ShDropdownMenuContent align="end" class="min-w-44 z-[45]">
                {@render menu(entry)}
            </ShDropdownMenuContent>
        </ShDropdownMenu>
    {/if}
</div>
