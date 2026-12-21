<script lang="ts">
    import DOMPurify from 'dompurify';

    let {
        ico,
        className = 'w-5 h-5'
    }: {
        ico: {
            iconType:'html'|'img'|'none',
            icon:string
        },
        className?:string
    } = $props()

    const iconPurify = (icon:string) => {
        
        return DOMPurify.sanitize(icon, {
            FORBID_TAGS: ['script', 'style', 'iframe', 'object', 'embed', 'form', 'foreignObject', 'animate', 'set', 'animateTransform', 'animateMotion'],
            FORBID_ATTR: ['onerror', 'onclick', 'onload', 'onmouseover', 'style', 'class']
        });
    }

    const SAFE_DATA_IMAGE_RE = /^data:image\/(png|jpe?g|gif|webp|avif);base64,/i

    const isSafeSchema = (url:string) => {
        try {
            // Resolve against the page so a relative icon path is allowed;
            // the protocol check below still applies to the resolved URL.
            const parsedUrl = new URL(url, location.href);
            if (parsedUrl.protocol === 'data:') {
                if (SAFE_DATA_IMAGE_RE.test(url.trim())) {
                    return url;
                }
                console.warn('Blocked data: icon URL with unsafe MIME type');
                return '';
            }
            const allowedProtocols = ['http:', 'https:', 'blob:'];
            if (allowedProtocols.includes(parsedUrl.protocol)) {
                return url;
            } else {
                console.warn(`Blocked URL with unsafe protocol: ${parsedUrl.protocol}`);
                return '';
            }
        } catch (e) {
            console.warn(`Invalid URL: ${url}`);
            return '';
        }
    }

</script>

<div class={className}>
    {#if ico.iconType === 'html'}
        {@html iconPurify(ico.icon)}
    {:else if ico.iconType === 'img'}
        <img src={isSafeSchema(ico.icon)} alt="icon" />
    {/if}
</div>