<script lang="ts">
    // Test-only harness: mounts one of the Sh*Dialog wrappers with a writable
    // `open` store so Vitest can flip open true -> false exactly like a parent
    // component would. Not used by any application code.
    import type { Snippet } from 'svelte';
    import type { Writable } from 'svelte/store';
    import ShDialog from './ShDialog.svelte';
    import ShAlertDialog from './ShAlertDialog.svelte';
    import ShLoadingDialog from './ShLoadingDialog.svelte';

    interface Props {
        kind: 'dialog' | 'alertDialog' | 'loadingDialog';
        open: Writable<boolean>;
        children?: Snippet;
        onOpenChange?: (open: boolean) => void;
        closeOnEscape?: boolean;
    }

    let { kind, open, children, onOpenChange, closeOnEscape }: Props = $props();
</script>

{#if kind === 'dialog'}
    <ShDialog open={$open} {children} {onOpenChange} {closeOnEscape} />
{:else if kind === 'alertDialog'}
    <ShAlertDialog open={$open} {children} {onOpenChange} {closeOnEscape} />
{:else}
    <ShLoadingDialog open={$open} message="loading" />
{/if}
