<script lang="ts">
    import { CompassIcon } from "@lucide/svelte";
    import { tick, untrack } from "svelte";
    import { language } from "src/lang";
    import { ReloadGUIPointer } from "src/ts/stores.svelte";
    import type { character, CharacterOnboarding } from "src/ts/storage/database.svelte";
    import { parseOnboardingHTML, resolveInlayPlaceholders } from "src/ts/parser/parser.svelte";

    interface Props {
        char: character;
        onboarding: CharacterOnboarding;
        onclick: () => void;
    }

    let { char, onboarding, onclick }: Props = $props();

    const customHTML = $derived(onboarding.floatingButtonHTML?.trim() ?? '');
    const currentChat = $derived(char?.chats?.[char.chatPage]);
    const stateFingerprint = $derived(
        `${$ReloadGUIPointer}:${currentChat?.onboardingDone ? '1' : '0'}:${JSON.stringify(currentChat?.scriptstate ?? {})}`
    );

    let container: HTMLDivElement | undefined = $state();
    let renderedHTML = $state('');
    let renderSeq = 0;

    $effect(() => {
        const html = customHTML;
        const targetChar = char;
        const seq = ++renderSeq;
        if (!html || !targetChar) {
            renderedHTML = '';
            return;
        }
        void stateFingerprint;
        untrack(() => {
            renderButton(html, targetChar, seq);
        });
    });

    async function renderButton(html: string, targetChar: character, seq: number) {
        const nextHTML = await parseOnboardingHTML(html, targetChar);
        if (seq !== renderSeq) {
            return;
        }
        renderedHTML = nextHTML;
        await tick();
        if (seq === renderSeq && container) resolveInlayPlaceholders(container);
    }
</script>

{#if customHTML}
    <div
        class="chattext max-w-[260px] max-h-[160px] overflow-hidden cursor-pointer"
        bind:this={container}
        role="button"
        tabindex="0"
        title={onboarding.title || language.onboarding}
        aria-label={onboarding.title || language.onboarding}
        onclick={onclick}
        onkeydown={(e) => {
            if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                onclick();
            }
        }}
    >
        {@html renderedHTML}
    </div>
{:else}
    <button
        class="bg-primary text-white px-4 py-2 rounded-full shadow-lg flex items-center gap-2 hover:bg-primary/90 transition-colors"
        title={onboarding.title || language.onboarding}
        aria-label={onboarding.title || language.onboarding}
        onclick={onclick}
    >
        <CompassIcon size={20} />
    </button>
{/if}
