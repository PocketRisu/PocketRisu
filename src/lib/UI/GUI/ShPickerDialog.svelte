<script lang="ts">
    import type { Snippet } from 'svelte'
    import { Dialog } from 'bits-ui'
    import { XIcon } from '@lucide/svelte'
    import { language } from 'src/lang'
    import { handleDialogCloseAutoFocus } from './dialogFocusPolicy'
    import ShButton from './ShButton.svelte'

    interface Props {
        title: string
        close: () => void
        children: Snippet
        variant?: 'default' | 'narrow' | 'theme'
    }

    let { title, close, children, variant = 'default' }: Props = $props()
</script>

<!-- Keep the original picker headers and scroll area. Close is the first
     focusable control so opening the picker does not focus the search field. -->
<Dialog.Root open={true} onOpenChange={open => { if (!open) close() }}>
    <div class="absolute w-full h-full z-40 bg-black/50 flex justify-center items-center">
        <Dialog.Content
            class="bg-darkbg p-4 [word-break:normal] wrap-anywhere rounded-md flex flex-col max-w-3xl max-h-full overflow-y-auto {variant === 'narrow' ? 'w-96' : 'w-124'} {variant === 'theme' ? '' : 'max-sm:w-full max-sm:h-full max-sm:max-w-none max-sm:rounded-none'}"
            interactOutsideBehavior="ignore"
            onCloseAutoFocus={handleDialogCloseAutoFocus}
            onEscapeKeydown={event => { if (event.isComposing) event.preventDefault() }}
        >
            {#if variant === 'theme'}
                <div class="flex items-center justify-between text-textcolor mb-3">
                    <Dialog.Title level={2} class="mt-0 mb-0 text-lg font-semibold">{title}</Dialog.Title>
                    <ShButton variant="ghost" size="icon-sm" aria-label={language.close} onclick={close}>
                        <XIcon />
                    </ShButton>
                </div>
            {:else}
                <div class="flex items-center text-textcolor mb-3">
                    <Dialog.Title level={2} class="mt-0 mb-0 {variant === 'narrow' ? 'font-bold' : ''}">{title}</Dialog.Title>
                    <div class="grow flex justify-end">
                        <button aria-label={language.close} class="text-textcolor2 hover:text-primary rounded-md p-1 cursor-pointer" onclick={close}>
                            <XIcon size={24}/>
                        </button>
                    </div>
                </div>
            {/if}
            {@render children()}
        </Dialog.Content>
    </div>
</Dialog.Root>
