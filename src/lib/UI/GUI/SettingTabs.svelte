<script lang="ts">
    interface Tab {
        label: string;
        value: number;
    }

    let {
        tabs,
        selected = $bindable(0),
    }: {
        tabs: Tab[];
        selected?: number;
    } = $props();

    let rail: HTMLDivElement;
    let width = $state(0);
    const current = $derived(Math.max(0, tabs.findIndex(tab => tab.value === selected)));

    // Move only the horizontal rail. scrollIntoView would also move the
    // settings page away from an item just opened by search.
    $effect(() => {
        if (!width) return;
        const button = rail.children[current];
        if (!button) return;
        const bounds = rail.getBoundingClientRect();
        const rect = button.getBoundingClientRect();
        if (rect.left < bounds.left) rail.scrollLeft += rect.left - bounds.left;
        else if (rect.right > bounds.right) rail.scrollLeft += rect.right - bounds.right;
    });

    function navigate(e: KeyboardEvent, index: number) {
        if (e.altKey || e.ctrlKey || e.metaKey) return;
        let next: number;
        switch (e.key) {
            case 'ArrowRight': next = (index + 1) % tabs.length; break;
            case 'ArrowLeft': next = (index + tabs.length - 1) % tabs.length; break;
            case 'Home': next = 0; break;
            case 'End': next = tabs.length - 1; break;
            default: return;
        }
        e.preventDefault();
        e.stopPropagation();
        selected = tabs[next].value;
        (rail.children[next] as HTMLButtonElement).focus({ preventScroll: true });
    }
</script>

<div class="setting-tabs flex w-full border-b border-darkborderc mb-4 overflow-x-auto" role="tablist" bind:this={rail} bind:clientWidth={width}>
    {#each tabs as tab, i}
        <button
            type="button"
            role="tab"
            tabindex={i === current ? 0 : -1}
            onkeydown={(event) => navigate(event, i)}
            aria-selected={selected === tab.value}
            class="relative px-4 py-2 text-sm whitespace-nowrap shrink-0 transition-colors focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-borderc
                {selected === tab.value
                    ? 'text-textcolor'
                    : 'text-textcolor2 hover:text-textcolor'}"
            onclick={() => selected = tab.value}
        >
            {tab.label}
            {#if selected === tab.value}
                <span class="absolute bottom-0 left-0 right-0 h-0.5 bg-primary"></span>
            {/if}
        </button>
    {/each}
</div>

<style>
    .setting-tabs {
        scrollbar-width: none;
        -ms-overflow-style: none;
    }
    .setting-tabs::-webkit-scrollbar {
        display: none;
    }
</style>
