<script lang="ts">
    import { language } from "src/lang";
    import ShButton from "src/lib/UI/GUI/ShButton.svelte";
    import { alertConfirm, alertNormal } from "src/ts/alert";
    import { forageStorage } from "src/ts/globalApi.svelte";

    let compressing = $state(false);
    let progress = $state('');

    function formatBytes(bytes: number): string {
        if (bytes < 1024) return `${bytes} B`;
        if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
        return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
    }

    async function handleSseLine(line: string) {
        if (!line.startsWith('data: ')) return;
        const data = JSON.parse(line.slice(6));

        if (data.type === 'progress') {
            progress = `${data.current} / ${data.total} (${formatBytes(data.totalSaved)} ${language.saved})`;
        } else if (data.type === 'done') {
            await alertNormal(
                `${language.inlayCompressDone}: ${data.compressed}${language.inlayCompressCount}, ${formatBytes(data.totalSaved)} ${language.saved}`
            );
        } else if (data.type === 'error') {
            await alertNormal(`Error: ${data.message}`);
        }
    }

    async function compressAll() {
        const confirmed = await alertConfirm(language.inlayCompressConfirm);
        if (!confirmed) return;

        compressing = true;
        progress = '';

        try {
            const res = await forageStorage.authFetch('/api/inlays/compress', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ quality: 85 }),
            }, true, false);
            if (!res.ok) {
                const json = await res.json().catch(() => null);
                throw new Error(json?.error || `HTTP ${res.status}`);
            }

            const reader = res.body?.getReader();
            if (!reader) throw new Error('No response body');

            const decoder = new TextDecoder();
            let buffer = '';

            while (true) {
                const { done, value } = await reader.read();
                if (done) break;

                buffer += decoder.decode(value, { stream: true });
                const lines = buffer.split('\n');
                buffer = lines.pop() || '';

                for (const line of lines) {
                    await handleSseLine(line);
                }
            }
            buffer += decoder.decode();
            if (buffer.trim()) {
                for (const line of buffer.split('\n')) {
                    await handleSseLine(line);
                }
            }
        } catch (e) {
            await alertNormal(`Error: ${e?.message || e}`);
        } finally {
            compressing = false;
            progress = '';
        }
    }
</script>

<!-- Action row (label + description left, button right) matching the row layout. -->
<div class="flex items-center justify-between gap-3 py-3 border-t border-darkborderc">
    <div class="flex flex-col min-w-0">
        <span class="text-sm text-textcolor">{language.inlayCompressAll}</span>
        <p class="text-xs text-textcolor2 mt-0.5">{progress || language.inlayCompressAllDesc}</p>
    </div>
    <ShButton
        variant="outline"
        size="sm"
        className="shrink-0"
        onclick={compressAll}
        disabled={compressing}
    >
        {compressing ? language.inlayCompressing : language.run}
    </ShButton>
</div>
