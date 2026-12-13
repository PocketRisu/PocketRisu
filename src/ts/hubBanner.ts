import createDOMPurify from 'dompurify'

const sanitizer = createDOMPurify()

export function sanitizeHubBanner(value: unknown): string {
    if (typeof value !== 'string' || value.length > 16_384) return ''
    return sanitizer.sanitize(value, {
        ALLOWED_TAGS: ['p', 'br', 'div', 'span', 'strong', 'em', 'b', 'i', 'ul', 'ol', 'li', 'small'],
        ALLOWED_ATTR: [],
        ALLOW_DATA_ATTR: false,
        ALLOW_ARIA_ATTR: false,
    })
}
