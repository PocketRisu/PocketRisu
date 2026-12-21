import { expect, test } from 'vitest'
import { sanitizeHubBanner } from './hubBanner'

test('Hub announcements keep formatting without loading remote media or styles', () => {
    expect(sanitizeHubBanner('<p class="announcement"><strong>News</strong><img src="https://example.invalid/banner.png"></p>'))
        .toBe('<p><strong>News</strong></p>')
    expect(sanitizeHubBanner('<script>alert(1)</script>')).toBe('')
    expect(sanitizeHubBanner('<svg onload="alert(1)"></svg>')).toBe('')
    expect(sanitizeHubBanner('<style>body{display:none}</style>')).toBe('')
    expect(sanitizeHubBanner('<form action="https://evil.invalid">text</form>')).toBe('text')
    expect(sanitizeHubBanner('<a href="javascript:alert(1)">link</a>')).toBe('link')
    expect(sanitizeHubBanner(null)).toBe('')
})
