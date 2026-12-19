<script lang="ts">
    import { SearchIcon, XIcon } from '@lucide/svelte'
    import type { HTMLInputAttributes } from 'svelte/elements'
    import { language } from 'src/lang'
    import { cn } from 'src/lib/utils'
    import ShInput from './ShInput.svelte'

    interface Props extends Omit<HTMLInputAttributes, 'class' | 'value' | 'type'> {
        value: string
        className?: string
    }

    let { value = $bindable(), placeholder = language.search, className, ...rest }: Props = $props()
    let wrapper: HTMLDivElement

    function clear() {
        value = ''
        wrapper.querySelector('input')?.focus()
    }
</script>

<div bind:this={wrapper} class={cn('relative min-w-0 shrink-0', className)}>
    <SearchIcon size={16} class="absolute top-1/2 left-3 -translate-y-1/2 text-textcolor2 pointer-events-none" />
    <ShInput bind:value {placeholder} aria-label={placeholder} autocomplete="off" className="pl-9 pr-10" {...rest} />
    {#if value}
        <button type="button" class="absolute inset-y-0 right-0 w-10 grid place-items-center rounded-md text-textcolor2 hover:text-textcolor focus-visible:ring-2 focus-visible:ring-borderc/50"
            aria-label={language.settingActionClear} onclick={clear}>
            <XIcon size={16} />
        </button>
    {/if}
</div>
